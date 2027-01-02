use super::*;

impl ClientSession {
    /// Changes the system proxy inbound port; requires a disconnected session.
    pub async fn set_mixed_listen_port(&mut self, port: u16) -> Result<()> {
        ensure!(
            self.runtime.is_none(),
            "disconnect before changing system proxy port"
        );
        if self.mixed_listen().port() == port {
            return Ok(());
        }
        self.apply_mixed_listen_config(port, self.allow_lan())
            .await?;
        crate::client_log::info(format!("system proxy port updated to {port}"));
        Ok(())
    }

    /// Picks and applies a free system proxy inbound port; requires a disconnected session.
    pub async fn randomize_mixed_listen_port(&mut self) -> Result<u16> {
        ensure!(
            self.runtime.is_none(),
            "disconnect before changing system proxy port"
        );
        let port = self.pick_mixed_listen_port()?;
        self.set_mixed_listen_port(port).await?;
        crate::client_log::info(format!("system proxy randomized port to {port}"));
        Ok(port)
    }

    /// Enables or disables LAN sharing for all client inbound listeners.
    ///
    /// Requires a disconnected session.
    pub async fn set_allow_lan(&mut self, allow_lan: bool) -> Result<()> {
        ensure!(
            self.runtime.is_none(),
            "disconnect before changing LAN sharing"
        );
        if self.allow_lan() == allow_lan {
            return Ok(());
        }
        self.apply_mixed_listen_config(self.mixed_listen().port(), allow_lan)
            .await?;
        crate::client_log::info(format!(
            "LAN sharing {}",
            if allow_lan { "enabled" } else { "disabled" }
        ));
        Ok(())
    }

    /// Picks a free system proxy port without mutating the configuration.
    pub fn pick_mixed_listen_port(&self) -> Result<u16> {
        local_inbounds::allocate_mixed_listen_port(&self.config)
    }

    /// Validates a pending system proxy port / LAN sharing change without mutating config.
    pub fn validate_mixed_listen_change(&self, port: u16, allow_lan: bool) -> Result<()> {
        self.validated_mixed_listen_candidate(port, allow_lan)
            .map(|_| ())
    }

    /// Persists a system proxy port / LAN sharing change without touching the runtime.
    ///
    /// Callers that change a running runtime must disconnect/reconnect or trigger the host's
    /// connected reload path after this succeeds.
    pub async fn apply_mixed_listen_config(&mut self, port: u16, allow_lan: bool) -> Result<()> {
        if self.mixed_listen().port() == port && self.allow_lan() == allow_lan {
            return Ok(());
        }
        let candidate = self.validated_mixed_listen_candidate(port, allow_lan)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        Ok(())
    }

    fn validated_mixed_listen_candidate(&self, port: u16, allow_lan: bool) -> Result<ClientConfig> {
        let mut candidate = self.config.clone();
        let ingress = candidate
            .ingress
            .get_or_insert_with(ClientIngressConfig::default);
        let loopback_ip = if allow_lan && !ingress.mixed_listen.ip().is_ipv4() {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        } else {
            ingress.mixed_listen.ip()
        };
        ingress.mixed_listen = std::net::SocketAddr::new(loopback_ip, port);
        ingress.allow_lan = allow_lan;
        let check_bind = !(self.runtime.is_some() && port == self.mixed_listen().port());
        local_inbounds::validate_mixed_listen_port(&candidate, port, check_bind)?;
        candidate.validate_with(self.profile)?;
        Ok(candidate)
    }
}
