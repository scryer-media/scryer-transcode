//! The way to the core below the link: a TCP connection and, for a web
//! address over `https`, TLS to whatever serves it, usually a proxy before
//! the core. The WebSocket on top is [`scryer_transcode_link::carrier`]'s.
//!
//! The link does not rely on this TLS; its own handshake proves the core.
//! A certificate this system does not trust still refuses the connection,
//! with a code of its own, and nothing turns that off.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use rustls_platform_verifier::BuilderVerifierExt;
use scryer_transcode_link::{ErrorKind, LinkError};
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

/// `step`, given up after `limit`.
pub(crate) async fn within<T>(limit: Duration, what: &str, step: impl Future<Output = Result<T, LinkError>>) -> Result<T, LinkError> {
    tokio::time::timeout(limit, step).await.unwrap_or_else(|_| Err(LinkError::new(ErrorKind::Timeout, format!("{what} did not finish within {limit:?}"))))
}

pub(crate) async fn tcp(to: impl ToSocketAddrs, limit: Duration) -> Result<TcpStream, LinkError> {
    let tcp = within(limit, "connect", async { Ok(TcpStream::connect(to).await?) }).await?;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

/// TLS with the certificates this system trusts, read anew for each
/// connection: one installed later counts at the next dial.
pub(crate) async fn tls(tcp: TcpStream, host: &str, limit: Duration) -> Result<TlsStream<TcpStream>, LinkError> {
    within(limit, "TLS", async {
        // On Linux this reads the system's certificate files.
        let config = tokio::task::spawn_blocking(system_trust).await.map_err(|_| LinkError::new(ErrorKind::Tls, "the system's certificates were not read"))?;
        secure(tcp, host, config.map_err(refused)?).await
    })
    .await
}

fn system_trust() -> Result<ClientConfig, rustls::Error> {
    Ok(client()?.with_platform_verifier()?.with_no_client_auth())
}

fn client() -> Result<rustls::ConfigBuilder<ClientConfig, rustls::WantsVerifier>, rustls::Error> {
    ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider())).with_safe_default_protocol_versions()
}

async fn secure(tcp: TcpStream, host: &str, mut config: ClientConfig) -> Result<TlsStream<TcpStream>, LinkError> {
    // A WebSocket opens with an HTTP/1.1 upgrade: a proxy that would pick
    // HTTP/2 must not.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let name = ServerName::try_from(host.to_string()).map_err(|_| LinkError::new(ErrorKind::TlsCertificate, "no certificate can be for this host name"))?;
    TlsConnector::from(Arc::new(config)).connect(name, tcp).await.map_err(not_secured)
}

fn not_secured(e: io::Error) -> LinkError {
    match e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
        Some(cause) => refused(cause.clone()),
        None => e.into(),
    }
}

fn refused(e: rustls::Error) -> LinkError {
    let kind = if matches!(e, rustls::Error::InvalidCertificate(_)) { ErrorKind::TlsCertificate } else { ErrorKind::Tls };
    LinkError::new(kind, e.to_string())
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{RootCertStore, ServerConfig};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    /// A failure bound only.
    const LIMIT: Duration = Duration::from_secs(60);

    fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
        let body = parts.concat();
        let mut out = vec![tag];
        match body.len() {
            n @ 0..=127 => out.push(n as u8),
            n @ 128..=255 => out.extend([0x81, n as u8]),
            n => out.extend([0x82, (n >> 8) as u8, n as u8]),
        }
        out.extend(body);
        out
    }

    /// A certificate for `core.test`, signed by itself, and its key.
    fn certificate() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        const SEQUENCE: u8 = 0x30;
        const OID: u8 = 0x06;
        let random = SystemRandom::new();
        let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &random).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key.as_ref()).unwrap();
        let ecdsa_sha256 = der(SEQUENCE, &[&der(OID, &[&[0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 3, 2]])]);
        let name = der(SEQUENCE, &[&der(0x31, &[&der(SEQUENCE, &[&der(OID, &[&[0x55, 4, 3]]), &der(0x0c, &[b"core.test"])])])]);
        let valid = der(SEQUENCE, &[&der(0x17, &[b"200101000000Z"]), &der(0x17, &[b"491231235959Z"])]);
        let p256 = der(SEQUENCE, &[&der(OID, &[&[0x2a, 0x86, 0x48, 0xce, 0x3d, 2, 1]]), &der(OID, &[&[0x2a, 0x86, 0x48, 0xce, 0x3d, 3, 1, 7]])]);
        let public = der(SEQUENCE, &[&p256, &der(3, &[&[0], pair.public_key().as_ref()])]);
        let names = der(4, &[&der(SEQUENCE, &[&der(0x82, &[b"core.test"])])]);
        let extensions = der(0xa3, &[&der(SEQUENCE, &[&der(SEQUENCE, &[&der(OID, &[&[0x55, 0x1d, 0x11]]), &names])])]);
        let version = der(0xa0, &[&der(2, &[&[2]])]);
        let body = der(SEQUENCE, &[&version, &der(2, &[&[1]]), &ecdsa_sha256, &name, &valid, &name, &public, &extensions]);
        let signature = pair.sign(&random, &body).unwrap();
        let whole = der(SEQUENCE, &[&body, &ecdsa_sha256, &der(3, &[&[0], signature.as_ref()])]);
        (whole.into(), PrivatePkcs8KeyDer::from(key.as_ref().to_vec()).into())
    }

    /// A TLS server on the loopback that sends back what it reads first, or
    /// ends with the handshake; and a connection to it.
    async fn server(certificate: CertificateDer<'static>, key: PrivateKeyDer<'static>) -> (TcpStream, tokio::task::JoinHandle<io::Result<()>>) {
        let config = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let serving = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await?;
            let mut tls = TlsAcceptor::from(Arc::new(config)).accept(tcp).await?;
            let mut said = [0; 5];
            tls.read_exact(&mut said).await?;
            tls.write_all(&said).await?;
            tls.shutdown().await
        });
        (tcp(at, LIMIT).await.unwrap(), serving)
    }

    #[tokio::test]
    async fn a_certificate_this_system_does_not_trust_is_refused() {
        let (certificate, key) = certificate();
        let (tcp, serving) = server(certificate, key).await;
        let e = tls(tcp, "core.test", LIMIT).await.err().expect("refused");
        assert_eq!((e.kind(), e.code()), (ErrorKind::TlsCertificate, "LINK_TLS_CERTIFICATE"), "{e}");
        assert!(serving.await.unwrap().is_err(), "nothing was sent");
    }

    /// The same certificate, trusted: only its own name opens it.
    #[tokio::test]
    async fn a_trusted_certificate_counts_for_its_name_only() {
        for (host, opens) in [("core.test", true), ("other.test", false)] {
            let (certificate, key) = certificate();
            let mut roots = RootCertStore::empty();
            roots.add(certificate.clone()).unwrap();
            let config = client().unwrap().with_root_certificates(roots).with_no_client_auth();
            let (tcp, serving) = server(certificate, key).await;
            let opened = within(LIMIT, "TLS", secure(tcp, host, config)).await;
            if !opens {
                assert_eq!(opened.err().expect("refused").kind(), ErrorKind::TlsCertificate);
                continue;
            }
            let mut stream = opened.unwrap();
            stream.write_all(b"hello").await.unwrap();
            let mut back = Vec::new();
            tokio::time::timeout(LIMIT, stream.read_to_end(&mut back)).await.unwrap().unwrap();
            assert_eq!(back, b"hello");
            serving.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn a_server_without_tls_and_one_that_says_nothing_are_told_apart() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let (tcp_, plain) = tokio::join!(tcp(at, LIMIT), listener.accept());
        let (mut plain, _) = plain.unwrap();
        plain.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await.unwrap();
        assert_eq!(tls(tcp_.unwrap(), "core.test", LIMIT).await.err().expect("refused").kind(), ErrorKind::Tls);

        let (tcp_, silent) = tokio::join!(tcp(at, LIMIT), listener.accept());
        let e = tls(tcp_.unwrap(), "core.test", Duration::from_millis(1)).await.err().expect("given up");
        assert_eq!(e.kind(), ErrorKind::Timeout);
        drop(silent);
    }
}
