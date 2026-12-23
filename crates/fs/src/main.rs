mod config;
mod filesystem;
mod grpc_client;
mod pairing;

use std::net::SocketAddr;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "nexus-mount",
    about = "Mount a remote nexus-agent host's files locally"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Mount a remote filesystem via FUSE
    Mount {
        /// Address of the remote agent, e.g. https://192.168.1.50:50051
        #[arg(long, required_unless_present = "discover")]
        remote: Option<String>,

        /// Local directory to mount onto. Must already exist and be empty.
        #[arg(long)]
        mountpoint: String,

        /// Shared-secret auth token. Falls back to NEXUS_AUTH_TOKEN env var.
        /// Not needed if --trusted or --discover is used (paired device).
        #[arg(long, env = "NEXUS_AUTH_TOKEN", required_unless_present_any = ["trusted", "discover"])]
        token: Option<String>,

        /// Path to the agent's TLS certificate. Falls back to NEXUS_CA_CERT env var.
        /// Not needed if --trusted or --discover is used (the paired host's cert is in trusted-certs.json).
        #[arg(long, env = "NEXUS_CA_CERT", required_unless_present_any = ["trusted", "discover"])]
        ca_cert: Option<String>,

        /// Use a previously paired host's certificate from trusted-certs.json
        /// instead of providing --token and --ca-cert.
        #[arg(long)]
        trusted: bool,

        /// Discover paired hosts on the LAN via mDNS instead of specifying --remote.
        #[arg(long, conflicts_with = "remote")]
        discover: bool,

        /// Device ID of a specific paired host (for --discover with multiple hosts).
        #[arg(long)]
        host_id: Option<String>,

        /// mDNS scan timeout in seconds (default 5).
        #[arg(long, default_value_t = 5)]
        discover_timeout: u64,
    },

    /// Pair with a remote host using a 6-digit code (ADR 0013)
    Pair {
        /// Address of the host to pair with (IP, hostname, or full URL; port defaults to 50052).
        #[arg(long)]
        host: String,

        /// 6-digit pairing code displayed by the host. Not used with --approval.
        #[arg(long, default_value = "", required_unless_present = "approval")]
        code: String,

        /// Ask the person at the host to approve this device (Android hosts), instead of
        /// typing a code. The host's certificate is fetched first and a 4-digit code
        /// derived from it is printed; it must match the code on the host's prompt.
        /// Talks to the approval listener, port 50053 unless the host includes one.
        #[arg(long)]
        approval: bool,

        /// Human-readable display name for this device (shown on the host).
        #[arg(long, default_value = "")]
        display_name: String,

        /// Path to this device's identity certificate. Defaults to cert.pem
        /// in the NEXUS_CONFIG_DIR.
        #[arg(long)]
        cert_path: Option<String>,

        /// Path to the host's TLS cert (CA cert) for the pairing connection.
        /// Defaults to NEXUS_CA_CERT env var.  Use this when the host uses a
        /// self-signed cert (which is the default for nexus-agent).
        #[arg(long, env = "NEXUS_CA_CERT")]
        ca_cert: Option<String>,
    },
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() -> Result<()> {
    anyhow::bail!(
        "nexus-mount only supports Linux and macOS. \
         Windows support requires a WinFsp-based implementation \
         (not yet written — see docs/adr for status)."
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::main]
async fn main() -> Result<()> {
    // Ensure rustls has an installed CryptoProvider before any TLS code runs.
    let _ = rustls::crypto::ring::default_provider().install_default();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "nexus_fs=info".into()),
        )
        .init();

    let args = Args::parse();

    match args.command {
        Command::Mount {
            remote,
            mountpoint,
            token,
            ca_cert,
            trusted,
            discover,
            host_id,
            discover_timeout,
        } => {
            let (remote_addr, token_val, ca_pem, maybe_client_identity, effective_device_id) =
                if discover {
                    resolve_via_mdns(host_id.as_deref(), discover_timeout).await?
                } else if trusted {
                    let store = pairing::TrustedCertsStore::open()?;
                    let host_id_val = std::env::var("NEXUS_TRUSTED_HOST_ID")
                        .context("NEXUS_TRUSTED_HOST_ID must be set when using --trusted")?;
                    let host_id_parsed: uuid::Uuid = host_id_val
                        .parse()
                        .context("NEXUS_TRUSTED_HOST_ID is not a valid UUID")?;
                    let entry = store
                        .get(&nexus_common::DeviceId(host_id_parsed))
                        .context("host not found in trusted-certs.json; pair with it first using `nexus-mount pair`")?;

                    let cfg_dir = config::config_dir()?;
                    let cert_pem =
                        std::fs::read_to_string(cfg_dir.join("cert.pem")).with_context(|| {
                            format!(
                                "reading client cert from {}",
                                cfg_dir.join("cert.pem").display()
                            )
                        })?;
                    let key_pem =
                        std::fs::read_to_string(cfg_dir.join("key.pem")).with_context(|| {
                            format!(
                                "reading client key from {}",
                                cfg_dir.join("key.pem").display()
                            )
                        })?;

                    let cert_device_id = pairing::extract_device_id_from_cert_pem(&cert_pem)
                        .context("extracting device ID from client cert")?;

                    (
                        remote.clone().unwrap(),
                        String::new(),
                        entry.cert_pem,
                        Some((cert_pem, key_pem, entry.auth_token)),
                        cert_device_id,
                    )
                } else {
                    let remote_addr = remote.clone().unwrap();
                    let token_val = token
                        .context("--token is required (or use --trusted for a paired device)")?;
                    let ca_path = ca_cert
                        .context("--ca-cert is required (or use --trusted for a paired device)")?;
                    let ca_pem = std::fs::read_to_string(&ca_path)
                        .with_context(|| format!("reading agent TLS cert at {ca_path}"))?;
                    let cfg = config::ClientConfig::load_or_create()?;
                    (remote_addr, token_val, ca_pem, None, cfg.device_id)
                };

            let clocks = nexus_common::ClockStore::open(config::clock_store_path()?)
                .context("opening client clock store")?;
            tracing::info!(device_id = %effective_device_id, "client identity loaded");

            let client = match maybe_client_identity {
                Some((cert_pem, key_pem, auth_token)) => {
                    grpc_client::RemoteFs::connect_trusted(
                        remote_addr,
                        ca_pem,
                        cert_pem,
                        key_pem,
                        auth_token,
                    )
                    .await?
                }
                None => grpc_client::RemoteFs::connect(remote_addr, ca_pem, token_val).await?,
            };
            let fs = filesystem::NexusFuse::new(client, effective_device_id.to_string(), clocks);

            let mountpoint_clone = mountpoint.clone();
            tokio::task::spawn_blocking(move || {
                let mut config = fuser::Config::default();
                config.mount_options = vec![fuser::MountOption::FSName("nexus".into())];
                fuser::mount2(fs, &mountpoint_clone, &config)
            })
            .await??;

            Ok(())
        }

        Command::Pair {
            host,
            code,
            approval,
            display_name,
            cert_path,
            ca_cert,
        } => {
            // Determine the client's identity cert.
            let cert_pem = if let Some(ref path) = cert_path {
                std::fs::read_to_string(path)
                    .with_context(|| format!("reading cert from {path}"))?
            } else {
                let default_path = config::config_dir()?.join("cert.pem");
                if default_path.exists() {
                    std::fs::read_to_string(&default_path)
                        .with_context(|| format!("reading cert from {}", default_path.display()))?
                } else {
                    anyhow::bail!(
                        "no cert.pem found at {}; run `nexus-agent serve` once to generate one, \
                         or provide --cert-path",
                        default_path.display()
                    );
                }
            };

            let ca_cert_pem = match &ca_cert {
                Some(path) => {
                    let pem = std::fs::read_to_string(path)
                        .with_context(|| format!("reading host CA cert at {path}"))?;
                    Some(pem)
                }
                None => None,
            };

            // Use the device_id embedded in the cert's DNS SAN, not the
            // ClientConfig's device_id (they may differ — the cert was
            // generated by a separate agent serve invocation).
            let cert_device_id = pairing::extract_device_id_from_cert_pem(&cert_pem).context(
                "extracting device ID from client cert; is this a valid nexus-agent cert.pem?",
            )?;

            // Approval pairing: look at the host's certificate once, show the short code
            // derived from it, then pair against exactly that certificate. The person
            // compares the code with the one on the host's prompt before tapping Pair.
            let (ca_cert_pem, port) = if approval {
                let (pem, fingerprint) = match ca_cert_pem {
                    Some(pem) => {
                        let fp = {
                            let mut r = std::io::BufReader::new(pem.as_bytes());
                            let der = rustls_pemfile::certs(&mut r)
                                .next()
                                .context("no certificate in --ca-cert")??;
                            nexus_common::der_fingerprint(der.as_ref())
                        };
                        (pem, fp)
                    }
                    None => pairing::fetch_host_cert(&host, 50053).await?,
                };
                let sas =
                    nexus_common::short_auth_string(&cert_device_id.to_string(), &fingerprint);
                println!("Pairing code: {sas}");
                println!("Check that the host shows the same code, then tap Pair on it (60 s).");
                (Some(pem), 50053)
            } else {
                (ca_cert_pem, 50052)
            };

            let (host_id, host_cert_pem, host_token) = pairing::pair_with_host(
                &host,
                port,
                &code,
                &pairing::Initiator {
                    cert_pem: &cert_pem,
                    device_id: &cert_device_id,
                    display_name: &display_name,
                },
                ca_cert_pem.as_deref(),
                approval,
            )
            .await?;

            // Store the host's cert in trusted-certs.json.
            let store = pairing::TrustedCertsStore::open()?;
            let host_device_id: uuid::Uuid = host_id.parse()?;
            store.add(
                &nexus_common::DeviceId(host_device_id),
                host_cert_pem,
                host_device_id.to_string(),
                host_token,
            )?;

            // Strip any existing port from `host` so the hint URL does not end
            // up with a duplicate port (e.g. "https://127.0.0.1:50052:50051").
            let host_part = host
                .trim_start_matches("http://")
                .trim_start_matches("https://")
                .rsplit_once(':')
                .map(|(h, _)| h)
                .unwrap_or(
                    host.trim_start_matches("http://")
                        .trim_start_matches("https://"),
                );
            println!("To mount, run: NEXUS_TRUSTED_HOST_ID={host_id} nexus-mount mount --remote https://{host_part}:50051 --mountpoint <dir> --trusted");

            Ok(())
        }
    }
}

/// UDP port hosts announce on (`nexus-agent`'s beacon).
const BEACON_PORT: u16 = 50054;

/// Parses a host beacon: `NEXUS1 \t device id \t name \t data port \t approval port`.
/// Returns the device id and the data port.
fn parse_beacon(payload: &[u8]) -> Option<(String, u16)> {
    let text = std::str::from_utf8(payload).ok()?;
    let mut parts = text.split('\t');
    if parts.next()? != "NEXUS1" {
        return None;
    }
    let device_id = parts.next()?.to_string();
    let _name = parts.next()?;
    let data_port: u16 = parts.next()?.parse().ok()?;
    let _approve: u16 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || uuid::Uuid::parse_str(&device_id).is_err() {
        return None;
    }
    Some((device_id, data_port))
}

/// Listens for host beacons for `window`, in the background. Unlike mDNS this works on
/// networks that drop multicast, and the address is where the beacon came from, so it
/// is always one that can be dialled. Returns (device id, address, data port) per host.
/// If the port is taken (an agent runs on this machine) nothing is heard, which is fine.
fn listen_for_beacons(
    window: std::time::Duration,
) -> std::thread::JoinHandle<Vec<(String, std::net::IpAddr, u16)>> {
    std::thread::spawn(move || {
        let Ok(socket) = std::net::UdpSocket::bind(("0.0.0.0", BEACON_PORT)) else {
            return Vec::new();
        };
        let _ = socket.set_read_timeout(Some(std::time::Duration::from_millis(500)));
        let mut buf = [0u8; 512];
        let end = std::time::Instant::now() + window;
        let mut found: Vec<(String, std::net::IpAddr, u16)> = Vec::new();
        while std::time::Instant::now() < end {
            if let Ok((n, from)) = socket.recv_from(&mut buf) {
                if let Some((id, port)) = parse_beacon(&buf[..n]) {
                    if !found.iter().any(|(i, _, _)| *i == id) {
                        found.push((id, from.ip(), port));
                    }
                }
            }
        }
        found
    })
}

/// Picks the address to dial from what a host announced: a normal IPv4 address first,
/// then a global IPv6 one. Loopback, link-local (IPv6 needs a scope id to dial, which
/// mDNS does not carry, so it fails with EINVAL) and unspecified addresses are skipped.
fn pick_address(addrs: impl IntoIterator<Item = std::net::IpAddr>) -> Option<std::net::IpAddr> {
    use std::net::IpAddr;
    let usable: Vec<IpAddr> = addrs
        .into_iter()
        .filter(|a| match a {
            IpAddr::V4(v4) => !v4.is_unspecified() && !v4.is_loopback() && !v4.is_link_local(),
            IpAddr::V6(v6) => {
                !v6.is_unspecified() && !v6.is_loopback() && (v6.segments()[0] & 0xffc0) != 0xfe80
            }
        })
        .collect();
    usable
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| usable.first())
        .copied()
}

/// Resolve a host address via mDNS discovery, filtering to paired hosts.
async fn resolve_via_mdns(
    host_id: Option<&str>,
    timeout_secs: u64,
) -> Result<(
    String,
    String,
    String,
    Option<(String, String, String)>,
    nexus_common::DeviceId,
)> {
    let daemon = mdns_sd::ServiceDaemon::new()?;
    let receiver = daemon
        .browse("_nexus._tcp.local.")
        .context("starting mDNS browse")?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let mut discovered = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let beacons = listen_for_beacons(std::time::Duration::from_secs(timeout_secs));

    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match receiver.recv_timeout(std::cmp::min(remaining, std::time::Duration::from_secs(1))) {
            Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                let device_id = info
                    .get_property_val_str("device_id")
                    .unwrap_or_default()
                    .to_string();
                if device_id.is_empty() || !seen.insert(device_id.clone()) {
                    continue;
                }
                // A host that announced no address we can dial (some Android builds only
                // announce IPv6 link-local) may still be heard on the UDP beacon below.
                match pick_address(info.get_addresses().iter().copied()) {
                    Some(addr) => discovered.push((device_id, addr, info.get_port())),
                    None => {
                        seen.remove(&device_id);
                        tracing::debug!(%device_id, "mDNS announced no dialable address");
                    }
                }
            }
            Ok(_) => {}
            Err(_) if std::time::Instant::now() < deadline => {}
            Err(e) => {
                tracing::warn!(error = %e, "mDNS recv error");
                break;
            }
        }
    }

    for (device_id, addr, port) in beacons.join().unwrap_or_default() {
        if seen.insert(device_id.clone()) {
            discovered.push((device_id, addr, port));
        }
    }

    let store = pairing::TrustedCertsStore::open()?;
    let paired: Vec<_> = discovered
        .into_iter()
        .filter(|(id, _, _)| {
            let parsed = uuid::Uuid::parse_str(id).ok().map(nexus_common::DeviceId);
            parsed.is_some_and(|did| store.get(&did).is_some())
        })
        .collect();

    if paired.is_empty() {
        anyhow::bail!(
            "No paired nexus devices found on the LAN. Pair first with `nexus-mount pair`."
        );
    }

    let (chosen_id, addr, port) = match host_id {
        Some(hid) => paired
            .into_iter()
            .find(|(id, _, _)| id == hid)
            .ok_or_else(|| {
                anyhow::anyhow!("Host ID {hid} not found among discovered paired devices")
            })?,
        None if paired.len() == 1 => paired.into_iter().next().unwrap(),
        _ => {
            let list: String = paired
                .iter()
                .map(|(id, addr, port)| {
                    let sa = SocketAddr::new(*addr, *port);
                    format!("  {id}  https://{sa}")
                })
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::bail!("Multiple paired hosts discovered. Use --host-id to select one:\n{list}");
        }
    };

    let entry = store
        .get(&nexus_common::DeviceId(
            uuid::Uuid::parse_str(&chosen_id).unwrap(),
        ))
        .context("paired host entry not found")?;

    let cfg_dir = config::config_dir()?;
    let cert_pem = std::fs::read_to_string(cfg_dir.join("cert.pem")).with_context(|| {
        format!(
            "reading client cert from {}",
            cfg_dir.join("cert.pem").display()
        )
    })?;
    let key_pem = std::fs::read_to_string(cfg_dir.join("key.pem")).with_context(|| {
        format!(
            "reading client key from {}",
            cfg_dir.join("key.pem").display()
        )
    })?;
    let cert_device_id = pairing::extract_device_id_from_cert_pem(&cert_pem)
        .context("extracting device ID from client cert")?;

    let sa = SocketAddr::new(addr, port);
    let remote = format!("https://{sa}");
    tracing::info!(%remote, chosen_id = %chosen_id, "resolved host via mDNS");

    Ok((
        remote,
        String::new(),
        entry.cert_pem,
        Some((cert_pem, key_pem, entry.auth_token)),
        cert_device_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::{parse_beacon, pick_address};
    use std::net::IpAddr;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn prefers_a_normal_ipv4_address() {
        let got = pick_address([ip("fe80::1"), ip("2001:db8::7"), ip("192.168.89.25")]);
        assert_eq!(got, Some(ip("192.168.89.25")));
    }

    #[test]
    fn never_picks_a_link_local_ipv6_address() {
        assert_eq!(pick_address([ip("fe80::dead:beef")]), None);
        let got = pick_address([ip("fe80::1"), ip("2001:db8::7")]);
        assert_eq!(got, Some(ip("2001:db8::7")));
    }

    #[test]
    fn skips_loopback_and_unspecified() {
        assert_eq!(
            pick_address([ip("127.0.0.1"), ip("0.0.0.0"), ip("::1")]),
            None
        );
        assert_eq!(
            pick_address([ip("169.254.1.2"), ip("10.0.0.4")]),
            Some(ip("10.0.0.4"))
        );
    }

    #[test]
    fn parses_a_beacon_like_the_host_sends_it() {
        let b = b"NEXUS1\t5aead7d6-abce-49e3-8994-0376f90da523\tIN-101\t50051\t50053";
        assert_eq!(
            parse_beacon(b),
            Some(("5aead7d6-abce-49e3-8994-0376f90da523".to_string(), 50051))
        );
    }

    #[test]
    fn rejects_malformed_beacons() {
        assert_eq!(parse_beacon(b"NEXUS2\tx\ty\t1\t2"), None);
        assert_eq!(parse_beacon(b"NEXUS1\tnot-a-uuid\tn\t1\t2"), None);
        assert_eq!(
            parse_beacon(b"NEXUS1\t5aead7d6-abce-49e3-8994-0376f90da523\tn\t1\t2\textra"),
            None
        );
        assert_eq!(parse_beacon(&[0xff, 0xfe]), None);
    }
}
