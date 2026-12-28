//! Optional macOS Keychain storage wrapper for sensitive client tokens.

use crate::system_proxy::CommandRunner;
use anyhow::{Result, bail};
use std::sync::Arc;

pub const KEYCHAIN_SERVICE: &str = "cc.ivanli.xp.client";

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

    /// Writes a secret via `security -i` stdin so the secret never appears in process `argv`.
    pub fn set_secret(&self, account: &str, secret: &str) -> Result<()> {
        if has_line_break_or_nul(&self.service)
            || has_line_break_or_nul(account)
            || has_line_break_or_nul(secret)
        {
            bail!("keychain fields must not contain line breaks or NUL bytes");
        }
        let cmd = format!(
            "add-generic-password -U -s {} -a {} -w {}\n",
            quote_security_arg(&self.service),
            quote_security_arg(account),
            quote_security_arg(secret),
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
            Ok(out) => Ok(Some(out.trim_end().to_owned())),
            Err(_) => Ok(None),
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
            Err(err) if err.to_string().contains("could not be found") => Ok(()),
            Err(err) => Err(err),
        }
    }
}

fn has_line_break_or_nul(value: &str) -> bool {
    value.bytes().any(|b| matches!(b, b'\n' | b'\r' | b'\0'))
}

fn quote_security_arg(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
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
    }

    impl CommandRunner for RecordingKeychainRunner {
        fn run(&self, _program: &str, args: &[&str]) -> Result<String> {
            self.argv_calls
                .lock()
                .expect("argv")
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            match args {
                ["find-generic-password", "-w", "-s", _, "-a", _] => self
                    .stored
                    .lock()
                    .expect("stored")
                    .clone()
                    .map(|s| format!("{s}\n"))
                    .ok_or_else(|| anyhow::anyhow!("The specified item could not be found")),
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
            if let Some(rest) = stdin_data.split(" -w '").nth(1)
                && let Some(val) = rest.strip_suffix("'\n")
            {
                *self.stored.lock().expect("stored") = Some(val.replace("'\\''", "'"));
            }
            Ok(String::new())
        }
    }

    #[test]
    fn set_secret_uses_stdin_with_quoting_and_round_trips() {
        let runner = Arc::new(RecordingKeychainRunner::default());
        let kc = MacosKeychain::new(KEYCHAIN_SERVICE, runner.clone());
        let secret = "s3cr'et value $HOME";

        kc.set_secret("sub-token", secret).unwrap();
        {
            let argv_calls = runner.argv_calls.lock().unwrap();
            assert!(argv_calls.is_empty());
            let stdin_calls = runner.stdin_calls.lock().unwrap();
            assert_eq!(stdin_calls.len(), 1);
            assert_eq!(stdin_calls[0].0, vec!["-i"]);
            assert!(!stdin_calls[0].0.iter().any(|a| a.contains("s3cr")));
            assert!(stdin_calls[0].1.contains("-w 's3cr'\\''et value $HOME'\n"));
        }

        assert_eq!(kc.get_secret("sub-token").unwrap().as_deref(), Some(secret));
        kc.delete_secret("sub-token").unwrap();
        // Deleting a missing entry succeeds idempotently.
        kc.delete_secret("sub-token").unwrap();
        assert_eq!(kc.get_secret("sub-token").unwrap(), None);
    }

    #[test]
    fn set_secret_rejects_control_characters() {
        let runner = Arc::new(RecordingKeychainRunner::default());
        let kc = MacosKeychain::new(KEYCHAIN_SERVICE, runner);
        assert!(kc.set_secret("acct", "bad\nline").is_err());
        assert!(kc.set_secret("bad\racct", "ok").is_err());
        assert!(kc.set_secret("acct", "bad\0nul").is_err());
    }
}
