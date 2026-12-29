//! The way to the core below the link: a TCP connection and, for a web
//! address over `https`, TLS to whatever serves it, usually a proxy before
//! the core. The WebSocket on top is [`scryer_transcode_link::carrier`]'s.
//!
//! The link does not rely on this TLS; its own handshake proves the core.
//! A certificate this system does not trust still refuses the connection,
//! with a code of its own, unless the operator chose to take any
//! ([`CoreCertificate`]).

use std::io;
use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use rustls_platform_verifier::BuilderVerifierExt;
use scryer_transcode_link::enrol::CoreCertificate;
use scryer_transcode_link::{ErrorKind, LinkError, web_tls};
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
/// connection: one installed later counts at the next dial. Or with any
/// certificate, where no failure is the certificate's.
pub(crate) async fn tls(tcp: TcpStream, host: &str, certificate: CoreCertificate, limit: Duration) -> Result<TlsStream<TcpStream>, LinkError> {
    within(limit, "TLS", async {
        match certificate {
            CoreCertificate::Trusted => {}
            CoreCertificate::Any => {
                let config = web_tls::any_certificate().map_err(refused)?;
                return secure(tcp, host, config).await.map_err(|e| match e.kind() {
                    ErrorKind::TlsCertificate => LinkError::new(ErrorKind::Tls, e.detail()),
                    _ => e,
                });
            }
        }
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
    use rustls::RootCertStore;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use scryer_transcode_link::web_tls::self_signed::{self, certificate};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    /// A failure bound only.
    const LIMIT: Duration = Duration::from_secs(60);

    /// A TLS server on the loopback that sends back what it reads first, or
    /// ends with the handshake; and a connection to it.
    async fn server(certificate: CertificateDer<'static>, key: PrivateKeyDer<'static>) -> (TcpStream, tokio::task::JoinHandle<io::Result<()>>) {
        let config = self_signed::server(certificate, &key);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let serving = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await?;
            let mut tls = TlsAcceptor::from(config).accept(tcp).await?;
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
        let e = tls(tcp, "core.test", CoreCertificate::Trusted, LIMIT).await.err().expect("refused");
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

    /// Signed by itself and for another name: taken where any is.
    #[tokio::test]
    async fn any_certificate_opens_for_any_name_where_chosen() {
        for host in ["core.test", "other.test", "127.0.0.1"] {
            let (certificate, key) = certificate();
            let (tcp, serving) = server(certificate, key).await;
            let mut stream = tls(tcp, host, CoreCertificate::Any, LIMIT).await.unwrap();
            stream.write_all(b"hello").await.unwrap();
            let mut back = Vec::new();
            tokio::time::timeout(LIMIT, stream.read_to_end(&mut back)).await.unwrap().unwrap();
            assert_eq!(back, b"hello");
            serving.await.unwrap().unwrap();
        }
    }

    /// A server that does not hold the key of the certificate it shows.
    #[tokio::test]
    async fn the_handshake_is_signed_by_the_certificate_whichever_is_taken() {
        let ((certificate, _), (_, another)) = (certificate(), certificate());
        let (tcp, serving) = server(certificate, another).await;
        assert_eq!(tls(tcp, "core.test", CoreCertificate::Any, LIMIT).await.err().expect("refused").kind(), ErrorKind::Tls);
        assert!(serving.await.unwrap().is_err(), "nothing was sent");
    }

    #[tokio::test]
    async fn a_server_without_tls_and_one_that_says_nothing_are_told_apart() {
        for certificate in [CoreCertificate::Trusted, CoreCertificate::Any] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let at = listener.local_addr().unwrap();
            let (tcp_, plain) = tokio::join!(tcp(at, LIMIT), listener.accept());
            let (mut plain, _) = plain.unwrap();
            plain.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await.unwrap();
            assert_eq!(tls(tcp_.unwrap(), "core.test", certificate, LIMIT).await.err().expect("refused").kind(), ErrorKind::Tls);

            let (tcp_, silent) = tokio::join!(tcp(at, LIMIT), listener.accept());
            let e = tls(tcp_.unwrap(), "core.test", certificate, Duration::from_millis(1)).await.err().expect("given up");
            assert_eq!(e.kind(), ErrorKind::Timeout);
            drop(silent);
        }
    }
}
