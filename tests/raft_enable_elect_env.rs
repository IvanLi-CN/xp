use std::ffi::OsString;

use clap::Parser;
use xp::config::Cli;

const ENV_KEY: &str = "XP_RAFT_ENABLE_ELECT";

struct EnvGuard {
    previous: Option<OsString>,
}

impl EnvGuard {
    fn capture() -> Self {
        Self {
            previous: std::env::var_os(ENV_KEY),
        }
    }

    fn set(&self, value: &str) {
        unsafe { std::env::set_var(ENV_KEY, value) };
    }

    fn remove(&self) {
        unsafe { std::env::remove_var(ENV_KEY) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => unsafe { std::env::set_var(ENV_KEY, value) },
            None => unsafe { std::env::remove_var(ENV_KEY) },
        }
    }
}

#[test]
fn raft_enable_elect_env_var_parsing() {
    let guard = EnvGuard::capture();

    guard.remove();
    let default_cli = Cli::try_parse_from(["xp"]).unwrap();
    assert!(default_cli.config.raft_enable_elect);

    guard.set("false");
    let disabled_cli = Cli::try_parse_from(["xp"]).unwrap();
    assert!(!disabled_cli.config.raft_enable_elect);

    guard.set("true");
    let enabled_cli = Cli::try_parse_from(["xp"]).unwrap();
    assert!(enabled_cli.config.raft_enable_elect);

    guard.set("invalid");
    assert!(Cli::try_parse_from(["xp"]).is_err());

    guard.set("");
    assert!(Cli::try_parse_from(["xp"]).is_err());

    guard.set("false");
    let overridden_cli = Cli::try_parse_from(["xp", "--raft-enable-elect", "true"]).unwrap();
    assert!(overridden_cli.config.raft_enable_elect);
}
