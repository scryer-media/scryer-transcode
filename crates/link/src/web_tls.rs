//! TLS to a core's web address whose certificate the operator chose not to
//! have checked ([`CoreCertificate::Any`]). Only the certificate's chain and
//! name are left unchecked: the handshake still has to complete, and the
//! server still has to sign it with the key of the certificate it shows.
//!
//! [`CoreCertificate::Any`]: crate::enrol::CoreCertificate::Any

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, SignatureScheme};

/// A client that takes any certificate, for the core's web address alone.
pub fn any_certificate() -> Result<ClientConfig, Error> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let verifier = Arc::new(HandshakeOnly(provider.clone()));
    let config = ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?;
    Ok(config.dangerous().with_custom_certificate_verifier(verifier).with_no_client_auth())
}

#[derive(Debug)]
struct HandshakeOnly(Arc<CryptoProvider>);

impl ServerCertVerifier for HandshakeOnly {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, certificate, signed, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, certificate, signed, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// A certificate signed by itself, for tests of what takes one.
#[cfg(any(test, feature = "test-support"))]
pub mod self_signed {
    use ::aws_lc_rs::rand::SystemRandom;
    use ::aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use rustls::ServerConfig;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    use super::*;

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

    /// A new certificate for `core.test`, and its key.
    pub fn certificate() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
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

    /// A server that shows `certificate`, whether or not `key` is its own.
    pub fn server(certificate: CertificateDer<'static>, key: &PrivateKeyDer<'static>) -> Arc<ServerConfig> {
        let shown = rustls::sign::CertifiedKey::new(vec![certificate], aws_lc_rs::sign::any_supported_type(key).unwrap());
        let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(shown)));
        Arc::new(config)
    }
}
