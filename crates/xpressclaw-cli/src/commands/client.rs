//! HTTP client for talking to a running xpressclaw server.

use anyhow::{Context, Result};
use reqwest::Client;
use serde::de::DeserializeOwned;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;

/// A thin wrapper around reqwest that hits the local xpressclaw API.
pub struct ApiClient {
    client: Client,
    base_url: String,
}

impl ApiClient {
    pub fn for_instance(
        bind: IpAddr,
        port: u16,
        uses_tls: bool,
        ca_cert_path: Option<&Path>,
        tls_cert_path: Option<&Path>,
    ) -> Self {
        let target_ip = reachable_local_ip(bind);
        let cert_hostname = if uses_tls {
            tls_cert_path.and_then(xpressclaw_server::tls::certificate_dns_hostname)
        } else {
            None
        };

        let mut builder = Client::builder()
            // Instance lifecycle traffic is always directed at the local
            // machine. Never hand even public bootstrap responses to an
            // inherited corporate or user-configured proxy.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(3))
            .timeout(std::time::Duration::from_secs(10));
        if let Some(cert_path) = ca_cert_path {
            if let Ok(pem) = std::fs::read(cert_path) {
                if let Ok(cert) = reqwest::Certificate::from_pem(&pem) {
                    builder = builder.add_root_certificate(cert);
                }
            }
        }
        let base_origin = if let Some(hostname) = cert_hostname {
            // Pin DNS resolution to the local listener socket while keeping
            // full TLS certificate chain and hostname verification intact.
            builder = builder.resolve(&hostname, SocketAddr::new(target_ip, port));
            format!("https://{hostname}:{port}")
        } else {
            local_instance_url(bind, port, uses_tls)
        };
        Self {
            client: builder.build().expect("failed to build HTTP client"),
            base_url: format!("{base_origin}/api"),
        }
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!("{}{path}", self.base_url);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .with_context(|| format!("failed to connect to xpressclaw at {url}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("API error {status}: {body}");
        }

        resp.json().await.context("failed to parse API response")
    }
}

/// Connect to the local endpoint represented by a configured listener.
/// Wildcard listeners are reached through the corresponding loopback family;
/// an explicitly bound interface is reached through that exact address.
///
/// Tries the configured transport first and falls back to the alternate scheme
/// if the running server was started with `--tls` or `--no-tls`.
pub async fn connect_to(
    bind: IpAddr,
    port: u16,
    uses_tls: bool,
    ca_cert_path: Option<&Path>,
    tls_cert_path: Option<&Path>,
) -> Result<ApiClient> {
    let schemes = [uses_tls, !uses_tls];
    for scheme_tls in schemes {
        let client = ApiClient::for_instance(bind, port, scheme_tls, ca_cert_path, tls_cert_path);
        if let Ok(health) = client.get::<serde_json::Value>("/health").await {
            if health.get("status").is_none() {
                anyhow::bail!("port {port} is in use by another application (not xpressclaw)");
            }
            return Ok(client);
        }
    }

    anyhow::bail!(
        "xpressclaw is not running at {}. Start it with `xpressclaw up`",
        local_instance_url(bind, port, uses_tls)
    );
}

fn reachable_local_ip(bind: IpAddr) -> IpAddr {
    match bind {
        IpAddr::V4(address) if address.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(address) if address.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        address => address,
    }
}

fn local_instance_url(bind: IpAddr, port: u16, uses_tls: bool) -> String {
    let scheme = if uses_tls { "https" } else { "http" };
    match reachable_local_ip(bind) {
        IpAddr::V4(address) => format!("{scheme}://{address}:{port}"),
        IpAddr::V6(address) => format!("{scheme}://[{address}]:{port}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_listener_addresses_map_to_reachable_local_urls() {
        assert_eq!(
            local_instance_url("0.0.0.0".parse().unwrap(), 9000, false),
            "http://127.0.0.1:9000"
        );
        assert_eq!(
            local_instance_url("0.0.0.0".parse().unwrap(), 9000, true),
            "https://127.0.0.1:9000"
        );
        assert_eq!(
            local_instance_url("::".parse().unwrap(), 9001, false),
            "http://[::1]:9001"
        );
        assert_eq!(
            local_instance_url("::".parse().unwrap(), 9001, true),
            "https://[::1]:9001"
        );
        assert_eq!(
            local_instance_url("100.64.0.7".parse().unwrap(), 9002, true),
            "https://100.64.0.7:9002"
        );
    }

    #[tokio::test]
    async fn custom_dns_only_tls_cert_connects_locally_with_hostname_verification() {
        let dir = tempfile::tempdir().unwrap();
        let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut ca_params = rcgen::CertificateParams::default();
        let mut ca_dn = rcgen::DistinguishedName::new();
        ca_dn.push(rcgen::DnType::CommonName, "Test Custom CA");
        ca_params.distinguished_name = ca_dn;
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let ca_path = dir.path().join("ca.crt");
        std::fs::write(&ca_path, ca_cert.pem()).unwrap();

        let issuer = rcgen::Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).unwrap();
        let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut leaf_params =
            rcgen::CertificateParams::new(vec!["mybox.tailnet.example".to_string()]).unwrap();
        let mut leaf_dn = rcgen::DistinguishedName::new();
        leaf_dn.push(rcgen::DnType::CommonName, "mybox.tailnet.example");
        leaf_params.distinguished_name = leaf_dn;
        leaf_params.is_ca = rcgen::IsCa::NoCa;
        leaf_params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        let cert_path = dir.path().join("custom.crt");
        let key_path = dir.path().join("custom.key");
        std::fs::write(
            &cert_path,
            format!("{}\n{}", leaf_cert.pem(), ca_cert.pem()),
        )
        .unwrap();
        std::fs::write(&key_path, leaf_key.serialize_pem()).unwrap();

        let instance = xpressclaw_core::config::InstanceConfig {
            bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            tls: xpressclaw_core::config::TlsMode::Enabled,
            tls_cert_path: Some(cert_path.clone()),
            tls_key_path: Some(key_path),
            ..Default::default()
        };
        let loaded = xpressclaw_server::tls::load_or_create_tls(dir.path(), &instance).unwrap();

        let app = axum::Router::new().route(
            "/api/health",
            axum::routing::get(|| async { axum::Json(serde_json::json!({ "status": "ok" })) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            xpressclaw_server::tls::serve_tls_with_http_redirect(
                listener,
                app,
                loaded,
                server_shutdown.cancelled_owned(),
            )
            .await
            .unwrap();
        });

        // Without tls_cert_path, IP-based verification fails against a DNS-only cert.
        assert!(connect_to(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port,
            true,
            Some(&ca_path),
            None
        )
        .await
        .is_err());

        // With tls_cert_path, the client resolves the cert's DNS SAN to 127.0.0.1 and succeeds.
        let api = connect_to(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port,
            true,
            Some(&ca_path),
            Some(&cert_path),
        )
        .await
        .unwrap();
        let health: serde_json::Value = api.get("/health").await.unwrap();
        assert_eq!(health["status"], "ok");

        shutdown.cancel();
        server_task.await.unwrap();
    }
}
