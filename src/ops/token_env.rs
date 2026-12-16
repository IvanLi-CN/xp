//! Shared `/etc/xp/xp.env` handling for hashed credentials.
//!
//! Both the admin token and the read-only metrics scrape credential are stored as argon2id PHC
//! strings under their own key. Every node holds the same scrape hash; it never enters Raft, a log
//! line, an API response or the Web bundle.

use std::io::Read;

use crate::admin_token::{
    hash_admin_token_argon2id, is_default_admin_token_hash_profile,
    parse_admin_token_hash as parse_phc,
};
use crate::ops::cli::ExitError;
use crate::ops::paths::Paths;
use crate::ops::util::{
    chmod, ensure_dir, is_test_root, shell_quote_single, shell_unquote_wrapping_quotes,
    write_string_if_changed,
};

/// One hashed credential key in `/etc/xp/xp.env`.
pub(crate) struct EnvHashSpec {
    pub(crate) hash_key: &'static str,
    /// A legacy plaintext key that is dropped from the file unless the operator keeps it.
    pub(crate) obsolete_plaintext_key: Option<&'static str>,
    /// Human label used in error messages.
    pub(crate) label: &'static str,
}

impl EnvHashSpec {
    fn stored(&self, raw: &str) -> Option<String> {
        stored_value(raw, self.hash_key)
    }
}

/// The value an `/etc/xp/xp.env` body stores under `hash_key`, if it stores one.
fn stored_value(raw: &str, hash_key: &str) -> Option<String> {
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(value) = line
            .strip_prefix(hash_key)
            .and_then(|rest| rest.strip_prefix('='))
        else {
            continue;
        };
        let value = shell_unquote_wrapping_quotes(value);
        if value.is_empty() {
            return None;
        }
        return Some(value.to_string());
    }
    None
}

/// The hash already stored for `hash_key`, so a command can refuse a duplicate credential.
pub(crate) fn existing_hash(paths: &Paths, hash_key: &str) -> Option<String> {
    std::fs::read_to_string(paths.etc_xp_env())
        .ok()
        .and_then(|raw| stored_value(&raw, hash_key))
}

pub(crate) fn show_hash(
    paths: &Paths,
    spec: &EnvHashSpec,
    redacted: bool,
) -> Result<(), ExitError> {
    let raw = std::fs::read_to_string(paths.etc_xp_env())
        .map_err(|_| ExitError::new(2, "token_missing: /etc/xp/xp.env not found"))?;
    let hash = spec
        .stored(&raw)
        .ok_or_else(|| ExitError::new(2, format!("token_missing: {} not set", spec.hash_key)))?;
    if parse_phc(&hash).is_none() {
        return Err(ExitError::new(
            2,
            format!("token_invalid: {} is present but invalid", spec.hash_key),
        ));
    }
    println!("{}", if redacted { redact(&hash) } else { hash });
    Ok(())
}

/// A credential request turned into the hash to store.
///
/// The supplied plaintext rides along so a caller can reject a secret that duplicates another
/// credential: argon2id salts randomly, so re-hashing a known secret never reproduces its hash.
pub(crate) struct ResolvedCredential {
    pub(crate) hash: String,
    pub(crate) plaintext: Option<String>,
}

/// Turn the command-line credential request into an argon2id PHC string.
pub(crate) fn resolve_hash(
    spec: &EnvHashSpec,
    hash: Option<&str>,
    token: Option<&str>,
    token_stdin: bool,
) -> Result<ResolvedCredential, ExitError> {
    if let Some(hash) = hash {
        let Some(hash) = parse_phc(hash) else {
            return Err(ExitError::new(
                2,
                "invalid_input: --hash must be an argon2id PHC string",
            ));
        };
        if !is_default_admin_token_hash_profile(&hash) {
            return Err(ExitError::new(
                2,
                "invalid_input: --hash must use argon2id m=4096,t=3,p=1",
            ));
        }
        return Ok(ResolvedCredential {
            hash: hash.as_str().to_string(),
            plaintext: None,
        });
    }

    let token = if let Some(token) = token {
        token.to_string()
    } else if token_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| ExitError::new(4, format!("io_error: read stdin: {e}")))?;
        buf.trim().to_string()
    } else {
        return Err(ExitError::new(
            2,
            "invalid_input: provide either --hash or --token / --token-stdin",
        ));
    };

    let hash = hash_admin_token_argon2id(&token)
        .map_err(|e| ExitError::new(2, format!("invalid_input: {} hash: {e}", spec.label)))?;
    Ok(ResolvedCredential {
        hash: hash.as_str().to_string(),
        plaintext: Some(token),
    })
}

/// Replace the key in place, keeping every unrelated line and the file mode.
pub(crate) fn persist_hash(
    paths: &Paths,
    spec: &EnvHashSpec,
    hash: &str,
    keep_plaintext: bool,
) -> Result<(), ExitError> {
    let env_path = paths.etc_xp_env();
    let raw = match std::fs::read_to_string(&env_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(ExitError::new(
                4,
                format!("filesystem_error: read {}: {error}", env_path.display()),
            ));
        }
    };

    let hash_prefix = format!("{}=", spec.hash_key);
    let obsolete_prefix = spec.obsolete_plaintext_key.map(|key| format!("{key}="));
    let mut retained = Vec::<String>::new();
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with(&hash_prefix) {
            continue;
        }
        if !keep_plaintext
            && obsolete_prefix
                .as_deref()
                .is_some_and(|prefix| line.starts_with(prefix))
        {
            continue;
        }
        retained.push(line.to_string());
    }
    let quoted = shell_quote_single(hash).map_err(|e| {
        ExitError::new(
            2,
            format!(
                "invalid_input: {} cannot be written safely: {e}",
                spec.hash_key
            ),
        )
    })?;
    retained.push(format!("{}={quoted}", spec.hash_key));
    let content = format!("{}\n", retained.join("\n"));

    ensure_dir(&paths.etc_xp_dir())
        .map_err(|e| ExitError::new(4, format!("filesystem_error: {e}")))?;
    write_string_if_changed(&env_path, &content)
        .map_err(|e| ExitError::new(4, format!("filesystem_error: {e}")))?;
    chmod(&env_path, 0o640).ok();
    if !is_test_root(paths.root()) {
        let _ = std::process::Command::new("chown")
            .args(["root:xp", env_path.to_string_lossy().as_ref()])
            .status();
    }
    Ok(())
}

fn redact(hash: &str) -> String {
    let len = hash.len();
    if len <= 8 {
        return "*".repeat(len);
    }
    let head = &hash[..4];
    let tail = &hash[len - 4..];
    format!("{head}{}{tail}", "*".repeat(len - 8))
}
