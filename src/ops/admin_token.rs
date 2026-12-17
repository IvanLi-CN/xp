//! `xp-ops admin-token show|set`.

use crate::ops::cli::{AdminTokenSetArgs, AdminTokenShowArgs, ExitError};
use crate::ops::paths::Paths;
use crate::ops::token_env::{
    ADMIN_TOKEN_KEY, EnvHashSpec, duplicates_stored_credential, persist_hash, resolve_hash,
    show_hash,
};

pub(crate) const ADMIN_TOKEN: EnvHashSpec = EnvHashSpec {
    hash_key: ADMIN_TOKEN_KEY,
    obsolete_plaintext_key: Some("XP_ADMIN_TOKEN"),
    label: "admin token",
    require_default_profile: true,
};

pub async fn cmd_admin_token_show(paths: Paths, args: AdminTokenShowArgs) -> Result<(), ExitError> {
    show_hash(&paths, &ADMIN_TOKEN, args.redacted)
}

pub async fn cmd_admin_token_set(paths: Paths, args: AdminTokenSetArgs) -> Result<(), ExitError> {
    let credential = resolve_hash(
        &ADMIN_TOKEN,
        args.hash.as_deref(),
        args.token.as_deref(),
        args.token_stdin,
    )?;
    // The scrape credential reaches every node and the collector host; installing it here would
    // hand that read-only secret the management API.
    if duplicates_stored_credential(
        &paths,
        &crate::ops::metrics_token::METRICS_TOKEN,
        credential.plaintext.as_deref(),
        &credential.hash,
    ) {
        return Err(ExitError::new(
            2,
            "invalid_input: the admin token must not reuse the metrics scrape token",
        ));
    }
    let hash = credential.hash;
    if args.dry_run {
        // Keep output stable for scripting; only indicate success.
        println!("ok");
        if !args.quiet {
            guidance(&hash);
        }
        return Ok(());
    }
    persist_hash(&paths, &ADMIN_TOKEN, &hash, args.keep_plaintext)?;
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
    eprintln!(
        "- Sync other instances (copy hash): sudo xp-ops admin-token set --hash '{}' && sudo xp-ops xp restart",
        hash
    );
    eprintln!("- Verify (use your plaintext token, not the hash):");
    eprintln!(
        "  curl -fsS -H \"Authorization: Bearer <token>\" http://127.0.0.1:62416/api/admin/config && echo OK"
    );
}
