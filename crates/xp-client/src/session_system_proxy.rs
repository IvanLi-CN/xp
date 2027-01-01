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
        local_inbounds::validate_mixed_listen_port(&self.config, port, true)?;
        let mut candidate = self.config.clone();
        let ingress = candidate
            .ingress
            .get_or_insert_with(ClientIngressConfig::default);
        ingress.mixed_listen =
            std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port);
        candidate.validate_with(self.profile)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        crate::client_log::info(format!("system proxy port updated to {port}"));
        Ok(())
    }

    /// Picks and applies a free system proxy inbound port; requires a disconnected session.
    pub async fn randomize_mixed_listen_port(&mut self) -> Result<u16> {
        ensure!(
            self.runtime.is_none(),
            "disconnect before changing system proxy port"
        );
        let port = local_inbounds::allocate_mixed_listen_port(&self.config)?;
        self.set_mixed_listen_port(port).await?;
        crate::client_log::info(format!("system proxy randomized port to {port}"));
        Ok(port)
    }

    /// Enables or disables LAN sharing for the system proxy inbound port.
    ///
    /// Requires a disconnected session.
    pub async fn set_mixed_listen_allow_lan(&mut self, allow_lan: bool) -> Result<()> {
        ensure!(
            self.runtime.is_none(),
            "disconnect before changing system proxy LAN sharing"
        );
        if self.mixed_listen_allow_lan() == allow_lan {
            return Ok(());
        }
        let mut candidate = self.config.clone();
        let ingress = candidate
            .ingress
            .get_or_insert_with(ClientIngressConfig::default);
        ingress.mixed_listen_allow_lan = allow_lan;
        let port = ingress.mixed_listen.port();
        local_inbounds::validate_mixed_listen_port(&candidate, port, true)?;
        candidate.validate_with(self.profile)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        crate::client_log::info(format!(
            "system proxy LAN sharing {}",
            if allow_lan { "enabled" } else { "disabled" }
        ));
        Ok(())
    }
}
