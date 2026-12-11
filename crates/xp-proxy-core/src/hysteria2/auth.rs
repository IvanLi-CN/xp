//! Hysteria2 authentication strings and congestion-control hints.

use super::Hysteria2Error;

/// Parsed `userpass` credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPass {
    pub username: String,
    pub password: String,
}

/// Parses `username:password` and lowercases the username, matching the official
/// `userpass` authenticator.
pub fn parse_userpass(value: &str) -> Result<UserPass, Hysteria2Error> {
    let (username, password) = value.split_once(':').ok_or(Hysteria2Error::InvalidAuth)?;
    if username.is_empty() || password.is_empty() {
        return Err(Hysteria2Error::InvalidAuth);
    }
    Ok(UserPass {
        username: username.to_ascii_lowercase(),
        password: password.to_owned(),
    })
}

/// `Hysteria-CC-RX` value: a fixed byte rate or the `auto` sentinel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CcRx {
    Auto,
    Rate(u64),
}

impl CcRx {
    pub fn parse(value: &str) -> Result<Self, Hysteria2Error> {
        if value.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        value
            .parse::<u64>()
            .map(Self::Rate)
            .map_err(|_| Hysteria2Error::InvalidAuth)
    }

    pub fn header_value(self) -> String {
        match self {
            Self::Auto => "auto".to_owned(),
            Self::Rate(rate) => rate.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userpass_requires_both_parts() {
        assert!(matches!(
            parse_userpass("user"),
            Err(Hysteria2Error::InvalidAuth)
        ));
        assert!(matches!(
            parse_userpass(":pass"),
            Err(Hysteria2Error::InvalidAuth)
        ));
        assert!(matches!(
            parse_userpass("user:"),
            Err(Hysteria2Error::InvalidAuth)
        ));
    }

    #[test]
    fn userpass_lowercases_the_username_only() {
        let parsed = parse_userpass("UserABC:PassWord").expect("parse");
        assert_eq!(parsed.username, "userabc");
        assert_eq!(parsed.password, "PassWord");
    }

    #[test]
    fn cc_rx_parses_auto_and_rates() {
        assert_eq!(CcRx::parse("auto").expect("auto"), CcRx::Auto);
        assert_eq!(CcRx::parse("AUTO").expect("auto"), CcRx::Auto);
        assert_eq!(CcRx::parse("0").expect("rate"), CcRx::Rate(0));
        assert_eq!(CcRx::parse("1048576").expect("rate"), CcRx::Rate(1_048_576));
        assert!(matches!(
            CcRx::parse("1mbps"),
            Err(Hysteria2Error::InvalidAuth)
        ));
    }

    #[test]
    fn cc_rx_renders_the_header_value() {
        assert_eq!(CcRx::Auto.header_value(), "auto");
        assert_eq!(CcRx::Rate(42).header_value(), "42");
    }
}
