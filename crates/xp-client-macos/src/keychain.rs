//! Optional macOS Keychain storage wrapper for sensitive client tokens.

use crate::system_proxy::CommandRunner;
use anyhow::Result;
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

    pub fn set_secret(&self, account: &str, secret: &str) -> Result<()> {
        self.runner.run(
            "/usr/bin/security",
            &[
                "add-generic-password",
                "-U",
                "-s",
                &self.service,
                "-a",
                account,
                "-w",
                secret,
            ],
        )?;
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
}
