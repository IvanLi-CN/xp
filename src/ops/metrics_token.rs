//! `xp-ops metrics-token show|set`: the read-only cluster scrape credential.
//!
//! Every node holds the same credential as an argon2id hash in `/etc/xp/xp.env`; only the collector
//! keeps the plaintext. The credential authorizes nothing but metrics publication, so rotating it
//! never touches the admin API.

use crate::ops::cli::{ExitError, MetricsTokenSetArgs, MetricsTokenShowArgs};
use crate::ops::paths::Paths;
use crate::ops::token_env::{
    EnvHashSpec, METRICS_TOKEN_KEY, duplicates_stored_credential, persist_hash, resolve_hash,
    show_hash,
};

pub(crate) const METRICS_TOKEN: EnvHashSpec = EnvHashSpec {
    hash_key: METRICS_TOKEN_KEY,
    obsolete_plaintext_key: None,
    label: "metrics scrape token",
    require_default_profile: false,
};

pub async fn cmd_metrics_token_show(
    paths: Paths,
    args: MetricsTokenShowArgs,
) -> Result<(), ExitError> {
    show_hash(&paths, &METRICS_TOKEN, args.redacted)
}

pub async fn cmd_metrics_token_set(
    paths: Paths,
    args: MetricsTokenSetArgs,
) -> Result<(), ExitError> {
    let credential = resolve_hash(
        &METRICS_TOKEN,
        args.hash.as_deref(),
        args.token.as_deref(),
        args.token_stdin,
    )?;
    if duplicates_stored_credential(
        &paths,
        &crate::ops::admin_token::ADMIN_TOKEN,
        credential.plaintext.as_deref(),
        &credential.hash,
    ) {
        return Err(ExitError::new(
            2,
            "invalid_input: the scrape credential must not reuse the admin token",
        ));
    }
    if args.dry_run {
        println!("ok");
        if !args.quiet {
            guidance(&credential.hash);
        }
        return Ok(());
    }
    persist_hash(&paths, &METRICS_TOKEN, &credential.hash, false)?;
    println!("ok");
    if !args.quiet {
        guidance(&credential.hash);
    }
    Ok(())
}

fn guidance(hash: &str) {
    eprintln!();
    eprintln!("Next steps:");
    eprintln!("- Restart local service: sudo xp-ops xp restart");
    eprintln!("- Copy the same hash to every node, then restart each one:");
    eprintln!("  sudo xp-ops metrics-token set --hash '{hash}' && sudo xp-ops xp restart");
    eprintln!("- Verify with your plaintext token, not the hash:");
    eprintln!("  curl -fsS -H \"Authorization: Bearer <token>\" https://<node>/api/metrics | head");
    eprintln!("- Point Prometheus http_sd_configs at https://<node>/api/metrics/targets");
}
