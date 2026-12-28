//! Automatic local-CA HTTPS, custom TLS loading, and same-port HTTP→HTTPS redirect.
//!
//! When XpressClaw's public listener runs with TLS enabled (by default whenever
//! bound to a non-loopback address, or when explicitly forced via `tls: enabled`
//! / `--tls`), this module manages either:
//! - a persistent per-instance Local Root CA (`<data_dir>/tls/ca.crt` + `ca.key`)
//!   that signs a short-lived (365-day, ≤397-day Apple/Chrome-compliant) SAN leaf
//!   certificate (`server.crt` + `server.key`) covering `localhost`, loopback IPs,
//!   the machine hostname, and all active local/LAN/Tailscale interface IPs; or
//! - an operator-supplied PEM certificate chain and private key.
//!
//! On the public listener port, incoming TCP connections are peeked for the TLS
//! ClientHello record byte (`0x16`): TLS connections proceed through `rustls`
//! (supporting HTTP/2, HTTP/1.1, SSE, and WebSocket upgrades), while plain HTTP
//! requests receive a `307 Temporary Redirect` to `https://...` (except
//! `GET/HEAD /api/tls/ca.crt`, which serves the public CA certificate directly
//! so devices can install trust without bypassing a browser warning first).

use std::collections::BTreeSet;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_DISPOSITION, CONTENT_TYPE, HOST, LOCATION,
};
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use axum::Router;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoBuilder;
use hyper_util::server::graceful::GracefulShutdown;
use rcgen::string::Ia5String;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType, PKCS_ECDSA_P256_SHA256,
};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use time::OffsetDateTime;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;
use tracing::{debug, info, warn};
use xpressclaw_core::config::InstanceConfig;

use crate::auth::set_restricted_permissions;

const TLS_DIR_NAME: &str = "tls";
const CA_CERT_FILE: &str = "ca.crt";
const CA_KEY_FILE: &str = "ca.key";
const SERVER_CERT_FILE: &str = "server.crt";
const SERVER_KEY_FILE: &str = "server.key";
const SERVER_META_FILE: &str = "server.meta.json";

const CA_VALIDITY_DAYS: i64 = 3650;
/// Apple (macOS/iOS) and Chrome reject leaf certificates valid for >398 days.
const LEAF_VALIDITY_DAYS: i64 = 365;
const LEAF_RENEW_THRESHOLD_SECS: i64 = 30 * 24 * 60 * 60;

const FIRST_BYTE_PEEK_TIMEOUT: Duration = Duration::from_secs(5);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const PLAIN_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const GRACEFUL_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const TLS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

fn display_path(path: &Path) -> String {
    xpressclaw_core::external_tools::path_for_external_tool(path)
        .display()
        .to_string()
}

/// Request extension inserted on every request accepted over XpressClaw's
/// native TLS listener so handlers (such as session cookie issuance) know the
/// transport is natively encrypted.
#[derive(Debug, Clone, Copy)]
pub struct TlsConnectionInfo;

/// Origin of the active TLS certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsSource {
    LocalCa,
    Custom,
}

impl TlsSource {
    pub fn transport_encryption_label(self) -> &'static str {
        match self {
            Self::LocalCa => "self_signed_local_ca",
            Self::Custom => "custom_tls",
        }
    }
}

/// Public, non-secret metadata describing the active TLS runtime state.
#[derive(Debug, Clone)]
pub struct TlsRuntimeInfo {
    pub source: TlsSource,
    pub ca_cert_path: Option<PathBuf>,
    pub ca_cert_pem: Option<String>,
    pub ca_fingerprint: Option<String>,
    pub sans: Vec<String>,
}

/// Fully initialized TLS acceptor and public runtime metadata.
pub struct LoadedTls {
    pub acceptor: TlsAcceptor,
    pub info: TlsRuntimeInfo,
    pub leaf_not_after_unix: Option<i64>,
}

/// Shareable handle to the active TLS acceptor so a background refresh loop can
/// hot-swap renewed or updated-SAN leaf certificates without restarting the
/// listener or dropping active connections.
#[derive(Clone)]
pub struct SharedTls {
    acceptor: Arc<RwLock<TlsAcceptor>>,
    ca_cert_pem: Option<Arc<String>>,
}

impl SharedTls {
    pub fn from_loaded(loaded: &LoadedTls) -> Self {
        Self {
            acceptor: Arc::new(RwLock::new(loaded.acceptor.clone())),
            ca_cert_pem: loaded.info.ca_cert_pem.clone().map(Arc::new),
        }
    }

    pub fn current_acceptor(&self) -> TlsAcceptor {
        self.acceptor.read().unwrap().clone()
    }

    pub fn replace_acceptor(&self, next: TlsAcceptor) {
        *self.acceptor.write().unwrap() = next;
    }

    pub fn ca_cert_pem(&self) -> Option<Arc<String>> {
        self.ca_cert_pem.clone()
    }
}

/// Periodically checks whether the host's network interfaces changed or the
/// local-CA leaf certificate is within its renewal window, re-issuing the leaf
/// certificate and hot-swapping the active `TlsAcceptor` when needed.
pub async fn run_local_ca_refresh_loop(
    data_dir: PathBuf,
    bind: IpAddr,
    shared: SharedTls,
    mut current_sans: Vec<String>,
    mut current_not_after_unix: i64,
    on_refresh: impl Fn(TlsRuntimeInfo) + Send + Sync + 'static,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let mut interval = tokio::time::interval(TLS_REFRESH_INTERVAL);
    // First tick fires immediately; skip it because startup just loaded TLS.
    interval.tick().await;

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = interval.tick() => {}
        }

        let dir = data_dir.clone();
        let prev_sans = current_sans.clone();
        let prev_expiry = current_not_after_unix;
        let check = tokio::task::spawn_blocking(move || {
            refresh_local_ca_if_needed(&dir, bind, &prev_sans, prev_expiry)
        })
        .await;

        match check {
            Ok(Ok(Some(refreshed))) => {
                shared.replace_acceptor(refreshed.acceptor);
                current_sans = refreshed.info.sans.clone();
                if let Some(not_after) = refreshed.leaf_not_after_unix {
                    current_not_after_unix = not_after;
                }
                info!(sans = ?current_sans, "hot-reloaded local-CA TLS leaf certificate");
                on_refresh(refreshed.info);
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                warn!(%error, "failed to refresh local-CA TLS certificate; keeping active certificate");
            }
            Err(error) => {
                warn!(%error, "TLS refresh task failed");
            }
        }
    }
}

fn refresh_local_ca_if_needed(
    data_dir: &Path,
    bind: IpAddr,
    current_sans: &[String],
    current_not_after_unix: i64,
) -> Result<Option<LoadedTls>> {
    let now_unix = OffsetDateTime::now_utc().unix_timestamp();
    let desired_sans = discover_sans(bind);
    let expiring = current_not_after_unix <= now_unix + LEAF_RENEW_THRESHOLD_SECS;
    if desired_sans == current_sans && !expiring {
        return Ok(None);
    }
    load_or_create_local_ca_tls(data_dir, bind).map(Some)
}

/// Summary of the local CA on disk (used by CLI `xpressclaw tls ...` commands).
#[derive(Debug, Clone)]
pub struct LocalCaSummary {
    pub ca_cert_path: PathBuf,
    pub ca_cert_pem: String,
    pub ca_fingerprint: String,
    pub sans: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct LeafMetadata {
    ca_fingerprint: String,
    sans: Vec<String>,
    not_after_unix: i64,
}

/// Path to the persistent local CA certificate for an instance data directory.
pub fn ca_cert_path(data_dir: &Path) -> PathBuf {
    data_dir.join(TLS_DIR_NAME).join(CA_CERT_FILE)
}

/// Extract a certificate-valid DNS hostname from the leaf PEM certificate at
/// `cert_path`, if present. Prefers an exact DNS SAN over a wildcard SAN
/// (`*.example.com` is expanded to `xpressclaw.example.com`).
///
/// Used by local CLI lifecycle commands when talking to an instance configured
/// with a DNS-only custom certificate (such as Let's Encrypt or Tailscale) so
/// TLS hostname verification succeeds while still connecting locally.
pub fn certificate_dns_hostname(cert_path: &Path) -> Option<String> {
    let leaf = CertificateDer::pem_file_iter(cert_path)
        .ok()?
        .next()?
        .ok()?;
    certificate_dns_hostname_from_der(leaf.as_ref())
}

fn certificate_dns_hostname_from_der(der: &[u8]) -> Option<String> {
    use x509_parser::extensions::GeneralName;
    use x509_parser::prelude::{FromDer, X509Certificate};

    let (_, cert) = X509Certificate::from_der(der).ok()?;
    let mut wildcard_candidate: Option<String> = None;

    if let Ok(Some(san_ext)) = cert.subject_alternative_name() {
        for name in &san_ext.value.general_names {
            if let GeneralName::DNSName(raw) = name {
                let dns = raw.trim().trim_end_matches('.').to_ascii_lowercase();
                if let Some(rest) = dns.strip_prefix("*.") {
                    if wildcard_candidate.is_none() && is_valid_dns_san(rest) {
                        wildcard_candidate = Some(format!("xpressclaw.{rest}"));
                    }
                } else if is_valid_dns_san(&dns) {
                    return Some(dns);
                }
            }
        }
    }

    wildcard_candidate
}

/// Initialize TLS for the running server according to `instance`.
///
/// If custom `tls_cert_path` and `tls_key_path` are configured, loads them.
/// Otherwise ensures a persistent local Root CA exists under `<data_dir>/tls/`
/// and issues (or reuses) a SAN leaf certificate signed by that CA.
pub fn load_or_create_tls(data_dir: &Path, instance: &InstanceConfig) -> Result<LoadedTls> {
    if let (Some(cert_path), Some(key_path)) = (&instance.tls_cert_path, &instance.tls_key_path) {
        return load_custom_tls(cert_path, key_path);
    }
    load_or_create_local_ca_tls(data_dir, instance.bind)
}

/// Ensure the local CA exists (without starting a server) and return its public summary.
pub fn ensure_local_ca_summary(data_dir: &Path, bind: IpAddr) -> Result<LocalCaSummary> {
    let loaded = load_or_create_local_ca_tls(data_dir, bind)?;
    Ok(LocalCaSummary {
        ca_cert_path: loaded.info.ca_cert_path.context("local CA path missing")?,
        ca_cert_pem: loaded.info.ca_cert_pem.context("local CA PEM missing")?,
        ca_fingerprint: loaded
            .info
            .ca_fingerprint
            .context("local CA fingerprint missing")?,
        sans: loaded.info.sans,
    })
}

/// Read an existing local CA summary if `<data_dir>/tls/ca.crt` already exists.
pub fn read_existing_local_ca_summary(data_dir: &Path) -> Result<Option<LocalCaSummary>> {
    let tls_dir = data_dir.join(TLS_DIR_NAME);
    let cert_path = tls_dir.join(CA_CERT_FILE);
    if !cert_path.exists() {
        return Ok(None);
    }
    let ca_cert_pem = std::fs::read_to_string(&cert_path)
        .with_context(|| format!("failed to read local CA at {}", display_path(&cert_path)))?;
    let ca_certs = parse_certs_from_pem(&ca_cert_pem)
        .with_context(|| format!("failed to parse local CA at {}", display_path(&cert_path)))?;
    let ca_der = ca_certs
        .first()
        .context("local CA certificate file contains no certificate")?;
    let ca_fingerprint = sha256_fingerprint(ca_der.as_ref());

    let meta_path = tls_dir.join(SERVER_META_FILE);
    let sans = std::fs::read_to_string(&meta_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<LeafMetadata>(&raw).ok())
        .map(|meta| meta.sans)
        .unwrap_or_default();

    Ok(Some(LocalCaSummary {
        ca_cert_path: cert_path,
        ca_cert_pem,
        ca_fingerprint,
        sans,
    }))
}

fn load_custom_tls(cert_path: &Path, key_path: &Path) -> Result<LoadedTls> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .with_context(|| {
            format!(
                "failed to open TLS certificate at {}",
                display_path(cert_path)
            )
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| {
            format!(
                "failed to parse TLS certificate at {}",
                display_path(cert_path)
            )
        })?;
    if certs.is_empty() {
        bail!(
            "TLS certificate file {} contains no PEM certificates",
            display_path(cert_path)
        );
    }
    let key = PrivateKeyDer::from_pem_file(key_path).with_context(|| {
        format!(
            "failed to load TLS private key at {}",
            display_path(key_path)
        )
    })?;

    let server_config = build_rustls_server_config(certs, key)?;
    Ok(LoadedTls {
        acceptor: TlsAcceptor::from(Arc::new(server_config)),
        info: TlsRuntimeInfo {
            source: TlsSource::Custom,
            ca_cert_path: None,
            ca_cert_pem: None,
            ca_fingerprint: None,
            sans: Vec::new(),
        },
        leaf_not_after_unix: None,
    })
}

fn load_or_create_local_ca_tls(data_dir: &Path, bind: IpAddr) -> Result<LoadedTls> {
    let tls_dir = data_dir.join(TLS_DIR_NAME);
    std::fs::create_dir_all(&tls_dir)
        .with_context(|| format!("failed to create TLS directory {}", display_path(&tls_dir)))?;

    let (ca_cert_pem, ca_der, ca_key_pem) = load_or_create_ca(&tls_dir)?;
    let ca_fingerprint = sha256_fingerprint(ca_der.as_ref());
    let desired_sans = discover_sans(bind);

    let server_cert_path = tls_dir.join(SERVER_CERT_FILE);
    let server_key_path = tls_dir.join(SERVER_KEY_FILE);
    let server_meta_path = tls_dir.join(SERVER_META_FILE);

    let now_unix = OffsetDateTime::now_utc().unix_timestamp();

    // Reuse existing leaf certificate if it belongs to this CA, covers the exact
    // same SAN set, and has more than 30 days before expiry.
    if server_cert_path.exists() && server_key_path.exists() && server_meta_path.exists() {
        if let Ok(meta_raw) = std::fs::read_to_string(&server_meta_path) {
            if let Ok(meta) = serde_json::from_str::<LeafMetadata>(&meta_raw) {
                let fresh = meta.ca_fingerprint == ca_fingerprint
                    && meta.sans == desired_sans
                    && meta.not_after_unix > now_unix + LEAF_RENEW_THRESHOLD_SECS;
                if fresh {
                    if let Ok(server_config) =
                        load_leaf_server_config(&server_cert_path, &server_key_path, &ca_der)
                    {
                        debug!(sans = ?desired_sans, "reusing cached local-CA TLS leaf certificate");
                        return Ok(LoadedTls {
                            acceptor: TlsAcceptor::from(Arc::new(server_config)),
                            info: TlsRuntimeInfo {
                                source: TlsSource::LocalCa,
                                ca_cert_path: Some(tls_dir.join(CA_CERT_FILE)),
                                ca_cert_pem: Some(ca_cert_pem),
                                ca_fingerprint: Some(ca_fingerprint),
                                sans: desired_sans,
                            },
                            leaf_not_after_unix: Some(meta.not_after_unix),
                        });
                    }
                }
            }
        }
    }

    // Issue a fresh leaf certificate signed by the persistent local CA.
    let ca_key = KeyPair::from_pem(&ca_key_pem).context("failed to parse local CA private key")?;
    let issuer = Issuer::from_ca_cert_pem(&ca_cert_pem, ca_key)
        .context("failed to initialize local CA issuer")?;

    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .context("failed to generate P-256 key for local TLS leaf certificate")?;
    let now = OffsetDateTime::now_utc();
    let not_before = now - time::Duration::minutes(5);
    let not_after = now + time::Duration::days(LEAF_VALIDITY_DAYS);

    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "XpressClaw Local Server");
    dn.push(DnType::OrganizationName, "XpressClaw");
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.not_before = not_before;
    params.not_after = not_after;
    params.subject_alt_names = desired_sans
        .iter()
        .filter_map(|san| san_to_rcgen(san))
        .collect();

    let leaf_cert = params
        .signed_by(&leaf_key, &issuer)
        .context("failed to sign local TLS leaf certificate")?;
    let leaf_cert_pem = leaf_cert.pem();
    let leaf_key_pem = leaf_key.serialize_pem();

    write_atomic_file(&tls_dir, &server_key_path, leaf_key_pem.as_bytes(), true)?;
    write_atomic_file(&tls_dir, &server_cert_path, leaf_cert_pem.as_bytes(), false)?;

    let meta = LeafMetadata {
        ca_fingerprint: ca_fingerprint.clone(),
        sans: desired_sans.clone(),
        not_after_unix: not_after.unix_timestamp(),
    };
    let meta_bytes = serde_json::to_vec_pretty(&meta)?;
    write_atomic_file(&tls_dir, &server_meta_path, &meta_bytes, false)?;

    let leaf_certs = parse_certs_from_pem(&leaf_cert_pem)?;
    let mut chain = leaf_certs;
    chain.push(ca_der);
    let key = PrivateKeyDer::from_pem_slice(leaf_key_pem.as_bytes())
        .context("failed to parse generated leaf private key")?;
    let server_config = build_rustls_server_config(chain, key)?;

    info!(
        ca = %display_path(&tls_dir.join(CA_CERT_FILE)),
        sans = ?desired_sans,
        "issued local-CA TLS leaf certificate"
    );

    Ok(LoadedTls {
        acceptor: TlsAcceptor::from(Arc::new(server_config)),
        info: TlsRuntimeInfo {
            source: TlsSource::LocalCa,
            ca_cert_path: Some(tls_dir.join(CA_CERT_FILE)),
            ca_cert_pem: Some(ca_cert_pem),
            ca_fingerprint: Some(ca_fingerprint),
            sans: desired_sans,
        },
        leaf_not_after_unix: Some(not_after.unix_timestamp()),
    })
}

fn load_or_create_ca(tls_dir: &Path) -> Result<(String, CertificateDer<'static>, String)> {
    let ca_cert_path = tls_dir.join(CA_CERT_FILE);
    let ca_key_path = tls_dir.join(CA_KEY_FILE);

    if ca_cert_path.exists() && ca_key_path.exists() {
        let ca_cert_pem = std::fs::read_to_string(&ca_cert_path)
            .with_context(|| format!("failed to read {}", display_path(&ca_cert_path)))?;
        let ca_key_pem = std::fs::read_to_string(&ca_key_path)
            .with_context(|| format!("failed to read {}", display_path(&ca_key_path)))?;
        let ca_certs = parse_certs_from_pem(&ca_cert_pem)
            .with_context(|| format!("failed to parse {}", display_path(&ca_cert_path)))?;
        let ca_der = ca_certs
            .into_iter()
            .next()
            .context("local CA certificate file is empty")?;
        // Verify key parses before returning.
        KeyPair::from_pem(&ca_key_pem)
            .with_context(|| format!("failed to parse {}", display_path(&ca_key_path)))?;
        return Ok((ca_cert_pem, ca_der, ca_key_pem));
    }

    let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .context("failed to generate P-256 key for local Root CA")?;
    let now = OffsetDateTime::now_utc();
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "XpressClaw Local CA");
    dn.push(DnType::OrganizationName, "XpressClaw");
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.not_before = now - time::Duration::minutes(5);
    params.not_after = now + time::Duration::days(CA_VALIDITY_DAYS);

    let ca_cert = params
        .self_signed(&ca_key)
        .context("failed to self-sign local Root CA")?;
    let ca_cert_pem = ca_cert.pem();
    let ca_key_pem = ca_key.serialize_pem();
    let ca_der = ca_cert.der().clone();

    write_atomic_file(tls_dir, &ca_key_path, ca_key_pem.as_bytes(), true)?;
    write_atomic_file(tls_dir, &ca_cert_path, ca_cert_pem.as_bytes(), false)?;

    info!(path = %display_path(&ca_cert_path), "generated persistent XpressClaw Local CA");
    Ok((ca_cert_pem, ca_der, ca_key_pem))
}

fn load_leaf_server_config(
    cert_path: &Path,
    key_path: &Path,
    ca_der: &CertificateDer<'static>,
) -> Result<ServerConfig> {
    let mut chain: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(cert_path)?.collect::<std::result::Result<Vec<_>, _>>()?;
    if chain.is_empty() {
        bail!("leaf certificate file is empty");
    }
    if chain.len() == 1 {
        chain.push(ca_der.clone());
    }
    let key = PrivateKeyDer::from_pem_file(key_path)?;
    build_rustls_server_config(chain, key)
}

fn build_rustls_server_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("failed to configure TLS certificate and private key")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

fn parse_certs_from_pem(pem: &str) -> Result<Vec<CertificateDer<'static>>> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to decode PEM certificates")?;
    Ok(certs)
}

fn write_atomic_file(dir: &Path, target: &Path, bytes: &[u8], restricted: bool) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(dir)
        .with_context(|| format!("failed to create temporary file in {}", display_path(dir)))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    if restricted {
        set_restricted_permissions(tmp.path())?;
    }
    tmp.persist(target).map_err(|error| {
        anyhow::anyhow!(
            "failed to persist {}: {}",
            display_path(target),
            error.error
        )
    })?;
    if restricted {
        set_restricted_permissions(target)?;
    }
    Ok(())
}

/// Format the SHA-256 fingerprint of a DER-encoded certificate as uppercase
/// colon-separated hex (`AA:BB:...`).
pub fn sha256_fingerprint(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    digest
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Discover the SANs that should be included in the local-CA leaf certificate.
pub fn discover_sans(bind: IpAddr) -> Vec<String> {
    let mut entries = BTreeSet::new();
    entries.insert("localhost".to_string());
    entries.insert(IpAddr::V4(Ipv4Addr::LOCALHOST).to_string());
    entries.insert(IpAddr::V6(Ipv6Addr::LOCALHOST).to_string());

    if !bind.is_unspecified() && !bind.is_multicast() {
        entries.insert(bind.to_string());
    }

    if let Ok(os_host) = hostname::get() {
        if let Some(host) = os_host.to_str() {
            let trimmed = host.trim().trim_end_matches('.').to_ascii_lowercase();
            if is_valid_dns_san(&trimmed) {
                entries.insert(trimmed.clone());
                if !trimmed.contains('.') {
                    let mdns = format!("{trimmed}.local");
                    if is_valid_dns_san(&mdns) {
                        entries.insert(mdns);
                    }
                }
            }
        }
    }

    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for iface in interfaces {
            let ip = iface.ip();
            if should_include_interface_ip(ip) {
                entries.insert(ip.to_string());
            }
        }
    }

    entries.into_iter().collect()
}

fn should_include_interface_ip(ip: IpAddr) -> bool {
    if ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => !v4.is_link_local() && !v4.is_broadcast(),
        IpAddr::V6(v6) => {
            // Exclude link-local fe80::/10 addresses which require zone IDs.
            (v6.segments()[0] & 0xffc0) != 0xfe80
        }
    }
}

fn is_valid_dns_san(name: &str) -> bool {
    if name.is_empty() || name.len() > 253 || name.parse::<IpAddr>().is_ok() {
        return false;
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn san_to_rcgen(san: &str) -> Option<SanType> {
    if let Ok(ip) = san.parse::<IpAddr>() {
        return Some(SanType::IpAddress(ip));
    }
    Ia5String::try_from(san.to_string())
        .ok()
        .map(SanType::DnsName)
}

/// Serve an Axum router over TLS on `listener`, while also handling plain HTTP
/// connections arriving on the same port:
/// - `GET` / `HEAD` `/api/tls/ca.crt` serves the public local CA certificate
///   when a local CA is active.
/// - All other plain HTTP requests receive a `307 Temporary Redirect` to
///   `https://<authority><path>`.
pub async fn serve_tls_with_http_redirect(
    listener: TcpListener,
    app: Router,
    loaded: LoadedTls,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let shared = SharedTls::from_loaded(&loaded);
    serve_shared_tls_with_http_redirect(listener, app, shared, shutdown).await
}

/// Same as [`serve_tls_with_http_redirect`], accepting a [`SharedTls`] handle
/// whose active `TlsAcceptor` can be hot-swapped while the server is running.
pub async fn serve_shared_tls_with_http_redirect(
    listener: TcpListener,
    app: Router,
    shared: SharedTls,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let ca_cert_pem = shared.ca_cert_pem();
    let local_addr = listener.local_addr()?;
    let graceful = GracefulShutdown::new();

    tokio::pin!(shutdown);

    loop {
        let (stream, peer_addr) = tokio::select! {
            _ = &mut shutdown => {
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok(conn) => conn,
                    Err(error) => {
                        warn!(%error, "TLS listener accept error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                }
            }
        };

        let _ = stream.set_nodelay(true);
        let acceptor = shared.current_acceptor();
        let app = app.clone();
        let ca_cert_pem = ca_cert_pem.clone();
        let watcher = graceful.watcher();

        tokio::spawn(async move {
            let mut first = [0u8; 1];
            let peeked = match tokio::time::timeout(
                FIRST_BYTE_PEEK_TIMEOUT,
                stream.peek(&mut first),
            )
            .await
            {
                Ok(Ok(n)) => n,
                Ok(Err(error)) => {
                    debug!(%peer_addr, %error, "failed peeking incoming connection");
                    return;
                }
                Err(_) => {
                    debug!(%peer_addr, "timed out waiting for initial connection bytes");
                    return;
                }
            };
            if peeked == 0 {
                return;
            }

            if first[0] == 0x16 {
                let tls_stream = match tokio::time::timeout(
                    TLS_HANDSHAKE_TIMEOUT,
                    acceptor.accept(stream),
                )
                .await
                {
                    Ok(Ok(tls_stream)) => tls_stream,
                    Ok(Err(error)) => {
                        debug!(%peer_addr, %error, "TLS handshake failed");
                        return;
                    }
                    Err(_) => {
                        debug!(%peer_addr, "TLS handshake timed out");
                        return;
                    }
                };

                let io = TokioIo::new(tls_stream);
                let service = service_fn(move |mut req: Request<Incoming>| {
                    let app = app.clone();
                    async move {
                        req.extensions_mut().insert(ConnectInfo(peer_addr));
                        req.extensions_mut().insert(TlsConnectionInfo);
                        let req = req.map(Body::new);
                        app.oneshot(req).await
                    }
                });

                let builder = AutoBuilder::new(TokioExecutor::new());
                let conn = builder.serve_connection_with_upgrades(io, service);
                if let Err(error) = watcher.watch(conn.into_owned()).await {
                    debug!(%peer_addr, %error, "HTTPS connection ended with error");
                }
            } else {
                let io = TokioIo::new(stream);
                let service = service_fn(move |req: Request<Incoming>| {
                    let ca_cert_pem = ca_cert_pem.clone();
                    async move {
                        Ok::<_, std::convert::Infallible>(handle_plain_http_on_tls_port(
                            req,
                            local_addr,
                            ca_cert_pem.as_deref(),
                        ))
                    }
                });
                let conn = http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(io, service);
                let _ = tokio::time::timeout(PLAIN_HTTP_TIMEOUT, conn).await;
            }
        });
    }

    let _ = tokio::time::timeout(GRACEFUL_DRAIN_TIMEOUT, graceful.shutdown()).await;
    Ok(())
}

fn handle_plain_http_on_tls_port(
    req: Request<Incoming>,
    local_addr: SocketAddr,
    ca_cert_pem: Option<&String>,
) -> Response<Body> {
    if matches!(*req.method(), Method::GET | Method::HEAD) && req.uri().path() == "/api/tls/ca.crt"
    {
        if let Some(pem) = ca_cert_pem {
            let body = if *req.method() == Method::HEAD {
                Body::empty()
            } else {
                Body::from(pem.clone())
            };
            return Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/x-x509-ca-cert")
                .header(
                    CONTENT_DISPOSITION,
                    "attachment; filename=\"xpressclaw-ca.crt\"",
                )
                .header(CACHE_CONTROL, "no-store")
                .header(CONNECTION, "close")
                .body(body)
                .unwrap();
        }
    }

    let authority = req
        .headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(sanitize_host_authority)
        .unwrap_or_else(|| format_socket_authority(local_addr));

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .filter(|pq| pq.starts_with('/'))
        .unwrap_or("/");

    let location = format!("https://{authority}{path_and_query}");
    let header_value = HeaderValue::from_str(&location)
        .unwrap_or_else(|_| HeaderValue::from_str(&format!("https://{authority}/")).unwrap());

    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(LOCATION, header_value)
        .header(CACHE_CONTROL, "no-store")
        .header(CONNECTION, "close")
        .body(Body::empty())
        .unwrap()
}

fn sanitize_host_authority(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 255
        || trimmed.contains(['@', '/', '\\', '?', '#'])
        || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ')
    {
        return None;
    }
    let authority: axum::http::uri::Authority = trimmed.parse().ok()?;
    if authority.as_str() != trimmed
        || authority.as_str().contains('@')
        || authority.host().is_empty()
    {
        return None;
    }
    Some(authority.as_str().to_string())
}

fn format_socket_authority(addr: SocketAddr) -> String {
    match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => format!("localhost:{}", addr.port()),
        IpAddr::V4(v4) => format!("{v4}:{}", addr.port()),
        IpAddr::V6(v6) if v6.is_unspecified() => format!("[::1]:{}", addr.port()),
        IpAddr::V6(v6) => format!("[{v6}]:{}", addr.port()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Extension;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use xpressclaw_core::config::TlsMode;

    #[test]
    fn local_ca_persists_across_reloads_and_reissues_leaf_when_sans_change() {
        let dir = tempfile::tempdir().unwrap();
        let instance = InstanceConfig {
            bind: "0.0.0.0".parse().unwrap(),
            tls: TlsMode::Enabled,
            ..InstanceConfig::default()
        };

        let first = load_or_create_tls(dir.path(), &instance).unwrap();
        assert_eq!(first.info.source, TlsSource::LocalCa);
        assert!(first.info.ca_cert_pem.is_some());
        assert!(first.info.ca_fingerprint.is_some());
        assert!(first.info.sans.contains(&"localhost".to_string()));
        assert!(first.info.sans.contains(&"127.0.0.1".to_string()));

        let first_leaf = std::fs::read_to_string(dir.path().join("tls/server.crt")).unwrap();
        let second = load_or_create_tls(dir.path(), &instance).unwrap();
        assert_eq!(first.info.ca_fingerprint, second.info.ca_fingerprint);
        assert_eq!(
            first_leaf,
            std::fs::read_to_string(dir.path().join("tls/server.crt")).unwrap(),
            "unchanged SANs should reuse cached leaf cert"
        );

        // Mutate stored SAN list to simulate a network IP change and confirm
        // the leaf is re-issued under the same persistent CA.
        let meta_path = dir.path().join("tls/server.meta.json");
        let mut meta: LeafMetadata =
            serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
        meta.sans.push("198.51.100.42".to_string());
        std::fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();

        let third = load_or_create_tls(dir.path(), &instance).unwrap();
        assert_eq!(first.info.ca_fingerprint, third.info.ca_fingerprint);
        assert_ne!(
            first_leaf,
            std::fs::read_to_string(dir.path().join("tls/server.crt")).unwrap(),
            "changed SANs should trigger leaf re-issuance"
        );
    }

    #[test]
    fn custom_tls_certificate_loads_without_exposing_local_ca() {
        let dir = tempfile::tempdir().unwrap();
        let ca_instance = InstanceConfig {
            tls: TlsMode::Enabled,
            ..InstanceConfig::default()
        };
        let _ = load_or_create_tls(dir.path(), &ca_instance).unwrap();

        let custom = InstanceConfig {
            tls: TlsMode::Enabled,
            tls_cert_path: Some(dir.path().join("tls/server.crt")),
            tls_key_path: Some(dir.path().join("tls/server.key")),
            ..InstanceConfig::default()
        };
        let loaded = load_or_create_tls(dir.path(), &custom).unwrap();
        assert_eq!(loaded.info.source, TlsSource::Custom);
        assert!(loaded.info.ca_cert_pem.is_none());
        assert!(loaded.info.ca_cert_path.is_none());
    }

    #[test]
    fn certificate_dns_hostname_prefers_exact_san_and_expands_wildcard() {
        let dir = tempfile::tempdir().unwrap();

        let exact_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut exact_params = CertificateParams::new(vec![
            "*.tailnet.example".to_string(),
            "mybox.tailnet.example".to_string(),
        ])
        .unwrap();
        exact_params.is_ca = IsCa::NoCa;
        let exact_cert = exact_params.self_signed(&exact_key).unwrap();
        let exact_path = dir.path().join("exact.pem");
        std::fs::write(&exact_path, exact_cert.pem()).unwrap();
        assert_eq!(
            certificate_dns_hostname(&exact_path).as_deref(),
            Some("mybox.tailnet.example")
        );

        let wild_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut wild_params =
            CertificateParams::new(vec!["*.tailnet.example".to_string()]).unwrap();
        wild_params.is_ca = IsCa::NoCa;
        let wild_cert = wild_params.self_signed(&wild_key).unwrap();
        let wild_path = dir.path().join("wild.pem");
        std::fs::write(&wild_path, wild_cert.pem()).unwrap();
        assert_eq!(
            certificate_dns_hostname(&wild_path).as_deref(),
            Some("xpressclaw.tailnet.example")
        );

        let ip_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut ip_params = CertificateParams::default();
        ip_params.subject_alt_names = vec![SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST))];
        let ip_cert = ip_params.self_signed(&ip_key).unwrap();
        let ip_path = dir.path().join("ip.pem");
        std::fs::write(&ip_path, ip_cert.pem()).unwrap();
        assert!(certificate_dns_hostname(&ip_path).is_none());
    }

    #[test]
    fn sanitize_host_authority_rejects_malformed_and_injected_hosts() {
        assert_eq!(
            sanitize_host_authority("192.168.1.10:8935").as_deref(),
            Some("192.168.1.10:8935")
        );
        assert_eq!(
            sanitize_host_authority("[::1]:8935").as_deref(),
            Some("[::1]:8935")
        );
        assert!(sanitize_host_authority("evil.com\r\nX-Injected: 1").is_none());
        assert!(sanitize_host_authority("user@evil.com").is_none());
        assert!(sanitize_host_authority("evil.com/path").is_none());
        assert!(sanitize_host_authority("").is_none());
    }

    #[tokio::test]
    async fn same_port_serves_https_redirects_http_and_exposes_ca_cert() {
        let dir = tempfile::tempdir().unwrap();
        let instance = InstanceConfig {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            tls: TlsMode::Enabled,
            ..InstanceConfig::default()
        };
        let loaded = load_or_create_tls(dir.path(), &instance).unwrap();
        let ca_pem = loaded.info.ca_cert_pem.clone().unwrap();

        let app = Router::new()
            .route(
                "/api/ping",
                get(
                    |ConnectInfo(peer): ConnectInfo<SocketAddr>,
                     tls: Option<Extension<TlsConnectionInfo>>| async move {
                        format!("tls={} peer={}", tls.is_some(), peer.ip())
                    },
                ),
            )
            .route(
                "/api/ws-test",
                get(|ws: axum::extract::WebSocketUpgrade| async move {
                    ws.on_upgrade(|mut socket| async move {
                        let _ = socket
                            .send(axum::extract::ws::Message::Text("hello-wss".into()))
                            .await;
                    })
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            serve_tls_with_http_redirect(listener, app, loaded, server_shutdown.cancelled_owned())
                .await
                .unwrap();
        });

        // 1. HTTPS request trusting the local CA succeeds and carries TlsConnectionInfo + ConnectInfo.
        let ca_cert = reqwest::Certificate::from_pem(ca_pem.as_bytes()).unwrap();
        let https_client = reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(ca_cert)
            .build()
            .unwrap();
        let body = https_client
            .get(format!("https://127.0.0.1:{}/api/ping", addr.port()))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "tls=true peer=127.0.0.1");

        // 2. Plain HTTP request to normal path gets 307 redirect to https://.
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let redirect = http_client
            .get(format!(
                "http://127.0.0.1:{}/settings/server?tab=1",
                addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(redirect.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            redirect.headers().get(LOCATION).unwrap().to_str().unwrap(),
            format!("https://127.0.0.1:{}/settings/server?tab=1", addr.port())
        );

        // 3. Plain HTTP GET /api/tls/ca.crt serves the public CA certificate directly.
        let ca_resp = http_client
            .get(format!("http://127.0.0.1:{}/api/tls/ca.crt", addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(ca_resp.status(), StatusCode::OK);
        assert_eq!(ca_resp.text().await.unwrap(), ca_pem);

        // 4. Plain HTTP with malicious Host header falls back to local_addr authority.
        let mut raw = tokio::net::TcpStream::connect(addr).await.unwrap();
        raw.write_all(b"GET / HTTP/1.1\r\nHost: attacker@evil.test\r\n\r\n")
            .await
            .unwrap();
        let mut response_buf = Vec::new();
        raw.read_to_end(&mut response_buf).await.unwrap();
        let response_text = String::from_utf8_lossy(&response_buf);
        assert!(response_text.contains("307 Temporary Redirect"));
        assert!(response_text.contains(&format!("location: https://127.0.0.1:{}/", addr.port())));

        // 5. WebSocket upgrade handshake over TLS (HTTP/1.1 Upgrade) returns 101 Switching Protocols.
        let mut root_store = rustls::RootCertStore::empty();
        for cert in parse_certs_from_pem(&ca_pem).unwrap() {
            root_store.add(cert).unwrap();
        }
        let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(root_store)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let server_name = rustls_pki_types::ServerName::try_from("localhost").unwrap();
        let mut tls_stream = connector.connect(server_name, tcp).await.unwrap();
        tls_stream
            .write_all(
                format!(
                    "GET /api/ws-test HTTP/1.1\r\n\
                     Host: localhost:{}\r\n\
                     Upgrade: websocket\r\n\
                     Connection: Upgrade\r\n\
                     Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                     Sec-WebSocket-Version: 13\r\n\r\n",
                    addr.port()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut ws_buf = [0u8; 512];
        let n = tls_stream.read(&mut ws_buf).await.unwrap();
        let ws_head = String::from_utf8_lossy(&ws_buf[..n]);
        assert!(
            ws_head.starts_with("HTTP/1.1 101"),
            "expected 101 Switching Protocols over TLS, got: {ws_head}"
        );

        shutdown.cancel();
        server_task.await.unwrap();
    }

    #[test]
    fn refresh_local_ca_if_needed_skips_unchanged_and_reissues_when_stale_or_expiring() {
        let dir = tempfile::tempdir().unwrap();
        let bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let initial = load_or_create_local_ca_tls(dir.path(), bind).unwrap();
        let initial_expiry = initial.leaf_not_after_unix.unwrap();

        // Unchanged SANs + fresh expiry => no-op.
        assert!(
            refresh_local_ca_if_needed(dir.path(), bind, &initial.info.sans, initial_expiry)
                .unwrap()
                .is_none()
        );

        // Simulated SAN change => reissues leaf under the same CA.
        let mut stale_sans = initial.info.sans.clone();
        stale_sans.push("198.51.100.99".to_string());
        let refreshed_san =
            refresh_local_ca_if_needed(dir.path(), bind, &stale_sans, initial_expiry)
                .unwrap()
                .expect("changed SAN set should trigger refresh");
        assert_eq!(
            refreshed_san.info.ca_fingerprint,
            initial.info.ca_fingerprint
        );

        // Simulated imminent expiry => reissues leaf under the same CA.
        let soon = OffsetDateTime::now_utc().unix_timestamp() + 60;
        let refreshed_exp = refresh_local_ca_if_needed(dir.path(), bind, &initial.info.sans, soon)
            .unwrap()
            .expect("near-expiry leaf should trigger refresh");
        assert_eq!(
            refreshed_exp.info.ca_fingerprint,
            initial.info.ca_fingerprint
        );
    }
}
