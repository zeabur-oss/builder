//! The HTTP/1.1 client of the controller, the agent and the build Job: hyper with rustls on
//! aws-lc-rs.

use std::sync::Arc;

use bytes::Bytes;
use http_body_util::Full;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::{Connect, HttpConnector};
use hyper_util::rt::TokioExecutor;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use rustls::{ClientConfig, RootCertStore};
use rustls_native_certs::CertificateResult;

/// A client for `http://` and `https://` URLs over the connector `C`.
pub type HttpClient<C = HttpConnector> = Client<HttpsConnector<C>, Full<Bytes>>;

/// Why a client could not be built.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The registry CA is not PEM.
    #[error("cannot read the registry CA: {0}")]
    ReadCa(#[source] rustls::pki_types::pem::Error),
    /// The registry CA is no certificate.
    #[error("cannot use the registry CA: {0}")]
    UseCa(#[source] rustls::Error),
    /// The registry CA has no certificate block.
    #[error("the registry CA holds no certificate")]
    EmptyCa,
    /// No certificate of the system is usable and no CA was given.
    #[error("no usable CA certificates found: {0:?}")]
    NoCa(Vec<rustls_native_certs::Error>),
    /// The TLS library has no protocol version to offer.
    #[error("cannot configure TLS: {0}")]
    Tls(#[source] rustls::Error),
}

/// A TCP connector that lets the TLS layer take `https://` URLs.
#[must_use]
pub fn connector() -> HttpConnector {
    let mut connector = HttpConnector::new();
    connector.enforce_http(false);
    connector
}

/// A client over `connector` that trusts the system's CA bundle (`SSL_CERT_FILE` or
/// `/etc/ssl/certs`) and `ca`, a PEM bundle.
///
/// # Errors
///
/// `ca` cannot be used, or there is no root certificate at all.
pub fn client<C>(connector: C, ca: Option<&str>) -> Result<HttpClient<C>, ClientError>
where
    HttpsConnector<C>: Connect + Clone,
{
    let config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(ClientError::Tls)?
    .with_root_certificates(roots(rustls_native_certs::load_native_certs(), ca)?)
    .with_no_client_auth();
    let https = HttpsConnectorBuilder::new()
        .with_tls_config(config)
        .https_or_http()
        .enable_http1()
        .wrap_connector(connector);
    Ok(Client::builder(TokioExecutor::new()).build(https))
}

/// The system's certificates that rustls can parse, and each certificate of `ca`.
fn roots(system: CertificateResult, ca: Option<&str>) -> Result<RootCertStore, ClientError> {
    let mut roots = RootCertStore::empty();
    // A system store can hold certificates that rustls rejects ([`add_parsable_certificates`]).
    //
    // [`add_parsable_certificates`]: https://docs.rs/rustls/0.23/rustls/struct.RootCertStore.html#method.add_parsable_certificates
    roots.add_parsable_certificates(system.certs);
    if let Some(ca) = ca {
        let mut certs = CertificateDer::pem_slice_iter(ca.as_bytes()).peekable();
        if certs.peek().is_none() {
            return Err(ClientError::EmptyCa);
        }
        for cert in certs {
            let cert = cert.map_err(ClientError::ReadCa)?;
            roots.add(cert).map_err(ClientError::UseCa)?;
        }
    }
    if roots.is_empty() {
        return Err(ClientError::NoCa(system.errors));
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Byte-exact parser input: PEM around bytes that are no certificate.
    const BAD: &str =
        "-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydGlmaWNhdGU=\n-----END CERTIFICATE-----\n";

    fn ca() -> String {
        rcgen::generate_simple_self_signed(vec!["registry".to_owned()])
            .unwrap()
            .cert
            .pem()
    }

    fn store(pem: &str) -> CertificateResult {
        let mut found = CertificateResult::default();
        found.certs = CertificateDer::pem_slice_iter(pem.as_bytes())
            .collect::<Result<_, _>>()
            .unwrap();
        found
    }

    #[test]
    fn a_system_certificate_that_cannot_be_parsed_is_skipped() {
        let found = store(&format!("{BAD}{}", ca()));
        assert_eq!(roots(found, None).unwrap().len(), 1);
    }

    #[test]
    fn no_usable_certificate_at_all_is_an_error() {
        for found in [store(BAD), store("")] {
            assert!(matches!(roots(found, None), Err(ClientError::NoCa(_))));
        }
    }

    #[test]
    fn the_given_ca_is_enough_without_a_system_store() {
        assert_eq!(roots(store(BAD), Some(&ca())).unwrap().len(), 1);
    }

    #[test]
    fn a_given_ca_that_cannot_be_used_is_an_error() {
        let read = |pem: &str| roots(store(&ca()), Some(pem));
        assert!(matches!(read(BAD), Err(ClientError::UseCa(_))));
        assert!(matches!(
            read(&format!("{}{BAD}", ca())),
            Err(ClientError::UseCa(_))
        ));
        assert!(matches!(
            read("-----BEGIN CERTIFICATE-----\nbm90"),
            Err(ClientError::ReadCa(_))
        ));
        for empty in ["", "not a PEM"] {
            assert!(
                matches!(read(empty), Err(ClientError::EmptyCa)),
                "{empty:?}"
            );
        }
    }
}
