//! Shared X.509 certificate hostname inspection utilities used by both the
//! CLI and Desktop clients when connecting locally to a custom-TLS listener.

use std::net::IpAddr;
use std::path::Path;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::CertificateDer;
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::{FromDer, X509Certificate};

/// Extract a certificate-valid DNS hostname from the leaf PEM certificate at
/// `cert_path`, if present. Prefers an exact DNS SAN over a wildcard SAN
/// (`*.example.com` is expanded to `xpressclaw.example.com`).
///
/// Used by local CLI and Desktop lifecycle clients when talking to an instance
/// configured with a DNS-only custom certificate (such as Let's Encrypt or
/// Tailscale) so TLS hostname verification succeeds while still connecting
/// locally.
pub fn certificate_dns_hostname(cert_path: &Path) -> Option<String> {
    let leaf = CertificateDer::pem_file_iter(cert_path)
        .ok()?
        .next()?
        .ok()?;
    certificate_dns_hostname_from_der(leaf.as_ref())
}

fn certificate_dns_hostname_from_der(der: &[u8]) -> Option<String> {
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

/// Validates that `name` is a syntactically valid ASCII DNS hostname (not an IP).
pub fn is_valid_dns_san(name: &str) -> bool {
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
