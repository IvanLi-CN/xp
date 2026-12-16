//! `xp-ops metrics-token show|set`: the read-only cluster scrape credential.
//!
//! Every node holds the same plaintext; only its argon2id hash is written to `/etc/xp/xp.env`. The
//! credential authorizes nothing but metrics publication, so rotating it never touches the admin
//! API.

use crate::ops::cli::{ExitError, MetricsTokenSetArgs, MetricsTokenShowArgs};
use crate::ops::paths::Paths;
use crate::ops::token_env::{EnvHashSpec, existing_hash, persist_hash, resolve_hash, show_hash};

const METRICS_TOKEN: EnvHashSpec = EnvHashSpec {
    hash_key: "XP_METRICS_SCRAPE_TOKEN_HASH",
    obsolete_plaintext_key: None,
    label: "metrics scrape token",
};

/// The admin credential sits in the same file on a host-managed node.
const ADMIN_TOKEN_KEY: &str = "XP_ADMIN_TOKEN_HASH";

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
    let hash = resolve_hash(
        &METRICS_TOKEN,
        args.hash.as_deref(),
        args.token.as_deref(),
        args.token_stdin,
    )?;
    // The scrape credential must stay read-only: a copy of the admin hash would also open the
    // admin API for whoever holds it.
    if existing_hash(&paths, ADMIN_TOKEN_KEY).as_deref() == Some(hash.as_str()) {
        return Err(ExitError::new(
            2,
            "invalid_input: the scrape credential must not reuse XP_ADMIN_TOKEN_HASH",
        ));
    }
    if args.dry_run {
        println!("ok");
        if !args.quiet {
            guidance(&hash);
        }
        return Ok(());
    }
    persist_hash(&paths, &METRICS_TOKEN, &hash, false)?;
    println!("ok");
    if !args.quiet {
        guidance(&hash);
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
