use super::*;

impl ClientSession {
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
        let runtime_owns_port = self.runtime.is_some()
            && self
                .active_local_proxy_addr()
                .is_some_and(|addr| addr.port() == port);
        let check_bind = !runtime_owns_port;
        local_inbounds::validate_mixed_listen_port(&candidate, port, check_bind)?;
        candidate.validate_with(self.profile)?;
        Ok(candidate)
    }
}
