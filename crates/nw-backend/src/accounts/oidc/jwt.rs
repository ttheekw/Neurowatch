//! ID tokens: compact JWS (RFC 7515) signatures checked against the
//! provider's JSON Web Key Set (RFC 7517), and the ID token's claims checked
//! as OpenID Connect Core §3.1.3.7 says.
//!
//! Signatures are checked with `ring`, the recorder's existing crypto: RSA
//! (`RS256`/`RS384`/`RS512`, `PS256`/`PS384`/`PS512`, 2048 to 8192 bits),
//! ECDSA (`ES256` on P-256, `ES384` on P-384) and `EdDSA` (Ed25519). An
//! unsigned token (`none`) or one signed with a shared secret (`HS*`) is
//! refused, as is any header naming extensions (`crit`): an ID token's
//! signature must come from the provider's published keys.

use base64::Engine as _;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use serde::Deserialize;
use serde_json::{Map, Value};

/// The longest ID token accepted.
pub const MAX_TOKEN: usize = 16 * 1024;
/// Clock difference allowed between this computer and the provider.
pub const LEEWAY_SECS: i64 = 120;
/// Keys read from one key set.
const MAX_KEYS: usize = 64;

fn unb64(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text.trim_end_matches('='))
        .ok()
}

/// A signing algorithm this recorder accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alg {
    Rs256,
    Rs384,
    Rs512,
    Ps256,
    Ps384,
    Ps512,
    Es256,
    Es384,
    EdDsa,
}

impl Alg {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "RS256" => Self::Rs256,
            "RS384" => Self::Rs384,
            "RS512" => Self::Rs512,
            "PS256" => Self::Ps256,
            "PS384" => Self::Ps384,
            "PS512" => Self::Ps512,
            "ES256" => Self::Es256,
            "ES384" => Self::Es384,
            "EdDSA" => Self::EdDsa,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Rs256 => "RS256",
            Self::Rs384 => "RS384",
            Self::Rs512 => "RS512",
            Self::Ps256 => "PS256",
            Self::Ps384 => "PS384",
            Self::Ps512 => "PS512",
            Self::Es256 => "ES256",
            Self::Es384 => "ES384",
            Self::EdDsa => "EdDSA",
        }
    }

    /// The key type (`kty`) that signs with it.
    fn key_type(self) -> &'static str {
        match self {
            Self::Rs256 | Self::Rs384 | Self::Rs512 | Self::Ps256 | Self::Ps384 | Self::Ps512 => {
                "RSA"
            }
            Self::Es256 | Self::Es384 => "EC",
            Self::EdDsa => "OKP",
        }
    }
}

/// One key of a JSON Web Key Set, as published.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Jwk {
    #[serde(default)]
    pub kty: String,
    #[serde(default)]
    pub kid: Option<String>,
    #[serde(default)]
    pub alg: Option<String>,
    #[serde(default, rename = "use")]
    pub use_: Option<String>,
    #[serde(default)]
    pub n: Option<String>,
    #[serde(default)]
    pub e: Option<String>,
    #[serde(default)]
    pub crv: Option<String>,
    #[serde(default)]
    pub x: Option<String>,
    #[serde(default)]
    pub y: Option<String>,
}

/// A provider's signing keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Jwks {
    pub keys: Vec<Jwk>,
}

/// The keys in a JWKS document (`{"keys": [...]}`). Keys of other kinds, or
/// for encryption, are left out.
pub fn parse_jwks(bytes: &[u8]) -> Result<Jwks, String> {
    #[derive(Deserialize)]
    struct Doc {
        keys: Vec<Value>,
    }
    let doc: Doc =
        serde_json::from_slice(bytes).map_err(|_| "the key set is not a JWKS document")?;
    let keys = doc
        .keys
        .into_iter()
        .filter_map(|key| serde_json::from_value::<Jwk>(key).ok())
        .filter(|key| matches!(key.kty.as_str(), "RSA" | "EC" | "OKP"))
        .filter(|key| key.use_.as_deref().is_none_or(|u| u == "sig"))
        .take(MAX_KEYS)
        .collect();
    Ok(Jwks { keys })
}

/// A compact JWS taken apart, its signature not yet checked.
#[derive(Debug, Clone)]
pub struct Jws {
    pub alg: Alg,
    pub kid: Option<String>,
    pub claims: Map<String, Value>,
    signing_input: String,
    signature: Vec<u8>,
}

/// `token` taken apart, or why it is not a signed token this recorder can
/// check.
pub fn decode(token: &str) -> Result<Jws, String> {
    if token.len() > MAX_TOKEN {
        return Err("the token is too long".into());
    }
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("the token is not a signed JWT".into());
    };
    let header: Map<String, Value> = unb64(header)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or("the token's header is not readable")?;
    if header.contains_key("crit") {
        return Err("the token needs extensions this recorder does not know".into());
    }
    let alg_name = header.get("alg").and_then(Value::as_str).unwrap_or("none");
    let alg = Alg::parse(alg_name)
        .ok_or_else(|| format!("tokens signed with '{alg_name}' are not accepted"))?;
    let kid = header.get("kid").and_then(Value::as_str).map(str::to_owned);
    let claims: Map<String, Value> = unb64(payload)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or("the token's claims are not readable")?;
    let signature = unb64(signature).ok_or("the token's signature is not readable")?;
    let signing_input = token
        .rsplit_once('.')
        .map(|(input, _)| input.to_owned())
        .unwrap_or_default();
    Ok(Jws {
        alg,
        kid,
        claims,
        signing_input,
        signature,
    })
}

/// Why a signature was not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyError {
    /// No key in the set fits the token (a new key the provider just
    /// started using: read the set again).
    NoKey,
    /// A key fits, and the signature is wrong.
    BadSignature,
}

fn strip_zeros(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
    bytes.get(start..).unwrap_or_default()
}

fn verify_with(alg: Alg, key: &Jwk, message: &[u8], sig: &[u8]) -> Option<bool> {
    let field = |value: &Option<String>| value.as_deref().and_then(unb64);
    match alg.key_type() {
        "RSA" => {
            let (n, e) = (field(&key.n)?, field(&key.e)?);
            let params: &signature::RsaParameters = match alg {
                Alg::Rs256 => &signature::RSA_PKCS1_2048_8192_SHA256,
                Alg::Rs384 => &signature::RSA_PKCS1_2048_8192_SHA384,
                Alg::Rs512 => &signature::RSA_PKCS1_2048_8192_SHA512,
                Alg::Ps256 => &signature::RSA_PSS_2048_8192_SHA256,
                Alg::Ps384 => &signature::RSA_PSS_2048_8192_SHA384,
                _ => &signature::RSA_PSS_2048_8192_SHA512,
            };
            let components = RsaPublicKeyComponents {
                n: strip_zeros(&n),
                e: strip_zeros(&e),
            };
            Some(components.verify(params, message, sig).is_ok())
        }
        "EC" => {
            let (curve, size, algorithm): (&str, usize, &dyn signature::VerificationAlgorithm) =
                match alg {
                    Alg::Es256 => ("P-256", 32, &signature::ECDSA_P256_SHA256_FIXED),
                    _ => ("P-384", 48, &signature::ECDSA_P384_SHA384_FIXED),
                };
            if key.crv.as_deref() != Some(curve) {
                return None;
            }
            let (x, y) = (field(&key.x)?, field(&key.y)?);
            if x.len() != size || y.len() != size {
                return None;
            }
            let mut point = Vec::with_capacity(1 + 2 * size);
            point.push(0x04);
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            Some(
                UnparsedPublicKey::new(algorithm, &point)
                    .verify(message, sig)
                    .is_ok(),
            )
        }
        _ => {
            if key.crv.as_deref() != Some("Ed25519") {
                return None;
            }
            let x = field(&key.x)?;
            Some(
                UnparsedPublicKey::new(&signature::ED25519, &x)
                    .verify(message, sig)
                    .is_ok(),
            )
        }
    }
}

/// Whether `jws` is signed by a key of `keys`: the one its `kid` names, or
/// (without a `kid`) any key of the right type.
pub fn verify(jws: &Jws, keys: &Jwks) -> Result<(), VerifyError> {
    let fitting = keys.keys.iter().filter(|key| {
        key.kty == jws.alg.key_type()
            && key.alg.as_deref().is_none_or(|alg| alg == jws.alg.name())
            && match (&jws.kid, &key.kid) {
                (Some(wanted), Some(kid)) => wanted == kid,
                (Some(_), None) => false,
                (None, _) => true,
            }
    });
    let mut tried = false;
    for key in fitting {
        match verify_with(jws.alg, key, jws.signing_input.as_bytes(), &jws.signature) {
            Some(true) => return Ok(()),
            Some(false) => tried = true,
            // The key is malformed: as if it were not there.
            None => {}
        }
    }
    Err(if tried {
        VerifyError::BadSignature
    } else {
        VerifyError::NoKey
    })
}

/// What an ID token must say.
#[derive(Debug, Clone)]
pub struct Expect<'a> {
    /// The issuer exactly as the provider's discovery document gives it.
    pub issuer: &'a str,
    pub client_id: &'a str,
    /// The sign-in's nonce; none when the token comes from a refresh.
    pub nonce: Option<&'a str>,
    /// The subject it must be about (a refresh); none at sign-in.
    pub subject: Option<&'a str>,
    /// Seconds since 1970.
    pub now: i64,
}

fn number(claims: &Map<String, Value>, name: &str) -> Option<i64> {
    let value = claims.get(name)?;
    value
        .as_i64()
        .or_else(|| value.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
}

/// Constant-time comparison of two texts (the nonce).
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |diff, (x, y)| diff | (x ^ y))
            == 0
}

/// Why `claims` (of a token whose signature was checked) are not an ID
/// token for this sign-in, or `Ok`.
pub fn check_claims(claims: &Map<String, Value>, expect: &Expect<'_>) -> Result<(), String> {
    if claims.get("iss").and_then(Value::as_str) != Some(expect.issuer) {
        return Err("it was issued by another provider".into());
    }
    let audiences: Vec<&str> = match claims.get("aud") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !audiences.contains(&expect.client_id) {
        return Err("it is meant for another app (audience)".into());
    }
    let azp = claims.get("azp").and_then(Value::as_str);
    if azp.is_some_and(|azp| azp != expect.client_id) || (audiences.len() > 1 && azp.is_none()) {
        return Err("it was issued to another app (authorized party)".into());
    }
    let exp = number(claims, "exp").ok_or("it has no expiry")?;
    if expect.now > exp.saturating_add(LEEWAY_SECS) {
        return Err("it has expired".into());
    }
    let iat = number(claims, "iat").ok_or("it has no issue time")?;
    if iat > expect.now.saturating_add(LEEWAY_SECS) {
        return Err("it was issued in the future (check this computer's clock)".into());
    }
    if number(claims, "nbf").is_some_and(|nbf| nbf > expect.now.saturating_add(LEEWAY_SECS)) {
        return Err("it is not valid yet (check this computer's clock)".into());
    }
    let sub = claims.get("sub").and_then(Value::as_str).unwrap_or("");
    if sub.is_empty() {
        return Err("it names no subject".into());
    }
    if let Some(subject) = expect.subject {
        if sub != subject {
            return Err("it is about another user".into());
        }
    }
    if let Some(nonce) = expect.nonce {
        let given = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
        if !same(given, nonce) {
            return Err("it does not belong to this sign-in (nonce)".into());
        }
    }
    Ok(())
}

/// Signing for tests: real keys, real signatures.
#[cfg(test)]
pub mod testing {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, Ed25519KeyPair, KeyPair, RsaKeyPair};

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    /// A 2048-bit RSA key made for these tests only (`ring` cannot make RSA
    /// keys), as base64 PKCS #8 DER. It protects nothing.
    const TEST_RSA_PKCS8: &str = include_str!("test_rsa_key.b64");

    pub enum Signer {
        Rsa(RsaKeyPair),
        Ec(EcdsaKeyPair),
        Ed(Ed25519KeyPair),
    }

    /// A key that signs ID tokens, and its public JWK.
    pub struct TestKey {
        pub kid: String,
        pub alg: Alg,
        signer: Signer,
    }

    impl TestKey {
        pub fn rsa(kid: &str) -> Self {
            let der = base64::engine::general_purpose::STANDARD
                .decode(TEST_RSA_PKCS8.split_whitespace().collect::<String>())
                .unwrap();
            Self {
                kid: kid.into(),
                alg: Alg::Rs256,
                signer: Signer::Rsa(RsaKeyPair::from_pkcs8(&der).unwrap()),
            }
        }

        pub fn ps256(kid: &str) -> Self {
            Self {
                alg: Alg::Ps256,
                ..Self::rsa(kid)
            }
        }

        pub fn es256(kid: &str) -> Self {
            let rng = SystemRandom::new();
            let alg = &signature::ECDSA_P256_SHA256_FIXED_SIGNING;
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
            Self {
                kid: kid.into(),
                alg: Alg::Es256,
                signer: Signer::Ec(EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap()),
            }
        }

        pub fn ed25519(kid: &str) -> Self {
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
            Self {
                kid: kid.into(),
                alg: Alg::EdDsa,
                signer: Signer::Ed(Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()),
            }
        }

        pub fn jwk(&self) -> Value {
            match &self.signer {
                Signer::Rsa(pair) => {
                    let public = RsaPublicKeyComponents::<Vec<u8>>::from(pair.public());
                    serde_json::json!({"kty": "RSA", "kid": self.kid, "use": "sig",
                        "alg": self.alg.name(), "n": b64(&public.n), "e": b64(&public.e)})
                }
                Signer::Ec(pair) => {
                    let point = pair.public_key().as_ref();
                    serde_json::json!({"kty": "EC", "kid": self.kid, "crv": "P-256",
                        "x": b64(&point[1..33]), "y": b64(&point[33..65])})
                }
                Signer::Ed(pair) => serde_json::json!({"kty": "OKP", "kid": self.kid,
                    "crv": "Ed25519", "x": b64(pair.public_key().as_ref())}),
            }
        }

        /// `claims` signed as a compact JWS with this key.
        pub fn sign(&self, claims: &Value) -> String {
            self.sign_with_header(
                &serde_json::json!({"alg": self.alg.name(), "kid": self.kid, "typ": "JWT"}),
                claims,
            )
        }

        pub fn sign_with_header(&self, header: &Value, claims: &Value) -> String {
            let input = format!(
                "{}.{}",
                b64(header.to_string().as_bytes()),
                b64(claims.to_string().as_bytes())
            );
            let rng = SystemRandom::new();
            let signature = match &self.signer {
                Signer::Rsa(pair) => {
                    let mut out = vec![0u8; pair.public().modulus_len()];
                    let padding: &dyn signature::RsaEncoding = match self.alg {
                        Alg::Ps256 => &signature::RSA_PSS_SHA256,
                        _ => &signature::RSA_PKCS1_SHA256,
                    };
                    pair.sign(padding, &rng, input.as_bytes(), &mut out)
                        .unwrap();
                    out
                }
                Signer::Ec(pair) => pair.sign(&rng, input.as_bytes()).unwrap().as_ref().to_vec(),
                Signer::Ed(pair) => pair.sign(input.as_bytes()).as_ref().to_vec(),
            };
            format!("{input}.{}", b64(&signature))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::TestKey;
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;

    fn claims() -> Value {
        json!({
            "iss": "https://idp.example.com",
            "aud": "nw-app",
            "sub": "user-1",
            "exp": NOW + 300,
            "iat": NOW,
            "nonce": "n-123",
        })
    }

    fn expect() -> Expect<'static> {
        Expect {
            issuer: "https://idp.example.com",
            client_id: "nw-app",
            nonce: Some("n-123"),
            subject: None,
            now: NOW,
        }
    }

    fn set(keys: &[&TestKey]) -> Jwks {
        let doc = json!({"keys": keys.iter().map(|k| k.jwk()).collect::<Vec<_>>()});
        parse_jwks(doc.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn every_accepted_algorithm_verifies_with_its_published_key() {
        for key in [
            TestKey::rsa("r1"),
            TestKey::ps256("p1"),
            TestKey::es256("e1"),
            TestKey::ed25519("d1"),
        ] {
            let token = key.sign(&claims());
            let jws = decode(&token).unwrap();
            assert_eq!(jws.alg, key.alg);
            assert_eq!(verify(&jws, &set(&[&key])), Ok(()), "{}", key.alg.name());
            check_claims(&jws.claims, &expect()).unwrap();
        }
    }

    #[test]
    fn a_forged_or_tampered_token_is_refused() {
        let key = TestKey::rsa("r1");
        let other = TestKey::es256("r1");
        let token = key.sign(&claims());
        // Another key of the same kid: no fitting key (wrong type), so the
        // set is read again; a same-type impostor fails the signature.
        assert_eq!(
            verify(&decode(&token).unwrap(), &set(&[&other])),
            Err(VerifyError::NoKey)
        );
        let impostor = TestKey::es256("e1");
        let forged = impostor.sign(&claims());
        let genuine = TestKey::es256("e1");
        assert_eq!(
            verify(&decode(&forged).unwrap(), &set(&[&genuine])),
            Err(VerifyError::BadSignature)
        );
        // Claims changed after signing.
        let (head, rest) = token.split_once('.').unwrap();
        let (_, signature) = rest.split_once('.').unwrap();
        let mut changed = claims();
        changed["sub"] = json!("admin");
        let tampered = format!(
            "{head}.{}.{signature}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(changed.to_string())
        );
        assert_eq!(
            verify(&decode(&tampered).unwrap(), &set(&[&key])),
            Err(VerifyError::BadSignature)
        );
        // A key published for another algorithm is not used.
        let mut jwk = key.jwk();
        jwk["alg"] = json!("RS512");
        let doc = json!({"keys": [jwk]});
        let pinned = parse_jwks(doc.to_string().as_bytes()).unwrap();
        assert_eq!(
            verify(&decode(&token).unwrap(), &pinned),
            Err(VerifyError::NoKey)
        );
    }

    #[test]
    fn unsigned_and_shared_secret_tokens_are_refused() {
        let b64 =
            |v: &Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
        for header in [
            json!({"alg": "none"}),
            json!({"alg": "HS256"}),
            json!({}),
            json!({"alg": "RS256", "crit": ["exp"]}),
        ] {
            let token = format!("{}.{}.", b64(&header), b64(&claims()));
            assert!(decode(&token).is_err(), "{header}");
        }
        assert!(decode("not-a-token").is_err());
        assert!(decode(&"a".repeat(MAX_TOKEN + 1)).is_err());
    }

    #[test]
    fn claims_must_name_this_provider_app_time_and_sign_in() {
        let check = |change: &dyn Fn(&mut Value)| {
            let mut c = claims();
            change(&mut c);
            check_claims(c.as_object().unwrap(), &expect())
        };
        assert!(check(&|_| {}).is_ok());
        type Change = Box<dyn Fn(&mut Value)>;
        let refused: Vec<(&str, Change)> = vec![
            (
                "another provider",
                Box::new(|c| c["iss"] = json!("https://evil.example")),
            ),
            ("audience", Box::new(|c| c["aud"] = json!("other-app"))),
            (
                "authorized party",
                Box::new(|c| c["aud"] = json!(["nw-app", "other-app"])),
            ),
            (
                "authorized party",
                Box::new(|c| c["azp"] = json!("other-app")),
            ),
            (
                "expired",
                Box::new(|c| c["exp"] = json!(NOW - LEEWAY_SECS - 1)),
            ),
            (
                "no expiry",
                Box::new(|c| {
                    c.as_object_mut().unwrap().remove("exp");
                }),
            ),
            (
                "future",
                Box::new(|c| c["iat"] = json!(NOW + LEEWAY_SECS + 60)),
            ),
            ("not valid yet", Box::new(|c| c["nbf"] = json!(NOW + 3600))),
            ("nonce", Box::new(|c| c["nonce"] = json!("n-124"))),
            (
                "nonce",
                Box::new(|c| {
                    c.as_object_mut().unwrap().remove("nonce");
                }),
            ),
            ("subject", Box::new(|c| c["sub"] = json!(""))),
        ];
        for (says, change) in refused {
            let error = check(&*change).unwrap_err();
            assert!(error.contains(says), "{says}: {error}");
        }
        // Several audiences with this app as the authorized party: fine.
        assert!(check(&|c| {
            c["aud"] = json!(["nw-app", "api"]);
            c["azp"] = json!("nw-app");
        })
        .is_ok());
        // A refresh: no nonce, and the same subject.
        let refresh = Expect {
            nonce: None,
            subject: Some("user-2"),
            ..expect()
        };
        assert!(check_claims(claims().as_object().unwrap(), &refresh)
            .unwrap_err()
            .contains("another user"));
    }

    #[test]
    fn key_sets_keep_only_signing_keys() {
        let doc = json!({"keys": [
            {"kty": "RSA", "kid": "a", "n": "AQAB", "e": "AQAB"},
            {"kty": "RSA", "kid": "b", "use": "enc", "n": "AQAB", "e": "AQAB"},
            {"kty": "oct", "kid": "c", "k": "c2VjcmV0"},
            "garbage",
        ]});
        let set = parse_jwks(doc.to_string().as_bytes()).unwrap();
        assert_eq!(set.keys.len(), 1);
        assert_eq!(set.keys[0].kid.as_deref(), Some("a"));
        assert!(parse_jwks(b"[]").is_err());
    }
}
