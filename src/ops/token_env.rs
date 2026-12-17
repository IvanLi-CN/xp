//! Shared `/etc/xp/xp.env` handling for hashed credentials.
//!
//! Both the admin token and the read-only metrics scrape credential are stored as argon2id PHC
//! strings under their own key. Every node holds the same scrape hash; it never enters Raft, a log
//! line, an API response or the Web bundle.

use std::io::Read;

use crate::admin_token::{
    hash_admin_token_argon2id, is_default_admin_token_hash_profile, is_verifiable_admin_token_hash,
    parse_admin_token_hash as parse_phc, verify_admin_token,
};
use crate::ops::cli::ExitError;
use crate::ops::paths::Paths;
use crate::ops::util::{
    chmod, ensure_dir, is_test_root, shell_quote_single, shell_unquote_wrapping_quotes,
    write_string_if_changed,
};

/// The management credential key on a host-managed node.
pub(crate) const ADMIN_TOKEN_KEY: &str = "XP_ADMIN_TOKEN_HASH";

/// The read-only scrape credential key; it grants nothing but metrics publication.
pub(crate) const METRICS_TOKEN_KEY: &str = "XP_METRICS_SCRAPE_TOKEN_HASH";

/// One hashed credential key in `/etc/xp/xp.env`.
pub(crate) struct EnvHashSpec {
    pub(crate) hash_key: &'static str,
    /// A legacy plaintext key that is dropped from the file unless the operator keeps it.
    pub(crate) obsolete_plaintext_key: Option<&'static str>,
    /// Human label used in error messages.
    pub(crate) label: &'static str,
    /// Whether `--hash` must use the exact default profile.
    ///
    /// The admin credential's rotation contract demands `m=4096,t=3,p=1`; the scrape credential
    /// only has to be verifiable by this build, because a cheaper in-profile hash is verified with
    /// its own parameters and keeps publication on.
    pub(crate) require_default_profile: bool,
}

impl EnvHashSpec {
    fn stored(&self, raw: &str) -> Option<String> {
        stored_value(raw, self.hash_key)
    }
}

/// The value an `/etc/xp/xp.env` body stores under `hash_key`, if it stores one.
fn stored_value(raw: &str, hash_key: &str) -> Option<String> {
    // The runtime loads the last assignment, so a stale empty default above a written hash must
    // not decide the result.
    let mut found = None;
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
        found = if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        };
    }
    found
}

/// The hash already stored for `hash_key`, so a command can refuse a duplicate credential.
pub(crate) fn existing_hash(paths: &Paths, hash_key: &str) -> Option<String> {
    std::fs::read_to_string(paths.etc_xp_env())
        .ok()
        .and_then(|raw| stored_value(&raw, hash_key))
}

/// Whether a pending credential duplicates the other one, in the env file or in the service
/// environment.
///
/// Both directions matter: the scrape credential is broadcast to every node and held by the
/// collector, so letting either command install it as the admin token would hand a read-only secret
/// the whole management API. Argon2id salts randomly, so the plaintext is compared by verification,
/// not only the hash string. A container node keeps both credentials in the `environment:` block
/// instead of `/etc/xp/xp.env`, so the file alone would leave the guard switched off there.
pub(crate) fn duplicates_stored_credential(
    paths: &Paths,
    other: &EnvHashSpec,
    plaintext: Option<&str>,
    hash: &str,
) -> bool {
    let file = std::fs::read_to_string(paths.etc_xp_env()).unwrap_or_default();
    // A node may still carry the legacy plaintext key instead of the hash, in the file or in the
    // service environment.
    let stored_plaintext = other
        .obsolete_plaintext_key
        .and_then(|key| stored_value(&file, key).or_else(|| env_value(key)));
    duplicates_credential(
        existing_hash(paths, other.hash_key),
        env_value(other.hash_key),
        stored_plaintext,
        plaintext,
        hash,
    )
}

/// The value an environment variable carries, unquoted, unless it is empty.
fn env_value(key: &str) -> Option<String> {
    let raw = std::env::var(key).ok()?;
    let value = shell_unquote_wrapping_quotes(&raw);
    (!value.is_empty()).then(|| value.to_string())
}

/// The duplicate rule over every place the other credential can be stored.
fn duplicates_credential(
    file_hash: Option<String>,
    env_hash: Option<String>,
    env_plaintext: Option<String>,
    plaintext: Option<&str>,
    hash: &str,
) -> bool {
    let stored = [file_hash.as_deref(), env_hash.as_deref()];
    if stored.iter().flatten().any(|candidate| *candidate == hash) {
        return true;
    }
    if let (Some(candidate), Some(plaintext)) = (env_plaintext.as_deref(), plaintext)
        && candidate == plaintext
    {
        return true;
    }
    let Some(plaintext) = plaintext else {
        return false;
    };
    stored.iter().flatten().any(|candidate| {
        parse_phc(candidate).is_some_and(|expected| verify_admin_token(plaintext, &expected))
    })
}

pub(crate) fn show_hash(
    paths: &Paths,
    spec: &EnvHashSpec,
    redacted: bool,
) -> Result<(), ExitError> {
    println!("{}", rendered_hash(paths, spec, redacted)?);
    Ok(())
}

/// The text `show` prints: the stored PHC, or its redacted form.
pub(crate) fn rendered_hash(
    paths: &Paths,
    spec: &EnvHashSpec,
    redacted: bool,
) -> Result<String, ExitError> {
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
    Ok(if redacted { redact(&hash) } else { hash })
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
        if spec.require_default_profile && !is_default_admin_token_hash_profile(&hash) {
            return Err(ExitError::new(
                2,
                "invalid_input: --hash must use argon2id m=4096,t=3,p=1",
            ));
        }
        // A hash inside the profile bounds can still be one this build never verifies, for example
        // a salt that decodes below the Argon2 minimum. Writing it would succeed and then silently
        // disable publication, or lock the admin API out of every credential.
        if !is_verifiable_admin_token_hash(&hash) {
            return Err(ExitError::new(
                2,
                "invalid_input: --hash is an argon2id PHC this build cannot verify",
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
        // Match the key the way the read path does: an indented `KEY=value` is the same key, so
        // leaving it behind would duplicate it — `show` would report the stale first line while the
        // runtime loads the last one.
        let key_view = line.trim_start();
        if key_view.starts_with(&hash_prefix) {
            continue;
        }
        if !keep_plaintext
            && obsolete_prefix
                .as_deref()
                .is_some_and(|prefix| key_view.starts_with(prefix))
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

#[cfg(test)]
mod tests {
    use super::duplicates_credential;

    const HASH: &str = "$argon2id$v=19$m=4096,t=3,p=1$VALUE$DIGEST";
    const OTHER: &str = "$argon2id$v=19$m=4096,t=3,p=1$OTHER$DIGEST";

    #[test]
    fn the_env_file_hash_is_a_duplicate() {
        assert!(duplicates_credential(
            Some(HASH.to_string()),
            None,
            None,
            None,
            HASH
        ));
    }

    #[test]
    fn the_service_environment_hash_is_a_duplicate() {
        // A container node has no /etc/xp/xp.env, so the guard must read the environment too.
        assert!(duplicates_credential(
            None,
            Some(HASH.to_string()),
            None,
            None,
            HASH
        ));
    }

    #[test]
    fn a_plaintext_only_environment_is_a_duplicate() {
        assert!(duplicates_credential(
            None,
            None,
            Some("plaintext-secret".to_string()),
            Some("plaintext-secret"),
            OTHER
        ));
    }

    #[test]
    fn unrelated_credentials_are_not_duplicates() {
        assert!(!duplicates_credential(
            Some(HASH.to_string()),
            Some(HASH.to_string()),
            Some("plaintext-secret".to_string()),
            Some("another-secret"),
            OTHER
        ));
    }
}
