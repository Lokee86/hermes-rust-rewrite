use anyhow::{Context, Result, ensure};
use base64::Engine;
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName},
};
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

pub(crate) type ClientTls = Arc<ClientConfig>;

pub(crate) fn client_config(tls_ca_pem: Option<&str>) -> Result<ClientTls> {
    let mut roots = RootCertStore::empty();
    if let Some(pem) = tls_ca_pem {
        let certs = parse_certificates(pem)?;
        ensure!(!certs.is_empty(), "TLS CA PEM contains no certificates");
        for cert in certs {
            roots
                .add(cert)
                .map_err(|_| anyhow::anyhow!("Invalid TLS CA certificate"))?;
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("Invalid TLS protocol versions")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

pub(crate) fn parse_certificates(pem: &str) -> Result<Vec<CertificateDer<'static>>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut certs = Vec::new();
    let mut rest = pem;
    while let Some(start) = rest.find(BEGIN) {
        let after = &rest[start + BEGIN.len()..];
        let Some(end) = after.find(END) else {
            anyhow::bail!("Unterminated TLS CA certificate");
        };
        let body: String = after[..end]
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(body)
            .context("Invalid TLS CA certificate encoding")?;
        ensure!(!bytes.is_empty(), "Empty TLS CA certificate");
        certs.push(CertificateDer::from(bytes));
        rest = &after[end + END.len()..];
    }
    Ok(certs)
}

pub(crate) async fn connect(
    host: &str,
    port: u16,
    config: &ClientTls,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let stream = TcpStream::connect((host, port))
        .await
        .with_context(|| format!("Could not connect to {host}:{port}"))?;
    upgrade(stream, host, config).await
}

pub(crate) async fn upgrade(
    stream: TcpStream,
    host: &str,
    config: &ClientTls,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let name = ServerName::try_from(host.to_owned())
        .map_err(|_| anyhow::anyhow!("Invalid TLS server name"))?;
    TlsConnector::from(config.clone())
        .connect(name, stream)
        .await
        .with_context(|| format!("TLS handshake with {host} failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_certificates_extracts_every_pem_block() {
        let one = "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----";
        let certs = parse_certificates(one).unwrap();
        assert_eq!(certs.len(), 1);
        assert_eq!(certs[0].as_ref(), b"ABC");
        // Two blocks with noise around them.
        let two = format!("junk\n{one}\nmore\n{one}\ntail");
        assert_eq!(parse_certificates(&two).unwrap().len(), 2);
        // No blocks returns an empty vec.
        assert_eq!(parse_certificates("no pem here").unwrap().len(), 0);
        // Unterminated, empty, and badly-encoded blocks fail.
        assert!(parse_certificates("-----BEGIN CERTIFICATE-----\nQUJD").is_err());
        assert!(
            parse_certificates("-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----").is_err()
        );
        assert!(
            parse_certificates("-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----")
                .is_err()
        );
    }
}
