//! Where the directory is and how its connection is protected.
//!
//! - `ldaps://host[:636]`: TLS from the first byte.
//! - `ldap://host[:389]` with StartTLS: TLS before anything else is sent
//!   (the service account's password included).
//! - `ldap://host` without StartTLS: unencrypted, refused unless the admin
//!   turned on "Allow unencrypted LDAP" (`allow_insecure_ldap`); passwords
//!   then cross the network readable.
//!
//! Which server certificates are trusted follows the MQTT connection's rules
//! (`crate::mqtt::tls`): the public certificate authorities by default, only
//! those in a CA certificate file, or only the certificate with a given
//! SHA-256 fingerprint.

use std::path::Path;
use std::sync::Arc;

use rustls::{CertificateError, RootCertStore};

use super::DirectoryConfig;

/// How the connection is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    /// `ldaps://`.
    Tls,
    /// `ldap://` with StartTLS.
    StartTls,
    /// `ldap://` without encryption (only when allowed).
    Plain,
}

/// A directory server's address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub security: Security,
}

/// What the connection refuses when the address is unencrypted.
pub const INSECURE_REFUSED: &str = "This ldap:// address is not encrypted. Turn on StartTLS, use \
     an ldaps:// address, or allow unencrypted LDAP (passwords then cross the network readable).";

impl Endpoint {
    /// The server named by `config`, or why it cannot be used.
    pub fn of(config: &DirectoryConfig) -> Result<Self, String> {
        let url = config.url.trim();
        if url.is_empty() {
            return Err("Enter the directory server's address (ldaps://… or ldap://…)".into());
        }
        let parsed = url::Url::parse(url)
            .map_err(|_| "The directory address is not a valid ldaps:// or ldap:// address")?;
        let (default_port, tls) = match parsed.scheme() {
            "ldaps" => (636, true),
            "ldap" => (389, false),
            _ => return Err("The directory address must start with ldaps:// or ldap://".into()),
        };
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("Put the service account in Bind DN, not in the address".into());
        }
        if parsed.query().is_some()
            || parsed.fragment().is_some()
            || !matches!(parsed.path(), "" | "/")
        {
            return Err(
                "The directory address takes a server and port only (put the base DN in Base DN)"
                    .into(),
            );
        }
        let host = match parsed.host() {
            Some(url::Host::Domain(name)) if !name.is_empty() => name.to_owned(),
            Some(url::Host::Ipv4(ip)) => ip.to_string(),
            Some(url::Host::Ipv6(ip)) => ip.to_string(),
            _ => return Err("The directory address has no server name".into()),
        };
        let security = match (tls, config.starttls) {
            (true, true) => {
                return Err(
                    "StartTLS is for ldap:// addresses; ldaps:// is encrypted already".into(),
                )
            }
            (true, false) => Security::Tls,
            (false, true) => Security::StartTls,
            (false, false) if config.allow_insecure_ldap => Security::Plain,
            (false, false) => return Err(INSECURE_REFUSED.into()),
        };
        Ok(Self {
            host,
            port: parsed.port().unwrap_or(default_port),
            security,
        })
    }

    /// Whether the connection is encrypted.
    pub fn encrypted(&self) -> bool {
        self.security != Security::Plain
    }
}

/// Why the certificate settings cannot be used, or `Ok` (the CA file is not
/// read here).
pub fn check_trust(config: &DirectoryConfig) -> Result<(), String> {
    check_trust_of(&config.ca_file, &config.fingerprint)
}

/// [`check_trust`] for any connection with a CA file and a fingerprint
/// (also single sign-on's, `crate::accounts::oidc`).
pub fn check_trust_of(ca_file: &str, fingerprint: &str) -> Result<(), String> {
    if !ca_file.trim().is_empty() && !fingerprint.trim().is_empty() {
        return Err(
            "Choose either a CA certificate file or a certificate fingerprint, not both".into(),
        );
    }
    if !fingerprint.trim().is_empty()
        && crate::camera_tls::normalize_fingerprint(fingerprint).is_none()
    {
        return Err("The certificate fingerprint is not a SHA-256 (64 hex digits)".into());
    }
    Ok(())
}

/// The rustls settings for `config`. Reads the CA file: call off the async
/// workers.
pub fn client_config(config: &DirectoryConfig) -> Result<rustls::ClientConfig, String> {
    client_config_of(&config.ca_file, &config.fingerprint)
}

/// [`client_config`] for any connection: the public certificate
/// authorities, only those in `ca_file`, or only the certificate whose
/// SHA-256 is `fingerprint`.
pub fn client_config_of(ca_file: &str, fingerprint: &str) -> Result<rustls::ClientConfig, String> {
    check_trust_of(ca_file, fingerprint)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|_| "TLS could not be set up".to_owned())?;
    let fingerprint = fingerprint.trim();
    if !fingerprint.is_empty() {
        let pinned = crate::mqtt::tls::PinnedCertificate::new(fingerprint, provider)?;
        return Ok(builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(pinned))
            .with_no_client_auth());
    }
    let ca_file = ca_file.trim();
    let roots = if ca_file.is_empty() {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        roots
    } else {
        crate::mqtt::tls::ca_file_roots(Path::new(ca_file))?
    };
    Ok(builder.with_root_certificates(roots).with_no_client_auth())
}

/// A refused server certificate in words an admin can act on, if `error`
/// is one.
pub fn describe(error: &std::io::Error) -> Option<String> {
    certificate_problem(
        error.get_ref()?.downcast_ref::<rustls::Error>()?,
        "The directory server's",
    )
}

/// A refused certificate in words an admin can act on, if `error` is one;
/// `whose` begins the sentence ("The directory server's").
pub fn certificate_problem(error: &rustls::Error, whose: &str) -> Option<String> {
    let rustls::Error::InvalidCertificate(problem) = error else {
        return None;
    };
    let text = match problem {
        CertificateError::UnknownIssuer | CertificateError::BadSignature => {
            "certificate is not signed by a trusted certificate authority. Choose its CA \
             certificate file, or enter its certificate fingerprint"
        }
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            "certificate does not name the address entered. Enter the name it has, or its \
             certificate fingerprint"
        }
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
            "certificate has expired"
        }
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
            "certificate is not valid yet (check this computer's clock)"
        }
        CertificateError::Other(other)
            if other.to_string() == crate::mqtt::tls::FINGERPRINT_MISMATCH =>
        {
            "certificate does not match the fingerprint entered"
        }
        CertificateError::Other(other) if format!("{other:?}").contains("CaUsedAsEndEntity") => {
            "certificate is self-signed (marked as a certificate authority). Enter its \
             certificate fingerprint instead"
        }
        _ => "certificate was refused",
    };
    Some(format!("{whose} {text}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(url: &str) -> DirectoryConfig {
        DirectoryConfig {
            url: url.into(),
            ..DirectoryConfig::default()
        }
    }

    #[test]
    fn ldaps_is_tls_and_ldap_needs_starttls_unless_allowed() {
        let ldaps = Endpoint::of(&config("ldaps://dc1.example.com")).unwrap();
        assert_eq!(
            (ldaps.host.as_str(), ldaps.port, ldaps.security),
            ("dc1.example.com", 636, Security::Tls)
        );
        assert_eq!(
            Endpoint::of(&config("ldaps://dc1:3269/")).unwrap().port,
            3269
        );
        // Plain ldap:// is refused by default.
        let error = Endpoint::of(&config("ldap://dc1.example.com")).unwrap_err();
        assert_eq!(error, INSECURE_REFUSED);
        let starttls = Endpoint::of(&DirectoryConfig {
            starttls: true,
            ..config("ldap://dc1.example.com")
        })
        .unwrap();
        assert_eq!(
            (starttls.port, starttls.security),
            (389, Security::StartTls)
        );
        assert!(starttls.encrypted());
        let plain = Endpoint::of(&DirectoryConfig {
            allow_insecure_ldap: true,
            ..config("ldap://10.0.0.5:3268")
        })
        .unwrap();
        assert_eq!(
            (plain.host.as_str(), plain.port, plain.security),
            ("10.0.0.5", 3268, Security::Plain)
        );
        assert!(!plain.encrypted());
        // StartTLS on ldaps:// is a mistake, not twice the security.
        assert!(Endpoint::of(&DirectoryConfig {
            starttls: true,
            ..config("ldaps://dc1")
        })
        .is_err());
    }

    #[test]
    fn addresses_hold_a_server_only() {
        for bad in [
            "",
            "dc1.example.com",
            "https://dc1",
            "ldapi:///run/slapd.sock",
            "ldaps://user:pw@dc1",
            "ldaps://dc1/dc=example,dc=com",
            "ldaps://dc1?cn",
            "ldaps://",
        ] {
            assert!(Endpoint::of(&config(bad)).is_err(), "{bad}");
        }
        assert_eq!(
            Endpoint::of(&config("ldaps://[2001:db8::1]")).unwrap().host,
            "2001:db8::1"
        );
    }

    #[test]
    fn trust_is_a_ca_file_or_a_fingerprint() {
        let made = rcgen::generate_simple_self_signed(vec!["dc1.example.com".into()]).unwrap();
        let fingerprint = crate::camera_tls::fingerprint(made.cert.der());
        let pinned = DirectoryConfig {
            fingerprint: fingerprint.clone(),
            ..config("ldaps://dc1")
        };
        assert!(client_config(&pinned).is_ok());
        let both = DirectoryConfig {
            ca_file: "/etc/ssl/ca.pem".into(),
            ..pinned.clone()
        };
        assert!(check_trust(&both).unwrap_err().contains("not both"));
        let bad = DirectoryConfig {
            fingerprint: "AB:CD".into(),
            ..config("ldaps://dc1")
        };
        assert!(check_trust(&bad).unwrap_err().contains("SHA-256"));
        let path = std::env::temp_dir().join(format!("nw-dir-ca-{}.pem", uuid::Uuid::new_v4()));
        std::fs::write(&path, made.cert.pem()).unwrap();
        let with_ca = DirectoryConfig {
            ca_file: path.display().to_string(),
            ..config("ldaps://dc1")
        };
        assert!(client_config(&with_ca).is_ok());
        let missing = DirectoryConfig {
            ca_file: "/nonexistent/ca.pem".into(),
            ..config("ldaps://dc1")
        };
        assert!(client_config(&missing)
            .unwrap_err()
            .contains("CA certificate file"));
        assert!(
            client_config(&config("ldaps://dc1")).is_ok(),
            "public authorities"
        );
        let _ = std::fs::remove_file(path);
    }
}
