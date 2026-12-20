//! Which broker certificates the MQTT connection trusts, with TLS on:
//!
//! - nothing set: the public certificate authorities (`webpki-roots`), with
//!   the usual name and date checks;
//! - [`MqttConfig::ca_file`]: only the certificates in that PEM file (the
//!   broker's own certificate authority, or its certificate itself when that
//!   is not marked as an authority), with the same name and date checks;
//! - [`MqttConfig::fingerprint`]: only the certificate whose DER encoding has
//!   that SHA-256 ([`PinnedCertificate`]). Its name and dates are not checked
//!   (a self-signed broker certificate rarely names the address it is reached
//!   at); the TLS handshake signature is, with that certificate's key, so the
//!   broker must hold its private key.
//!
//! The CA file is read when a connection is set up (each start, each settings
//! change and each Test Connection), on a blocking thread.
//!
//! Test Connection also notes which certificate it refused ([`Refused`]), so
//! the settings can show its fingerprint and offer to trust it. It is refused
//! all the same: no login is sent until its fingerprint is in the settings.

use std::io::Read;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};

use super::MqttConfig;

/// A CA file larger than this is refused (a bundle of every public authority
/// is about 200 KB).
pub(super) const MAX_CA_FILE: u64 = 1024 * 1024;

/// What the connection fails with when the broker presents another
/// certificate than the one whose fingerprint was entered.
pub(crate) const FINGERPRINT_MISMATCH: &str =
    "the broker's certificate does not match the fingerprint entered";

/// The fingerprint of the broker certificate a connection refused, as
/// `camera_tls::fingerprint` writes it; unset while none was.
#[derive(Debug, Clone, Default)]
pub(super) struct Refused(Arc<OnceLock<String>>);

impl Refused {
    pub(super) fn fingerprint(&self) -> Option<String> {
        self.0.get().cloned()
    }
}

/// The rustls settings for `config` (TLS on). With `refused`, a broker
/// certificate that is not trusted is noted there; what is trusted is the
/// same.
pub(super) fn client_config(
    config: &MqttConfig,
    refused: Option<Refused>,
) -> Result<rustls::ClientConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut verifier = verifier(config, &provider)?;
    if let Some(refused) = refused {
        verifier = Arc::new(Noting {
            inner: verifier,
            refused,
        });
    }
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "TLS could not be set up".to_owned())?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

/// Which broker certificates `config` trusts (see the module).
fn verifier(
    config: &MqttConfig,
    provider: &Arc<CryptoProvider>,
) -> Result<Arc<dyn ServerCertVerifier>, String> {
    if !config.fingerprint.is_empty() {
        let pinned = PinnedCertificate::new(&config.fingerprint, Arc::clone(provider))?;
        return Ok(Arc::new(pinned));
    }
    let roots = if config.ca_file.is_empty() {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        roots
    } else {
        ca_file_roots(Path::new(&config.ca_file))?
    };
    let verifier =
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(provider))
            .build()
            .map_err(|_| "TLS could not be set up".to_owned())?;
    Ok(verifier)
}

/// Decides as `inner` does and notes the certificate it refuses.
#[derive(Debug)]
struct Noting {
    inner: Arc<dyn ServerCertVerifier>,
    refused: Refused,
}

impl ServerCertVerifier for Noting {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let decision = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        );
        if decision.is_err() {
            let _ = self
                .refused
                .0
                .set(crate::camera_tls::fingerprint(end_entity));
        }
        decision
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner
            .verify_tls12_signature(message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner
            .verify_tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// A refused broker certificate in words a person can act on; `None` for
/// other TLS failures (they keep their own words).
pub(super) fn describe(error: &rumqttc::TlsError) -> Option<String> {
    let error = match error {
        rumqttc::TlsError::TLS(error) => error,
        rumqttc::TlsError::Io(error) => error.get_ref()?.downcast_ref::<rustls::Error>()?,
        _ => return None,
    };
    let rustls::Error::InvalidCertificate(problem) = error else {
        return None;
    };
    let text = match problem {
        // Signed by another authority, or by one with the same name.
        CertificateError::UnknownIssuer | CertificateError::BadSignature => {
            "the broker's certificate is not signed by a trusted certificate authority. Choose \
             the broker's CA certificate file, or enter its certificate fingerprint"
        }
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            "the broker's certificate does not name the address entered. Enter the address it \
             names, or its certificate fingerprint"
        }
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
            "the broker's certificate has expired"
        }
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
            "the broker's certificate is not valid yet (check this computer's clock)"
        }
        CertificateError::Other(other) if other.0.downcast_ref::<Mismatch>().is_some() => {
            FINGERPRINT_MISMATCH
        }
        // A self-signed certificate marked as an authority (what `openssl req -x509`
        // makes by default), whatever is trusted.
        CertificateError::Other(other)
            if format!("{:?}", other.0).contains("CaUsedAsEndEntity") =>
        {
            "the broker's certificate is self-signed (marked as a certificate authority). \
             Enter its certificate fingerprint instead"
        }
        _ => return None,
    };
    Some(text.to_owned())
}

/// The certificates in the PEM file at `path`, as trust anchors.
pub(crate) fn ca_file_roots(path: &Path) -> Result<RootCertStore, String> {
    let unreadable = |reason: String| {
        format!(
            "Could not read the CA certificate file {}: {reason}",
            path.display()
        )
    };
    let metadata = std::fs::metadata(path).map_err(|e| unreadable(e.to_string()))?;
    // Not a pipe or a device: reading one could wait for ever.
    if !metadata.is_file() {
        return Err(unreadable("it is not a file".into()));
    }
    if metadata.len() > MAX_CA_FILE {
        return Err(unreadable("it is larger than 1 MB".into()));
    }
    let mut pem = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_CA_FILE + 1).read_to_end(&mut pem))
        .map_err(|e| unreadable(e.to_string()))?;
    if pem.len() as u64 > MAX_CA_FILE {
        return Err(unreadable("it is larger than 1 MB".into()));
    }
    let mut roots = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(&pem) {
        // The PEM error is not shown: it could quote the file.
        let certificate = certificate.map_err(|_| unreadable("it is not a PEM file".into()))?;
        roots
            .add(certificate)
            .map_err(|_| unreadable("a certificate in it cannot be read".into()))?;
    }
    if roots.is_empty() {
        return Err(unreadable(
            "it holds no certificate (-----BEGIN CERTIFICATE-----)".into(),
        ));
    }
    Ok(roots)
}

/// Accepts only the broker certificate with this SHA-256 (of its DER), and
/// checks the handshake signature with that certificate's public key.
#[derive(Debug)]
pub(crate) struct PinnedCertificate {
    sha256: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl PinnedCertificate {
    /// `fingerprint` in any form `camera_tls::normalize_fingerprint` reads.
    pub(crate) fn new(fingerprint: &str, provider: Arc<CryptoProvider>) -> Result<Self, String> {
        let invalid = || "The certificate fingerprint is not a SHA-256".to_owned();
        let normalized =
            crate::camera_tls::normalize_fingerprint(fingerprint).ok_or_else(invalid)?;
        let mut sha256 = [0u8; 32];
        for (byte, hex) in sha256.iter_mut().zip(normalized.split(':')) {
            *byte = u8::from_str_radix(hex, 16).map_err(|_| invalid())?;
        }
        Ok(Self { sha256, provider })
    }
}

#[derive(Debug)]
struct Mismatch;

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(FINGERPRINT_MISMATCH)
    }
}

impl std::error::Error for Mismatch {}

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // A fingerprint is public (anyone can read the certificate), so a
        // plain comparison is enough.
        if Sha256::digest(end_entity.as_ref()).as_slice() == self.sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(CertificateError::Other(
                rustls::OtherError(Arc::new(Mismatch)),
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> Arc<CryptoProvider> {
        Arc::new(rustls::crypto::ring::default_provider())
    }

    fn temp_file(name: &str, contents: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("nw-mqtt-{}-{name}", uuid::Uuid::new_v4()));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn a_pinned_certificate_matches_only_its_own_sha256() {
        let made = rcgen::generate_simple_self_signed(vec!["broker.local".into()]).unwrap();
        let other = rcgen::generate_simple_self_signed(vec!["broker.local".into()]).unwrap();
        let fingerprint = crate::camera_tls::fingerprint(made.cert.der());
        // Any usual way of writing it.
        for written in [
            fingerprint.clone(),
            fingerprint.to_lowercase(),
            fingerprint.replace(':', ""),
            fingerprint.replace(':', " "),
        ] {
            let pinned = PinnedCertificate::new(&written, provider()).unwrap();
            let name = ServerName::try_from("another.name").unwrap();
            assert!(pinned
                .verify_server_cert(made.cert.der(), &[], &name, &[], UnixTime::now())
                .is_ok());
            let refused = pinned
                .verify_server_cert(other.cert.der(), &[], &name, &[], UnixTime::now())
                .unwrap_err();
            assert!(
                describe(&rumqttc::TlsError::TLS(refused.clone())).as_deref()
                    == Some(FINGERPRINT_MISMATCH),
                "{refused}"
            );
        }
        assert!(PinnedCertificate::new("AB:CD", provider()).is_err());
        assert!(PinnedCertificate::new(&"zz".repeat(32), provider()).is_err());
    }

    #[test]
    fn a_ca_file_is_read_with_plain_errors() {
        let ca = rcgen::generate_simple_self_signed(vec!["ca".into()]).unwrap();
        let key_too = format!("{}{}", ca.key_pair.serialize_pem(), ca.cert.pem());
        let good = temp_file("good.pem", key_too.as_bytes());
        assert_eq!(ca_file_roots(&good).unwrap().len(), 1, "the key is skipped");

        let missing = std::env::temp_dir().join("nw-mqtt-no-such-ca.pem");
        let error = ca_file_roots(&missing).unwrap_err();
        assert!(
            error.starts_with("Could not read the CA certificate file"),
            "{error}"
        );

        let key_only = temp_file("key.pem", ca.key_pair.serialize_pem().as_bytes());
        let error = ca_file_roots(&key_only).unwrap_err();
        assert!(error.contains("holds no certificate"), "{error}");

        let secret = "not a certificate but s3cret text";
        let text = temp_file("text.pem", secret.as_bytes());
        let error = ca_file_roots(&text).unwrap_err();
        assert!(
            error.contains("holds no certificate") && !error.contains("s3cret"),
            "{error}"
        );

        let broken = temp_file(
            "broken.pem",
            b"-----BEGIN CERTIFICATE-----\n!!!s3cret!!!\n-----END CERTIFICATE-----\n",
        );
        let error = ca_file_roots(&broken).unwrap_err();
        assert!(!error.contains("s3cret"), "{error}");

        let large = temp_file("large.pem", &vec![b'a'; MAX_CA_FILE as usize + 1]);
        let error = ca_file_roots(&large).unwrap_err();
        assert!(error.contains("larger than 1 MB"), "{error}");

        let error = ca_file_roots(&std::env::temp_dir()).unwrap_err();
        assert!(error.contains("not a file"), "{error}");

        for path in [good, key_only, text, broken, large] {
            let _ = std::fs::remove_file(path);
        }
    }
}
