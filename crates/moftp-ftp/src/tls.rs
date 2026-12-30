//! TLS configuration for explicit (`ftpes://`) and implicit (`ftps://`) FTPS.
//!
//! Trust roots come from the OS native certificate store plus an optional
//! `ssl:ca-file` PEM bundle. `ssl:verify-certificate=false` disables chain and
//! hostname verification (with a warning); `ssl:check-hostname=false` keeps chain
//! verification while ignoring the configured server name.

use std::sync::Arc;

use moftp_core::error::{Error, Result};
use moftp_core::settings::Settings;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    ring, verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore,
    SignatureScheme,
};
use suppaftp::tokio::AsyncRustlsConnector;
use tokio_rustls::TlsConnector;
use tracing::warn;

/// Verifier used when `ssl:verify-certificate=false`. Handshake signatures are
/// still checked, but the peer certificate chain and hostname are not.
#[derive(Debug)]
struct NoCertificateVerification {
    schemes: WebPkiSupportedAlgorithms,
}

impl NoCertificateVerification {
    #[allow(deprecated)]
    fn new() -> Self {
        Self {
            schemes: ring::default_provider().signature_verification_algorithms,
        }
    }
}

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.schemes)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.schemes)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes.supported_schemes()
    }
}

/// Wraps a real verifier so chain validation still happens when
/// `ssl:check-hostname=false`, using a DNS name taken from the peer certificate.
#[derive(Debug)]
struct IgnoreHostnameVerifier {
    inner: Arc<dyn ServerCertVerifier>,
}

impl ServerCertVerifier for IgnoreHostnameVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        let name = cert_dns_name(end_entity.as_ref())
            .ok_or_else(|| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
        let server_name = ServerName::try_from(name)
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
        self.inner
            .verify_server_cert(end_entity, intermediates, &server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn root_hint_subjects(&self) -> Option<&[rustls::DistinguishedName]> {
        self.inner.root_hint_subjects()
    }
}

/// Read one ASN.1 DER TLV header. Returns `(tag, content_start, content_end, next)`.
fn der_tlv(input: &[u8]) -> Option<(u8, usize, usize, usize)> {
    if input.len() < 2 {
        return None;
    }
    let tag = input[0];
    let first = input[1];
    let (len, header) = if first & 0x80 == 0 {
        (usize::from(first), 2)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 || input.len() < 2 + n {
            return None;
        }
        let mut len = 0usize;
        for &b in &input[2..2 + n] {
            len = len.checked_mul(256)?.checked_add(usize::from(b))?;
        }
        (len, 2 + n)
    };
    let end = header.checked_add(len)?;
    if end > input.len() {
        return None;
    }
    Some((tag, header, end, end))
}

/// Parse consecutive DER TLVs from a content slice.
fn der_tlv_items(input: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < input.len() {
        let (tag, cstart, cend, next) = der_tlv(&input[pos..])?;
        out.push((tag, &input[pos + cstart..pos + cend]));
        pos += next;
    }
    Some(out)
}

/// Parse the children of the DER TLV starting at `input`.
fn der_children(input: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let (_, start, end, _) = der_tlv(input)?;
    der_tlv_items(&input[start..end])
}

/// Best-effort extraction of the first DNS SAN (or subject CN) from a DER
/// X.509 certificate, so chain-only verification has a name to validate against.
fn cert_dns_name(der: &[u8]) -> Option<String> {
    let (_, tbs_start, tbs_end, _) = der_tlv(der)?;
    let (_, _, content_end, _) = der_tlv(der.get(tbs_start..tbs_end)?)?;
    let fields = der_children(der.get(tbs_start..tbs_start + content_end)?)?;
    // tbsCertificate fields: [0] version (optional), serial, signature,
    // issuer, validity, subject, subjectPublicKeyInfo, [3] extensions.
    let mut pos = usize::from(fields.first().is_some_and(|(t, _)| *t == 0xa0));
    pos += 4; // serialNumber, signature, issuer, validity
    let subject = fields.get(pos).map(|(_, c)| *c);
    pos += 2; // subject + subjectPublicKeyInfo
    let extensions = fields
        .get(pos)
        .and_then(|(t, c)| (*t == 0xa3).then_some(*c));

    // Prefer dNSName inside SAN extension (2.5.29.17).
    if let Some(exts) = extensions {
        if let Some(ext_list) = der_children(exts) {
            for (_, ext) in ext_list {
                let parts = der_tlv_items(ext)?;
                if parts
                    .first()
                    .is_some_and(|(_, oid)| *oid == [0x55, 0x1d, 0x11])
                {
                    // OCTET STRING (possibly preceded by a critical BOOLEAN)
                    // contains a SEQUENCE of GeneralName.
                    if let Some((0x04, san_bytes)) = parts.iter().find(|(tag, _)| *tag == 0x04) {
                        if let Some(names) = der_children(san_bytes) {
                            if let Some((0x82, dns)) = names.iter().find(|(tag, _)| *tag == 0x82) {
                                if let Ok(s) = std::str::from_utf8(dns) {
                                    let name = s.trim_start_matches("*.").to_string();
                                    if !name.is_empty() {
                                        return Some(name);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Fallback: first UTF8/PrintableString CN (OID 2.5.4.3) in subject RDN sequence.
    if let Some(subj) = subject {
        if let Some(rdns) = der_tlv_items(subj) {
            for (_, rdn) in rdns {
                if let Some(attrs) = der_tlv_items(rdn) {
                    for (_, attr) in attrs {
                        let parts = der_tlv_items(attr)?;
                        if parts
                            .first()
                            .is_some_and(|(_, oid)| *oid == [0x55, 0x04, 0x03])
                        {
                            if let Some((_, val)) = parts.get(1) {
                                return std::str::from_utf8(val)
                                    .ok()
                                    .map(|s| s.trim_start_matches("*.").to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Build the TLS connector honoring `ssl:ca-file`, `ssl:verify-certificate`,
/// and `ssl:check-hostname`.
pub fn tls_connector(settings: &Settings) -> Result<AsyncRustlsConnector> {
    let mut roots = rustls_native_certs::load_native_certs().certs;
    let ca_file = settings.string("ssl:ca-file");
    if !ca_file.is_empty() {
        let pem = std::fs::read(&ca_file)
            .map_err(|e| Error::Connect(format!("cannot read ssl:ca-file '{ca_file}': {e}")))?;
        let mut cursor = std::io::Cursor::new(pem);
        let mut added = 0usize;
        for cert in rustls_pemfile::certs(&mut cursor) {
            let cert = cert.map_err(|e| Error::Connect(format!("invalid ssl:ca-file: {e}")))?;
            roots.push(cert);
            added += 1;
        }
        if added == 0 {
            return Err(Error::Connect(format!(
                "ssl:ca-file '{ca_file}' contains no certificates"
            )));
        }
    }

    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Connect(format!("TLS config: {e}")))?;

    let config = if !settings.bool("ssl:verify-certificate") {
        warn!("ssl:verify-certificate=false: TLS certificate verification disabled");
        let verifier: Arc<dyn ServerCertVerifier> = Arc::new(NoCertificateVerification::new());
        builder
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth()
    } else {
        let mut store = RootCertStore::empty();
        for cert in roots {
            let _ = store.add(cert);
        }
        let verifier =
            rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider)
                .build()
                .map_err(|e| Error::Connect(format!("TLS verifier: {e}")))?;
        if settings.bool("ssl:check-hostname") {
            builder.with_webpki_verifier(verifier).with_no_client_auth()
        } else {
            warn!("ssl:check-hostname=false: TLS hostname verification disabled");
            let verifier: Arc<dyn ServerCertVerifier> =
                Arc::new(IgnoreHostnameVerifier { inner: verifier });
            builder
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_no_client_auth()
        }
    };

    Ok(AsyncRustlsConnector::from(TlsConnector::from(Arc::new(
        config,
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ca_file_missing_reports_error() {
        let mut settings = Settings::default();
        settings
            .set_str("ssl:ca-file", "/nonexistent/moftp-ca.pem")
            .unwrap();
        let err = tls_connector(&settings).unwrap_err();
        assert!(err.to_string().contains("ssl:ca-file"), "{err}");
    }

    #[test]
    fn extract_dns_name_from_generated_cert() {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()])
            .unwrap();
        let der = key.cert.der().as_ref();
        let name = cert_dns_name(der);
        assert_eq!(name.as_deref(), Some("localhost"), "{name:?}");
    }

    #[test]
    fn default_and_insecure_connectors_build() {
        let settings = Settings::default();
        assert!(tls_connector(&settings).is_ok());
        let mut settings = Settings::default();
        settings.set_str("ssl:verify-certificate", "no").unwrap();
        assert!(tls_connector(&settings).is_ok());
        settings.set_str("ssl:verify-certificate", "yes").unwrap();
        settings.set_str("ssl:check-hostname", "no").unwrap();
        assert!(tls_connector(&settings).is_ok());
    }
}
