//! `xp-ops admin-token show|set`.

use crate::ops::cli::{AdminTokenSetArgs, AdminTokenShowArgs, ExitError};
use crate::ops::paths::Paths;
use crate::ops::token_env::{EnvHashSpec, persist_hash, resolve_hash, show_hash};

const ADMIN_TOKEN: EnvHashSpec = EnvHashSpec {
    hash_key: "XP_ADMIN_TOKEN_HASH",
    obsolete_plaintext_key: Some("XP_ADMIN_TOKEN"),
    label: "admin token",
};

pub async fn cmd_admin_token_show(paths: Paths, args: AdminTokenShowArgs) -> Result<(), ExitError> {
    show_hash(&paths, &ADMIN_TOKEN, args.redacted)
}

pub async fn cmd_admin_token_set(paths: Paths, args: AdminTokenSetArgs) -> Result<(), ExitError> {
    let hash = resolve_hash(
        &ADMIN_TOKEN,
        args.hash.as_deref(),
        args.token.as_deref(),
        args.token_stdin,
    )?
    .hash;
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
