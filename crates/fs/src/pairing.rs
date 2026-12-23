use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use tonic::transport::Channel;
use tonic::Request;

use nexus_common::DeviceId;

/// Extract a DeviceId from a PEM-encoded X.509 certificate's DNS SAN.
/// Returns `None` if the cert has no DNS SAN that looks like a UUID.
pub fn extract_device_id_from_cert_pem(cert_pem: &str) -> Result<DeviceId> {
    let params =
        rcgen::CertificateParams::from_ca_cert_pem(cert_pem).context("parsing certificate PEM")?;
    for san in &params.subject_alt_names {
        if let rcgen::SanType::DnsName(name) = san {
            if let Ok(u) = uuid::Uuid::try_parse(name.as_str()) {
                return Ok(DeviceId(u));
            }
        }
    }
    anyhow::bail!("no DeviceId (UUID) found in certificate's DNS SANs");
}

// ---------------------------------------------------------------------------
// TrustedCertsStore — initiator-side (trusted-certs.json)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TrustedHostEntry {
    pub cert_pem: String,
    pub host_display_name: String,
    /// The host's shared token, returned when pairing. Sent along with the certificate:
    /// a host only trusts a new certificate after it restarts, so until then the token
    /// is what gets this device in.
    #[serde(default)]
    pub auth_token: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct TrustedCertsFile {
    hosts: HashMap<String, TrustedHostEntry>,
}

pub struct TrustedCertsStore {
    path: PathBuf,
    inner: Mutex<TrustedCertsFile>,
}

impl TrustedCertsStore {
    pub fn open() -> Result<Self> {
        let path = crate::config::config_dir()?.join("trusted-certs.json");
        let inner = if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("reading trusted-certs.json at {path:?}"))?;
            serde_json::from_str(&raw)
                .with_context(|| format!("parsing trusted-certs.json at {path:?}"))?
        } else {
            TrustedCertsFile {
                hosts: HashMap::new(),
            }
        };
        Ok(Self {
            path,
            inner: Mutex::new(inner),
        })
    }

    pub fn get(&self, device_id: &DeviceId) -> Option<TrustedHostEntry> {
        let map = self.inner.lock().unwrap();
        map.hosts.get(&device_id.to_string()).cloned()
    }

    pub fn add(
        &self,
        device_id: &DeviceId,
        cert_pem: String,
        host_display_name: String,
        auth_token: String,
    ) -> Result<()> {
        let mut map = self.inner.lock().unwrap();
        map.hosts.insert(
            device_id.to_string(),
            TrustedHostEntry {
                cert_pem,
                host_display_name,
                auth_token,
            },
        );
        persist_json(&self.path, &*map)
    }
}

fn persist_json<T: serde::Serialize>(path: &std::path::Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| anyhow::anyhow!("serialization error: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json).with_context(|| format!("writing {tmp:?}"))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming {tmp:?} -> {path:?}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Pairing client
// ---------------------------------------------------------------------------

/// Who is asking to pair: this device's identity certificate, id and display name.
pub struct Initiator<'a> {
    pub cert_pem: &'a str,
    pub device_id: &'a DeviceId,
    pub display_name: &'a str,
}

/// Splits "host", "host:port" or a URL into host and port.
fn split_host_port(host: &str, default_port: u16) -> Result<(String, u16)> {
    let input = host
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    Ok(match input.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (h.to_string(), p.parse()?),
        _ => (input.to_string(), default_port),
    })
}

/// Accepts any certificate and remembers it. Only used to *look at* the host's
/// certificate once; the pairing connection that follows pins exactly that certificate.
#[derive(Debug)]
struct CaptureVerifier {
    seen: Arc<Mutex<Option<Vec<u8>>>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for CaptureVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        *self.seen.lock().unwrap() = Some(end_entity.as_ref().to_vec());
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Connects once to `host` and returns the certificate it presents, as PEM plus its
/// SHA-256 fingerprint
/// (trust on first use, the same way the Android app does it). The caller shows
/// the person a short code derived from it and then pairs against exactly this
/// certificate, so a different certificate on the pairing connection fails.
pub async fn fetch_host_cert(host: &str, default_port: u16) -> Result<(String, String)> {
    use base64::Engine;
    let (host_part, port) = split_host_port(host, default_port)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let seen = Arc::new(Mutex::new(None));
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(CaptureVerifier {
            seen: seen.clone(),
            provider,
        }))
        .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect((host_part.as_str(), port))
        .await
        .with_context(|| format!("connecting to {host_part}:{port}"))?;
    let name = rustls::pki_types::ServerName::try_from("localhost")?;
    let _tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .context("TLS handshake with the host")?;
    let der = seen
        .lock()
        .unwrap()
        .take()
        .context("the host presented no certificate")?;
    let body = base64::engine::general_purpose::STANDARD.encode(&der);
    let wrapped: Vec<String> = body
        .as_bytes()
        .chunks(64)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect();
    let pem = format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        wrapped.join("\n")
    );
    Ok((pem, nexus_common::der_fingerprint(&der)))
}

/// Pair with a remote host using ADR 0013's 6-digit code exchange, or, with
/// `request_approval`, by asking the person at the host to approve this device.
///
/// Connects to the host's pairing listener (port 50052), presents the
/// 6-digit code and this device's identity cert, and receives the host's
/// cert in return so future mounts can use mTLS via `--trusted`.
///
/// `ca_cert_pem` is optional: when provided it is used as the trusted CA
/// for the TLS connection to the host.  When `None` the host's self-signed
/// cert must be trusted by the system root store (unlikely for LAN use —
/// pass `--ca-cert` pointing at the host's `cert.pem`).
pub async fn pair_with_host(
    host: &str,
    port: u16,
    code: &str,
    me: &Initiator<'_>,
    ca_cert_pem: Option<&str>,
    request_approval: bool,
) -> Result<(String, String, String)> {
    let Initiator {
        cert_pem,
        device_id: initiator_device_id,
        display_name,
    } = me;
    // Normalize input to https://host:port.  Handles all three input forms:
    //   "127.0.0.1:50052", "http://127.0.0.1:50052", "https://..."
    let input = host
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let (host_part, port_part) = match input.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (h, p.parse::<u16>()?),
        _ => (input, port),
    };
    let addr = format!("https://{host_part}:{port_part}");
    let uri: tonic::transport::Uri = addr.parse()?;

    let tls = match ca_cert_pem {
        Some(pem) => tonic::transport::ClientTlsConfig::new()
            .ca_certificate(tonic::transport::Certificate::from_pem(pem))
            .domain_name("localhost"),
        None => tonic::transport::ClientTlsConfig::new()
            .with_enabled_roots()
            .domain_name("localhost"),
    };

    let channel = Channel::builder(uri)
        .tls_config(tls)
        .map_err(|e| anyhow::anyhow!("TLS config error: {e}"))?
        .connect()
        .await?;

    let mut client = nexus_proto::pair::v1::pair_service_client::PairServiceClient::new(channel);

    let req = nexus_proto::pair::v1::PairRequest {
        code: code.to_string(),
        initiator_device_id: initiator_device_id.to_string(),
        initiator_cert_pem: cert_pem.to_string(),
        initiator_display_name: display_name.to_string(),
        request_approval,
    };

    let resp = client.request_pair(Request::new(req)).await?.into_inner();

    if !resp.accepted {
        anyhow::bail!(
            "pairing rejected: {}",
            if resp.error_message.is_empty() {
                "unknown error"
            } else {
                &resp.error_message
            }
        );
    }

    tracing::info!(
        host_device_id = %resp.host_device_id,
        "paired successfully with host"
    );
    println!("Paired successfully with {}", resp.host_device_id);

    Ok((resp.host_device_id, resp.host_cert_pem, resp.auth_token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_port_are_split_from_every_input_form() {
        assert_eq!(
            split_host_port("10.0.0.5", 50053).unwrap(),
            ("10.0.0.5".into(), 50053)
        );
        assert_eq!(
            split_host_port("10.0.0.5:6000", 50053).unwrap(),
            ("10.0.0.5".into(), 6000)
        );
        assert_eq!(
            split_host_port("https://laptop.local:7", 50053).unwrap(),
            ("laptop.local".into(), 7)
        );
        assert_eq!(
            split_host_port("http://laptop.local", 50053).unwrap(),
            ("laptop.local".into(), 50053)
        );
    }

    /// The certificate fetched for the pairing code is the one the server really presents,
    /// so the code the person compares is derived from the right certificate.
    #[tokio::test]
    async fn the_fetched_certificate_is_the_one_the_server_presents() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = acceptor.accept(tcp).await;
        });

        let (pem, fingerprint) = fetch_host_cert(&format!("127.0.0.1:{port}"), 1)
            .await
            .unwrap();

        assert_eq!(fingerprint, nexus_common::der_fingerprint(cert.der()));
        assert_eq!(pem.trim(), cert.pem().trim());
    }
}
