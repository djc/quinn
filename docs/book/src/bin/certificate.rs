use std::{error::Error, hash::Hasher, sync::Arc};

use quinn::{ClientConfig, crypto::rustls::QuicClientConfig};
use rustls::{
    client::danger,
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject},
};

#[allow(unused_variables)]
fn main() {
    let (self_signed_certs, self_signed_key) = generate_self_signed_cert().unwrap();
    let (certs, key) = read_certs_from_file().unwrap();
    let provider = Arc::new(rustls_aws_lc_rs::DEFAULT_PROVIDER);
    let server_config =
        quinn::ServerConfig::with_single_cert(certs, key, provider.clone()).unwrap();
    let client_config = quinn::ClientConfig::try_with_platform_verifier(provider).unwrap();
}

#[allow(dead_code)] // Included in `certificate.md`
fn configure_client() -> Result<ClientConfig, Box<dyn Error>> {
    let provider = Arc::new(rustls_aws_lc_rs::DEFAULT_PROVIDER);
    let verifier = Arc::new(SkipServerVerification(provider.clone()));
    let crypto = rustls::ClientConfig::builder(provider)
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth()?;

    Ok(ClientConfig::new(Arc::new(QuicClientConfig::try_from(
        crypto,
    )?)))
}

// Implementation of `ServerVerifier` that verifies everything as trustworthy.
#[derive(Debug)]
struct SkipServerVerification(Arc<CryptoProvider>);

impl danger::ServerVerifier for SkipServerVerification {
    fn verify_identity<'a>(
        &self,
        identity: &danger::ServerIdentity<'a, '_>,
    ) -> Result<rustls::crypto::VerifiedIdentity<'a>, rustls::Error> {
        Ok(rustls::crypto::VerifiedIdentity::assertion(
            identity.identity.clone(),
            None,
        ))
    }

    fn verify_tls12_signature(
        &self,
        input: &danger::SignatureVerificationInput<'_>,
    ) -> Result<danger::HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(input, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        input: &danger::SignatureVerificationInput<'_>,
    ) -> Result<danger::HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(input, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::crypto::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }

    fn request_ocsp_response(&self) -> bool {
        false
    }

    fn hash_config(&self, h: &mut dyn Hasher) {
        for scheme in self.supported_verify_schemes() {
            h.write_u16(scheme.0);
        }
    }
}

fn generate_self_signed_cert()
-> Result<(CertificateDer<'static>, PrivatePkcs8KeyDer<'static>), Box<dyn Error>> {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
    let cert_der = CertificateDer::from(cert.cert);
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    Ok((cert_der, key))
}

fn read_certs_from_file()
-> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), Box<dyn Error>> {
    let certs = CertificateDer::pem_file_iter("./fullchain.pem")
        .unwrap()
        .map(|cert| cert.unwrap())
        .collect();
    let key = PrivateKeyDer::from_pem_file("./privkey.pem").unwrap();
    Ok((certs, key))
}
