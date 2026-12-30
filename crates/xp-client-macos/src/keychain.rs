//! Optional macOS Keychain storage wrapper for sensitive client tokens.

use crate::system_proxy::CommandRunner;
use anyhow::{Context, Result, bail};
use std::sync::Arc;

pub const KEYCHAIN_SERVICE: &str = "cc.ivanli.xp.client";
pub const VLAN_PEER_KEY_ACCOUNT: &str = "vlan-peer-ed25519-key";
const HEX_PREFIX: &str = "xphex:";

/// Stores and reads subscription/credential secrets via `/usr/bin/security`.
pub struct MacosKeychain {
    service: String,
    runner: Arc<dyn CommandRunner>,
}

impl MacosKeychain {
    pub fn new(service: impl Into<String>, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            service: service.into(),
            runner,
        }
    }

    /// Writes a secret via `security -i` stdin using printable hex encoding so secrets never
    /// appear in `argv` and cannot be corrupted by `security -i`'s tokenizer.
    pub fn set_secret(&self, account: &str, secret: &str) -> Result<()> {
        if has_line_break_or_nul(&self.service) || has_line_break_or_nul(account) {
            bail!("keychain service and account must not contain line breaks or NUL bytes");
        }
        let encoded = format!("{HEX_PREFIX}{}", encode_hex(secret.as_bytes()));
        let cmd = format!(
            "add-generic-password -U -s {} -a {} -w {}\n",
            quote_security_double(&self.service),
            quote_security_double(account),
            encoded,
        );
        self.runner.run_stdin("/usr/bin/security", &["-i"], &cmd)?;
        Ok(())
    }

    pub fn get_secret(&self, account: &str) -> Result<Option<String>> {
        match self.runner.run(
            "/usr/bin/security",
            &[
                "find-generic-password",
                "-w",
                "-s",
                &self.service,
                "-a",
                account,
            ],
        ) {
            Ok(out) => {
                let raw = out.trim_end_matches(['\r', '\n']);
                if let Some(hex) = raw.strip_prefix(HEX_PREFIX) {
                    let bytes = decode_hex(hex).context("decode keychain secret")?;
                    let text =
                        String::from_utf8(bytes).context("keychain secret is not valid UTF-8")?;
                    Ok(Some(text))
                } else {
                    Ok(Some(raw.to_owned()))
                }
            }
            Err(err) if is_item_not_found(&err) => Ok(None),
            Err(err) => Err(err).context("read keychain secret"),
        }
    }

    pub fn delete_secret(&self, account: &str) -> Result<()> {
        match self.runner.run(
            "/usr/bin/security",
            &[
                "delete-generic-password",
                "-s",
                &self.service,
                "-a",
                account,
            ],
        ) {
            Ok(_) => Ok(()),
            Err(err) if is_item_not_found(&err) => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Loads or creates the persistent Virtual LAN Ed25519 seed in macOS Keychain.
///
/// Strictly fail-closed: locked Keychain errors or corrupt entries return `Err` without
/// regenerating a new identity or falling back to a plaintext file.
pub fn load_or_create_vlan_peer_seed(kc: &MacosKeychain) -> Result<[u8; 32]> {
    match kc.get_secret(VLAN_PEER_KEY_ACCOUNT)? {
        Some(raw) => xp_proxy_core::vlan_auth::decode_key_b64(&raw)
            .map_err(|err| anyhow::anyhow!("stored Virtual LAN peer key is invalid: {err}")),
        None => {
            let seed = xp_proxy_core::vlan_auth::generate_seed()
                .map_err(|err| anyhow::anyhow!("generate Virtual LAN peer key: {err}"))?;
            let encoded = xp_proxy_core::vlan_auth::encode_key_b64(&seed);
            kc.set_secret(VLAN_PEER_KEY_ACCOUNT, &encoded)?;
            Ok(seed)
        }
    }
}

fn is_item_not_found(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("could not be found") || text.contains("SecKeychainSearchCopyNext")
}

fn has_line_break_or_nul(value: &str) -> bool {
    value.bytes().any(|b| matches!(b, b'\n' | b'\r' | b'\0'))
}

fn quote_security_double(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 0x0f)] as char);
    }
    out
}

fn decode_hex(hex: &str) -> Result<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        bail!("odd-length hex secret");
    }
    let val = |b: u8| -> Result<u8> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => bail!("invalid hex digit in keychain secret"),
        }
    };
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        out.push((val(pair[0])? << 4) | val(pair[1])?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingKeychainRunner {
        argv_calls: Mutex<Vec<Vec<String>>>,
        stdin_calls: Mutex<Vec<(Vec<String>, String)>>,
        stored: Mutex<Option<String>>,
        read_error: Mutex<Option<&'static str>>,
    }

    impl CommandRunner for RecordingKeychainRunner {
        fn run(&self, _program: &str, args: &[&str]) -> Result<String> {
            self.argv_calls
                .lock()
                .expect("argv")
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            match args {
                ["find-generic-password", "-w", "-s", _, "-a", _] => {
                    if let Some(msg) = *self.read_error.lock().expect("read_error") {
                        bail!("{msg}");
                    }
                    self.stored
                        .lock()
                        .expect("stored")
                        .clone()
                        .map(|s| format!("{s}\n"))
                        .ok_or_else(|| anyhow::anyhow!("The specified item could not be found"))
                }
                ["delete-generic-password", "-s", _, "-a", _] => {
                    let mut guard = self.stored.lock().expect("stored");
                    if guard.take().is_some() {
                        Ok(String::new())
                    } else {
                        bail!("The specified item could not be found")
                    }
                }
                _ => Ok(String::new()),
            }
        }

        fn run_stdin(&self, _program: &str, args: &[&str], stdin_data: &str) -> Result<String> {
            self.stdin_calls.lock().expect("stdin").push((
                args.iter().map(|s| (*s).to_owned()).collect(),
                stdin_data.to_owned(),
            ));
            if let Some(rest) = stdin_data.split(" -w ").nth(1)
                && let Some(val) = rest.strip_suffix('\n')
            {
                *self.stored.lock().expect("stored") = Some(val.to_owned());
            }
            Ok(String::new())
        }
    }

    #[test]
    fn set_secret_uses_stdin_hex_and_round_trips_special_chars() {
        let runner = Arc::new(RecordingKeychainRunner::default());
        let kc = MacosKeychain::new(KEYCHAIN_SERVICE, runner.clone());
        let secret = "s3cr'et\\val\"ue $HOME 密钥 \t ";

        kc.set_secret("sub-token", secret).unwrap();
        {
            let argv_calls = runner.argv_calls.lock().unwrap();
            assert!(argv_calls.is_empty());
            let stdin_calls = runner.stdin_calls.lock().unwrap();
            assert_eq!(stdin_calls.len(), 1);
            assert_eq!(stdin_calls[0].0, vec!["-i"]);
            assert!(!stdin_calls[0].0.iter().any(|a| a.contains("s3cr")));
            assert!(stdin_calls[0].1.contains("-w xphex:"));
            assert!(!stdin_calls[0].1.contains("s3cr"));
        }

        assert_eq!(kc.get_secret("sub-token").unwrap().as_deref(), Some(secret));
        kc.delete_secret("sub-token").unwrap();
        // Deleting a missing entry succeeds idempotently.
        kc.delete_secret("sub-token").unwrap();
        assert_eq!(kc.get_secret("sub-token").unwrap(), None);
    }

    #[test]
    fn get_secret_propagates_locked_keychain_errors() {
        let runner = Arc::new(RecordingKeychainRunner::default());
        *runner.read_error.lock().unwrap() = Some("User interaction is not allowed.");
        let kc = MacosKeychain::new(KEYCHAIN_SERVICE, runner);
        let err = kc.get_secret("sub-token").expect_err("must propagate");
        assert!(format!("{err:#}").contains("User interaction is not allowed."));
    }

    #[test]
    fn set_secret_rejects_control_characters_in_identifiers() {
        let runner = Arc::new(RecordingKeychainRunner::default());
        let kc = MacosKeychain::new(KEYCHAIN_SERVICE, runner);
        assert!(kc.set_secret("bad\racct", "ok").is_err());
        assert!(kc.set_secret("bad\nacct", "ok").is_err());
        assert!(kc.set_secret("bad\0acct", "ok").is_err());
    }

    #[test]
    fn vlan_peer_seed_generates_once_and_fails_closed_on_lock_or_corruption() {
        let runner = Arc::new(RecordingKeychainRunner::default());
        let kc = MacosKeychain::new(KEYCHAIN_SERVICE, runner.clone());

        let first = load_or_create_vlan_peer_seed(&kc).expect("generate seed");
        let second = load_or_create_vlan_peer_seed(&kc).expect("reload same seed");
        assert_eq!(first, second);
        let stdin_calls = runner.stdin_calls.lock().unwrap();
        assert_eq!(stdin_calls.len(), 1);
        assert!(stdin_calls[0].1.contains(VLAN_PEER_KEY_ACCOUNT));
        assert!(stdin_calls[0].1.contains("-w xphex:"));
        assert!(runner.argv_calls.lock().unwrap().iter().all(|args| {
            !args
                .iter()
                .any(|a| a == &xp_proxy_core::vlan_auth::encode_key_b64(&first))
        }));
        drop(stdin_calls);

        // Corrupt entry must fail closed without overwriting.
        *runner.stored.lock().unwrap() = Some("not-a-valid-seed".to_owned());
        let err = load_or_create_vlan_peer_seed(&kc).expect_err("corrupt key must fail");
        assert!(format!("{err:#}").contains("invalid"), "{err:#}");
        assert_eq!(runner.stdin_calls.lock().unwrap().len(), 1);

        // Locked Keychain must fail closed without regenerating or falling back.
        *runner.stored.lock().unwrap() = None;
        *runner.read_error.lock().unwrap() = Some("User interaction is not allowed.");
        let lock_err = load_or_create_vlan_peer_seed(&kc).expect_err("locked keychain must fail");
        assert!(
            format!("{lock_err:#}").contains("User interaction is not allowed."),
            "{lock_err:#}"
        );
        assert_eq!(runner.stdin_calls.lock().unwrap().len(), 1);
    }
}
