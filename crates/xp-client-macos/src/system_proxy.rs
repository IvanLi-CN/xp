//! macOS system proxy snapshot manager (`networksetup` / `scutil`) with crash recovery.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// Abstraction over macOS CLI tools so unit tests never mutate live host networking.
pub trait CommandRunner: Send + Sync + 'static {
    fn run(&self, program: &str, args: &[&str]) -> Result<String>;

    fn run_stdin(&self, program: &str, args: &[&str], _stdin_data: &str) -> Result<String> {
        self.run(program, args)
    }
}

/// Real OS command runner invoking absolute system paths (`/usr/sbin/networksetup`, etc.).
#[derive(Default)]
pub struct OsCommandRunner;

impl CommandRunner for OsCommandRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        let output = Command::new(program)
            .args(args)
            .output()
            .with_context(|| format!("spawn {program}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("{program} {:?} failed: {}", args, stderr.trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn run_stdin(&self, program: &str, args: &[&str], stdin_data: &str) -> Result<String> {
        use std::process::Stdio;
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("spawn {program}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(stdin_data.as_bytes())
                .with_context(|| format!("write stdin to {program}"))?;
        }
        let output = child
            .wait_with_output()
            .with_context(|| format!("wait for {program}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("{program} {:?} failed: {}", args, stderr.trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyEndpointSnapshot {
    pub enabled: bool,
    pub server: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceProxySnapshot {
    pub service: String,
    pub http: ProxyEndpointSnapshot,
    pub https: ProxyEndpointSnapshot,
    pub socks: ProxyEndpointSnapshot,
    pub bypass_domains: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemProxySnapshot {
    pub services: Vec<ServiceProxySnapshot>,
}

const BASE_BYPASS_DOMAINS: &[&str] = &["127.0.0.1", "localhost", "*.local"];

/// Merges original bypass domains, required local defaults, and extra CIDRs without duplicates.
pub fn merged_bypass_domains(original: &[String], extra_bypass_domains: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let push_unique = |out: &mut Vec<String>, raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !out.iter().any(|item| item == trimmed) {
            out.push(trimmed.to_owned());
        }
    };
    for item in original {
        push_unique(&mut out, item);
    }
    for item in BASE_BYPASS_DOMAINS {
        push_unique(&mut out, item);
    }
    for item in extra_bypass_domains {
        push_unique(&mut out, item);
    }
    out
}

/// Saves, applies, restores, and recovers macOS system proxy settings atomically.
pub struct MacosSystemProxyManager {
    snapshot_path: PathBuf,
    runner: Arc<dyn CommandRunner>,
}

impl MacosSystemProxyManager {
    pub fn new(snapshot_path: PathBuf, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            snapshot_path,
            runner,
        }
    }

    pub fn snapshot_path(&self) -> &Path {
        &self.snapshot_path
    }

    pub fn has_stale_snapshot(&self) -> bool {
        self.snapshot_path.exists()
    }

    /// Captures active network service proxies to disk (`0600`) before enabling `listen`.
    pub fn enable_for(&self, listen: SocketAddr, extra_bypass_domains: &[String]) -> Result<()> {
        if !self.snapshot_path.exists() {
            let snapshot = self.capture_snapshot()?;
            save_snapshot_atomic(&self.snapshot_path, &snapshot)?;
        }
        let snapshot = load_snapshot(&self.snapshot_path)?;
        if let Err(err) = self.apply_snapshot_for(&snapshot, listen, extra_bypass_domains) {
            let _ = self.disable_and_restore();
            return Err(err);
        }
        Ok(())
    }

    /// Incrementally refreshes bypass domains when System Proxy Mode is active.
    ///
    /// Strictly a no-op when `!snapshot_path.exists()` so Virtual LAN CIDRs are never written into
    /// `SCPreferences` while System Proxy Mode is off (preventing snapshot poisoning later).
    pub fn update_bypass_domains(&self, extra_bypass_domains: &[String]) -> Result<()> {
        if !self.snapshot_path.exists() {
            return Ok(());
        }
        let snapshot = load_snapshot(&self.snapshot_path)?;
        let present = list_present_services(self.runner.as_ref());
        let mut errors = Vec::new();
        for svc in &snapshot.services {
            let name = svc.service.as_str();
            if present
                .as_ref()
                .is_some_and(|services| !services.contains(name))
            {
                continue;
            }
            let merged = merged_bypass_domains(&svc.bypass_domains, extra_bypass_domains);
            let mut args = vec!["-setproxybypassdomains", name];
            args.extend(merged.iter().map(String::as_str));
            if let Err(err) = self.runner.run("/usr/sbin/networksetup", &args)
                && !is_missing_service_error(&err)
            {
                errors.push(format!("{name}: {err:#}"));
            }
        }
        if !errors.is_empty() {
            bail!("update proxy bypass domains failed: {}", errors.join("; "));
        }
        Ok(())
    }

    fn apply_snapshot_for(
        &self,
        snapshot: &SystemProxySnapshot,
        listen: SocketAddr,
        extra_bypass_domains: &[String],
    ) -> Result<()> {
        let host = listen.ip().to_string();
        let port = listen.port().to_string();
        for svc in &snapshot.services {
            let name = svc.service.as_str();
            self.runner.run(
                "/usr/sbin/networksetup",
                &["-setwebproxy", name, &host, &port],
            )?;
            self.runner
                .run("/usr/sbin/networksetup", &["-setwebproxystate", name, "on"])?;
            self.runner.run(
                "/usr/sbin/networksetup",
                &["-setsecurewebproxy", name, &host, &port],
            )?;
            self.runner.run(
                "/usr/sbin/networksetup",
                &["-setsecurewebproxystate", name, "on"],
            )?;
            self.runner.run(
                "/usr/sbin/networksetup",
                &["-setsocksfirewallproxy", name, &host, &port],
            )?;
            self.runner.run(
                "/usr/sbin/networksetup",
                &["-setsocksfirewallproxystate", name, "on"],
            )?;
            let merged = merged_bypass_domains(&svc.bypass_domains, extra_bypass_domains);
            let mut args = vec!["-setproxybypassdomains", name];
            args.extend(merged.iter().map(String::as_str));
            self.runner.run("/usr/sbin/networksetup", &args)?;
        }
        Ok(())
    }

    /// Restores the exact saved system proxy state and removes the snapshot file.
    pub fn disable_and_restore(&self) -> Result<()> {
        if !self.snapshot_path.exists() {
            return Ok(());
        }
        let snapshot = load_snapshot(&self.snapshot_path)?;
        let present = list_present_services(self.runner.as_ref());
        let mut errors = Vec::new();
        for svc in &snapshot.services {
            let name = svc.service.as_str();
            if present
                .as_ref()
                .is_some_and(|services| !services.contains(name))
            {
                continue;
            }
            let record = |res: Result<()>, errors: &mut Vec<String>| {
                if let Err(err) = res
                    && !is_missing_service_error(&err)
                {
                    errors.push(format!("{name}: {err:#}"));
                }
            };
            record(
                restore_proxy_entry(
                    self.runner.as_ref(),
                    name,
                    "-setwebproxy",
                    "-setwebproxystate",
                    &svc.http,
                ),
                &mut errors,
            );
            record(
                restore_proxy_entry(
                    self.runner.as_ref(),
                    name,
                    "-setsecurewebproxy",
                    "-setsecurewebproxystate",
                    &svc.https,
                ),
                &mut errors,
            );
            record(
                restore_proxy_entry(
                    self.runner.as_ref(),
                    name,
                    "-setsocksfirewallproxy",
                    "-setsocksfirewallproxystate",
                    &svc.socks,
                ),
                &mut errors,
            );
            let bypass_res = if svc.bypass_domains.is_empty() {
                self.runner.run(
                    "/usr/sbin/networksetup",
                    &["-setproxybypassdomains", name, "Empty"],
                )
            } else {
                let mut args = vec!["-setproxybypassdomains", name];
                let refs: Vec<&str> = svc.bypass_domains.iter().map(String::as_str).collect();
                args.extend(refs);
                self.runner.run("/usr/sbin/networksetup", &args)
            };
            record(bypass_res.map(|_| ()), &mut errors);
        }
        if !errors.is_empty() {
            bail!("restore system proxy failed: {}", errors.join("; "));
        }
        match std::fs::remove_file(&self.snapshot_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).context("remove proxy snapshot"),
        }
    }

    /// Recovers a leftover snapshot after an unclean exit (`SIGKILL` / crash).
    pub fn recover_stale_snapshot(&self) -> Result<()> {
        self.disable_and_restore()
    }

    fn capture_snapshot(&self) -> Result<SystemProxySnapshot> {
        let mut services = Vec::new();
        for service in resolve_target_services(self.runner.as_ref())? {
            let http = parse_proxy_info(
                &self
                    .runner
                    .run("/usr/sbin/networksetup", &["-getwebproxy", &service])?,
            );
            let https = parse_proxy_info(
                &self
                    .runner
                    .run("/usr/sbin/networksetup", &["-getsecurewebproxy", &service])?,
            );
            let socks = parse_proxy_info(&self.runner.run(
                "/usr/sbin/networksetup",
                &["-getsocksfirewallproxy", &service],
            )?);
            let bypass_raw = self.runner.run(
                "/usr/sbin/networksetup",
                &["-getproxybypassdomains", &service],
            )?;
            let bypass_domains = parse_bypass_domains(&bypass_raw);
            services.push(ServiceProxySnapshot {
                service,
                http,
                https,
                socks,
                bypass_domains,
            });
        }
        Ok(SystemProxySnapshot { services })
    }
}

fn list_present_services(runner: &dyn CommandRunner) -> Option<std::collections::BTreeSet<String>> {
    runner
        .run("/usr/sbin/networksetup", &["-listallnetworkservices"])
        .ok()
        .and_then(|raw| {
            let names: std::collections::BTreeSet<String> = raw
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("An asterisk"))
                .map(|l| l.trim_start_matches('*').trim().to_owned())
                .filter(|l| !l.is_empty())
                .collect();
            (!names.is_empty()).then_some(names)
        })
}

fn is_missing_service_error(err: &anyhow::Error) -> bool {
    format!("{err:#}").contains("is not a recognized network service")
}

fn restore_proxy_entry(
    runner: &dyn CommandRunner,
    service: &str,
    set_cmd: &str,
    state_cmd: &str,
    entry: &ProxyEndpointSnapshot,
) -> Result<()> {
    if !entry.server.is_empty() {
        let port = entry.port.to_string();
        runner.run(
            "/usr/sbin/networksetup",
            &[set_cmd, service, &entry.server, &port],
        )?;
    }
    let state = if entry.enabled { "on" } else { "off" };
    runner.run("/usr/sbin/networksetup", &[state_cmd, service, state])?;
    Ok(())
}

pub fn parse_enabled_services(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with("An asterisk") && !line.starts_with('*')
        })
        .map(str::to_owned)
        .collect()
}

/// Parses `networksetup -listnetworkserviceorder` into enabled `(service_name, device)` pairs.
/// Skips disabled entries (`(*) ...`), empty devices, and virtual `utun*`/`lo*` interfaces.
pub fn parse_network_service_order(output: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut current_name: Option<String> = None;
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("An asterisk") {
            continue;
        }
        if line.starts_with("(*)") {
            current_name = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix('(')
            && let Some((index, name)) = rest.split_once(')')
            && !index.is_empty()
            && index.bytes().all(|b| b.is_ascii_digit())
        {
            let trimmed = name.trim();
            current_name = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            continue;
        }
        if let Some(name) = current_name.as_ref()
            && line.starts_with("(Hardware Port:")
            && let Some((_, after_device)) = line.rsplit_once("Device:")
        {
            let device = after_device.trim_end_matches(')').trim();
            if !device.is_empty() && !device.starts_with("utun") && !device.starts_with("lo") {
                entries.push((name.clone(), device.to_owned()));
            }
            current_name = None;
        }
    }
    entries
}

/// Resolves target hardware-backed macOS network services for proxy and DNS mutations.
/// Prefers services bound to the active physical uplink, else all ordered hardware services.
pub fn resolve_target_services(runner: &dyn CommandRunner) -> Result<Vec<String>> {
    if let Ok(order_raw) = runner.run("/usr/sbin/networksetup", &["-listnetworkserviceorder"]) {
        let ordered = parse_network_service_order(&order_raw);
        if !ordered.is_empty() {
            if let Ok(uplink) = crate::net_route::detect_physical_uplink(runner) {
                let matched: Vec<String> = ordered
                    .iter()
                    .filter(|(_, dev)| dev == &uplink.interface)
                    .map(|(name, _)| name.clone())
                    .collect();
                if !matched.is_empty() {
                    return Ok(matched);
                }
            }
            return Ok(ordered.into_iter().map(|(name, _)| name).collect());
        }
    }
    let raw_services = runner.run("/usr/sbin/networksetup", &["-listallnetworkservices"])?;
    Ok(parse_enabled_services(&raw_services))
}

pub fn parse_proxy_info(output: &str) -> ProxyEndpointSnapshot {
    let mut enabled = false;
    let mut server = String::new();
    let mut port = 0u16;
    for line in output.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "Enabled" => enabled = val.eq_ignore_ascii_case("Yes"),
            "Server" => server = val.to_owned(),
            "Port" => port = val.parse().unwrap_or(0),
            _ => {}
        }
    }
    ProxyEndpointSnapshot {
        enabled,
        server,
        port,
    }
}

pub fn parse_bypass_domains(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("There aren't any bypass domains"))
        .map(str::to_owned)
        .collect()
}

fn save_snapshot_atomic(path: &Path, snapshot: &SystemProxySnapshot) -> Result<()> {
    let dir = path.parent().context("snapshot path has no parent")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".proxy-snapshot.{}.tmp", std::process::id()));
    let data = serde_json::to_vec_pretty(snapshot)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(&data)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn load_snapshot(path: &Path) -> Result<SystemProxySnapshot> {
    let raw = std::fs::read_to_string(path)?;
    serde_json::from_str(&raw).context("parse proxy snapshot")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    struct FakeRunner {
        state: Mutex<BTreeMap<String, String>>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl FakeRunner {
        fn new() -> Self {
            let mut state = BTreeMap::new();
            state.insert(
                "listallnetworkservices".to_owned(),
                "An asterisk (*) denotes that a network service is disabled.\n\
                 Wi-Fi\n*Disabled Ethernet\nUSB LAN\n"
                    .to_owned(),
            );
            state.insert(
                "http:Wi-Fi".to_owned(),
                "Enabled: Yes\nServer: proxy.corp.local\nPort: 3128\n".to_owned(),
            );
            state.insert(
                "https:Wi-Fi".to_owned(),
                "Enabled: No\nServer: \nPort: 0\n".to_owned(),
            );
            state.insert(
                "socks:Wi-Fi".to_owned(),
                "Enabled: No\nServer: \nPort: 0\n".to_owned(),
            );
            state.insert("bypass:Wi-Fi".to_owned(), "*.internal\n".to_owned());
            state.insert(
                "http:USB LAN".to_owned(),
                "Enabled: No\nServer: \nPort: 0\n".to_owned(),
            );
            state.insert(
                "https:USB LAN".to_owned(),
                "Enabled: No\nServer: \nPort: 0\n".to_owned(),
            );
            state.insert(
                "socks:USB LAN".to_owned(),
                "Enabled: No\nServer: \nPort: 0\n".to_owned(),
            );
            state.insert(
                "bypass:USB LAN".to_owned(),
                "There aren't any bypass domains set on USB LAN.\n".to_owned(),
            );
            Self {
                state: Mutex::new(state),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, _program: &str, args: &[&str]) -> Result<String> {
            self.calls
                .lock()
                .expect("calls")
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            let map = self.state.lock().expect("state");
            match args {
                ["-listallnetworkservices"] => Ok(map["listallnetworkservices"].clone()),
                ["-getwebproxy", s] => Ok(map[&format!("http:{s}")].clone()),
                ["-getsecurewebproxy", s] => Ok(map[&format!("https:{s}")].clone()),
                ["-getsocksfirewallproxy", s] => Ok(map[&format!("socks:{s}")].clone()),
                ["-getproxybypassdomains", s] => Ok(map[&format!("bypass:{s}")].clone()),
                _ => Ok(String::new()),
            }
        }
    }

    #[test]
    fn enables_and_restores_exact_prior_proxy_snapshot() {
        let dir = std::env::temp_dir().join(format!("xp-macos-proxy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let snap_path = dir.join("proxy-snapshot.json");
        let runner = Arc::new(FakeRunner::new());
        let mgr = MacosSystemProxyManager::new(snap_path.clone(), runner.clone());

        let listen: SocketAddr = "127.0.0.1:7890".parse().unwrap();
        let extra = vec!["192.168.31.0/24".to_owned(), "fd00:10::/64".to_owned()];
        mgr.enable_for(listen, &extra).unwrap();
        assert!(mgr.has_stale_snapshot());
        let saved_before = std::fs::read_to_string(&snap_path).unwrap();
        mgr.update_bypass_domains(&["100.64.10.0/24".to_owned(), "192.168.31.0/24".to_owned()])
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&snap_path).unwrap(),
            saved_before,
            "update_bypass_domains must not overwrite proxy-snapshot.json"
        );

        // Simulate restart seeing stale snapshot and restoring exact prior state.
        let recovered = MacosSystemProxyManager::new(snap_path.clone(), runner.clone());
        assert!(recovered.has_stale_snapshot());
        recovered.recover_stale_snapshot().unwrap();
        assert!(!recovered.has_stale_snapshot());

        let calls = runner.calls.lock().unwrap();
        assert!(calls.iter().any(|c| {
            c == &vec![
                "-setproxybypassdomains",
                "Wi-Fi",
                "*.internal",
                "127.0.0.1",
                "localhost",
                "*.local",
                "192.168.31.0/24",
                "fd00:10::/64",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        }));
        assert!(calls.iter().any(|c| {
            c == &vec![
                "-setproxybypassdomains",
                "Wi-Fi",
                "*.internal",
                "127.0.0.1",
                "localhost",
                "*.local",
                "100.64.10.0/24",
                "192.168.31.0/24",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        }));
        assert!(calls.iter().any(|c| {
            c == &vec!["-setwebproxy", "Wi-Fi", "proxy.corp.local", "3128"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        }));
        assert!(calls.iter().any(|c| {
            c == &vec!["-setwebproxystate", "Wi-Fi", "on"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        }));
        assert!(calls.iter().any(|c| {
            c == &vec!["-setproxybypassdomains", "Wi-Fi", "*.internal"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        }));
        assert!(calls.iter().any(|c| {
            c == &vec!["-setproxybypassdomains", "USB LAN", "Empty"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_bypass_domains_is_noop_without_snapshot() {
        let dir = std::env::temp_dir().join(format!("xp-proxy-noop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let snap_path = dir.join("proxy-snapshot.json");
        let runner = Arc::new(FakeRunner::new());
        let mgr = MacosSystemProxyManager::new(snap_path.clone(), runner.clone());

        mgr.update_bypass_domains(&["192.168.31.0/24".to_owned()])
            .unwrap();
        assert!(!snap_path.exists());
        assert!(runner.calls.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    const SAMPLE_SERVICE_ORDER: &str = "\
An asterisk (*) denotes that a network service is disabled.
(1) PPPoE
(Hardware Port: USB 10/100/1000 LAN, Device: en7)

(2) USB 10/100/1000 LAN
(Hardware Port: USB 10/100/1000 LAN, Device: en7)

(3) OpenStick ECM+ACM
(Hardware Port: OpenStick ECM+ACM, Device: en8)

(4) Wi-Fi
(Hardware Port: Wi-Fi, Device: en0)

(*) Old Ethernet
(Hardware Port: Ethernet, Device: en9)

(5) iPhone USB
(Hardware Port: iPhone USB, Device: en6)

(6) Thunderbolt Bridge
(Hardware Port: Thunderbolt Bridge, Device: bridge0)

(7) Tailscale
(Hardware Port: io.tailscale.ipn.macsys, Device: )
";

    struct OrderRunner {
        route_out: Result<String>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl CommandRunner for OrderRunner {
        fn run(&self, program: &str, args: &[&str]) -> Result<String> {
            self.calls
                .lock()
                .expect("calls")
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            match (program, args) {
                ("/usr/sbin/networksetup", ["-listnetworkserviceorder"]) => {
                    Ok(SAMPLE_SERVICE_ORDER.to_owned())
                }
                ("/sbin/route", ["-n", "get", "default"]) => match &self.route_out {
                    Ok(s) => Ok(s.clone()),
                    Err(e) => bail!("{e}"),
                },
                _ => Ok(String::new()),
            }
        }
    }

    #[test]
    fn resolves_only_active_physical_service_and_skips_tailscale() {
        let parsed = parse_network_service_order(SAMPLE_SERVICE_ORDER);
        assert_eq!(parsed.len(), 6);
        assert!(!parsed.iter().any(|(name, _)| name == "Tailscale"));
        assert!(!parsed.iter().any(|(name, _)| name == "Old Ethernet"));

        let runner = OrderRunner {
            route_out: Ok("  gateway: 192.168.1.1\n  interface: en0\n".to_owned()),
            calls: Mutex::new(Vec::new()),
        };
        assert_eq!(resolve_target_services(&runner).unwrap(), vec!["Wi-Fi"]);
    }

    #[test]
    fn falls_back_to_hardware_ordered_services_when_default_route_missing() {
        let runner = OrderRunner {
            route_out: Err(anyhow::anyhow!("no default route")),
            calls: Mutex::new(Vec::new()),
        };
        let services = resolve_target_services(&runner).unwrap();
        assert!(services.contains(&"Wi-Fi".to_owned()));
        assert!(services.contains(&"PPPoE".to_owned()));
        assert!(!services.contains(&"Tailscale".to_owned()));
    }

    struct PartialFailRunner {
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl CommandRunner for PartialFailRunner {
        fn run(&self, _program: &str, args: &[&str]) -> Result<String> {
            self.calls
                .lock()
                .expect("calls")
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            match args {
                ["-listnetworkserviceorder"] => Ok(SAMPLE_SERVICE_ORDER.to_owned()),
                ["-listallnetworkservices"] => Ok("Wi-Fi\n".to_owned()),
                ["-n", "get", "default"] => Ok("  interface: en0\n".to_owned()),
                ["-setsecurewebproxy", "Wi-Fi", ..] => bail!("simulated failure"),
                _ => Ok(String::new()),
            }
        }
    }

    #[test]
    fn enable_for_rolls_back_and_removes_snapshot_on_partial_failure() {
        let dir = std::env::temp_dir().join(format!("xp-proxy-partial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let snap = dir.join("proxy-snapshot.json");
        let runner = Arc::new(PartialFailRunner {
            calls: Mutex::new(Vec::new()),
        });
        let mgr = MacosSystemProxyManager::new(snap.clone(), runner.clone());
        let err = mgr
            .enable_for("127.0.0.1:7890".parse().unwrap(), &[])
            .expect_err("partial failure must error");
        assert!(format!("{err:#}").contains("simulated failure"));
        assert!(!snap.exists(), "rollback must clear snapshot");
        let calls = runner.calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|c| c == &vec!["-setwebproxystate", "Wi-Fi", "off"])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct UnpluggedServiceRunner {
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl CommandRunner for UnpluggedServiceRunner {
        fn run(&self, _program: &str, args: &[&str]) -> Result<String> {
            self.calls
                .lock()
                .expect("calls")
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            match args {
                ["-listallnetworkservices"] => Ok("Wi-Fi\n".to_owned()),
                [_, "USB LAN", ..] => {
                    bail!("USB LAN is not a recognized network service.")
                }
                _ => Ok(String::new()),
            }
        }
    }

    #[test]
    fn disable_and_restore_skips_unplugged_service_and_restores_wifi() {
        let dir = std::env::temp_dir().join(format!("xp-proxy-unplug-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let snap = dir.join("proxy-snapshot.json");
        let saved = SystemProxySnapshot {
            services: vec![
                ServiceProxySnapshot {
                    service: "USB LAN".to_owned(),
                    http: ProxyEndpointSnapshot::default(),
                    https: ProxyEndpointSnapshot::default(),
                    socks: ProxyEndpointSnapshot::default(),
                    bypass_domains: Vec::new(),
                },
                ServiceProxySnapshot {
                    service: "Wi-Fi".to_owned(),
                    http: ProxyEndpointSnapshot::default(),
                    https: ProxyEndpointSnapshot::default(),
                    socks: ProxyEndpointSnapshot::default(),
                    bypass_domains: vec!["localhost".to_owned()],
                },
            ],
        };
        save_snapshot_atomic(&snap, &saved).unwrap();
        let runner = Arc::new(UnpluggedServiceRunner {
            calls: Mutex::new(Vec::new()),
        });
        let mgr = MacosSystemProxyManager::new(snap.clone(), runner.clone());
        mgr.disable_and_restore().unwrap();
        assert!(!snap.exists());
        let calls = runner.calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|c| c == &vec!["-setwebproxystate", "Wi-Fi", "off"])
        );
        assert!(
            calls
                .iter()
                .any(|c| c == &vec!["-setproxybypassdomains", "Wi-Fi", "localhost"])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
