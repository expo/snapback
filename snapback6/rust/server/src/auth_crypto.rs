//! Production cryptographic primitives for Snapback 6 auth and token custody:
//! - Real **ChaCha20-Poly1305 AEAD** token sealing (`seal_aead` / `unseal_aead`) with
//!   random 96-bit nonces and AAD bound to `(account_id, provider)`.
//! - Real **Apple Sign-In ES256 `.p8`** PKCS#8 client-secret JWT signing (`p256`).
//! - Real **OIDC JWKS `id_token` verification** supporting both **RS256** (`ring`) and
//!   **ES256** (`p256`), validating `iss`, `aud`, `exp`, and raw or SHA-256 hashed `nonce`.
//!
//! `#![forbid(unsafe_code)]`.

// @ref LLP 5000.003#d2-transactional-identity-doors-in-the-server--first-party-oauth-front-door-module — real AEAD token sealing, Apple ES256 .p8 signing, and RS256/ES256 JWKS verification
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use p256::EncodedPoint;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature as P256Signature, SigningKey, VerifyingKey};
use p256::pkcs8::DecodePrivateKey;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde::{Deserialize, Serialize};
use snapback6_wire::{hex_encode, sha256};

/// Load a 32-byte secret key from `path`, or generate a fresh CSPRNG key and persist it
/// with owner-only permissions (`0600` on Unix).
pub fn load_or_create_key(path: &Path) -> Result<[u8; 32], String> {
    if path.exists() {
        let bytes = fs::read(path).map_err(|e| format!("read key {}: {e}", path.display()))?;
        let trimmed = String::from_utf8_lossy(&bytes);
        if let Some(decoded) = snapback6_wire::hex_decode(trimmed.trim())
            && decoded.len() == 32
        {
            let mut key = [0u8; 32];
            key.copy_from_slice(&decoded);
            return Ok(key);
        }
        if bytes.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }
        return Err(format!("invalid key length in {}", path.display()));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|e| format!("csprng failed: {e}"))?;
    fs::write(path, hex_encode(&key)).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

/// Seal a sensitive OAuth refresh token using ChaCha20-Poly1305 AEAD with a fresh random
/// 96-bit nonce and AAD bound to `"{account_id}:{provider}"`.
pub fn seal_aead(
    sealing_key: &[u8; 32],
    account_id: &str,
    provider: &str,
    plaintext: &str,
) -> Result<String, String> {
    let mut nonce_bytes = [0u8; 12];
    getrandom::fill(&mut nonce_bytes).map_err(|e| format!("csprng nonce failed: {e}"))?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(sealing_key));
    let aad = format!("{account_id}:{provider}");
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: plaintext.as_bytes(),
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| "AEAD encrypt failed".to_string())?;
    let mut packed = Vec::with_capacity(12 + ciphertext.len());
    packed.extend_from_slice(&nonce_bytes);
    packed.extend_from_slice(&ciphertext);
    Ok(format!("v2:{}", URL_SAFE_NO_PAD.encode(packed)))
}

/// Unseal a ChaCha20-Poly1305 AEAD sealed refresh token, verifying AAD `(account_id, provider)`.
pub fn unseal_aead(
    sealing_key: &[u8; 32],
    account_id: &str,
    provider: &str,
    sealed: &str,
) -> Result<String, String> {
    let encoded = sealed
        .strip_prefix("v2:")
        .ok_or_else(|| "unsupported sealed token format (expected v2:)".to_string())?;
    let packed = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|e| format!("base64 decode failed: {e}"))?;
    if packed.len() < 12 + 16 {
        return Err("truncated AEAD ciphertext".into());
    }
    let (nonce_bytes, ciphertext) = packed.split_at(12);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(sealing_key));
    let aad = format!("{account_id}:{provider}");
    let plain = cipher
        .decrypt(
            Nonce::from_slice(nonce_bytes),
            Payload {
                msg: ciphertext,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| "AEAD authentication failed (wrong key, tampered token, or AAD mismatch)".to_string())?;
    String::from_utf8(plain).map_err(|_| "unsealed token is not valid UTF-8".into())
}

/// Real Apple Sign-In ES256 client-secret signer backed by a PKCS#8 P-256 `.p8` key.
#[derive(Clone)]
pub struct AppleP8Signer {
    pub key_id: String,
    pub team_id: String,
    pub client_id: String,
    signing_key: SigningKey,
}

impl AppleP8Signer {
    pub fn from_pkcs8_pem(
        key_id: impl Into<String>,
        team_id: impl Into<String>,
        client_id: impl Into<String>,
        pem: &str,
    ) -> Result<Self, String> {
        let signing_key = SigningKey::from_pkcs8_pem(pem)
            .map_err(|e| format!("invalid Apple .p8 PKCS#8 P-256 private key: {e}"))?;
        Ok(Self {
            key_id: key_id.into(),
            team_id: team_id.into(),
            client_id: client_id.into(),
            signing_key,
        })
    }

    pub fn from_signing_key(
        key_id: impl Into<String>,
        team_id: impl Into<String>,
        client_id: impl Into<String>,
        signing_key: SigningKey,
    ) -> Self {
        Self {
            key_id: key_id.into(),
            team_id: team_id.into(),
            client_id: client_id.into(),
            signing_key,
        }
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        *self.signing_key.verifying_key()
    }

    /// Mint a standard Apple Sign-In ES256 `client_secret` JWT valid for `ttl_secs`
    /// (Apple caps client_secret lifetime at 6 months; 300s is recommended per call).
    pub fn sign_client_secret(&self, now_secs: i64, ttl_secs: i64) -> String {
        let payload = serde_json::json!({
            "iss": self.team_id,
            "iat": now_secs,
            "exp": now_secs + ttl_secs.clamp(60, 15_552_000),
            "aud": "https://appleid.apple.com",
            "sub": self.client_id,
        });
        self.sign_es256_jwt(&payload)
    }

    /// Sign an arbitrary JSON claims object as an RFC 7515 ES256 JWS using this P-256 key.
    pub fn sign_es256_jwt(&self, payload: &serde_json::Value) -> String {
        let header = serde_json::json!({
            "alg": "ES256",
            "kid": self.key_id,
        });
        let h_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
        let p_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
        let signing_input = format!("{h_b64}.{p_b64}");
        let sig: P256Signature = self.signing_key.sign(signing_input.as_bytes());
        // RFC 7515 ES256 uses fixed 64-byte IEEE P1363 (r || s) encoding.
        let s_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
        format!("{signing_input}.{s_b64}")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JwkKey {
    pub kty: String,
    #[serde(default)]
    pub kid: Option<String>,
    #[serde(default)]
    pub alg: Option<String>,
    // RSA (RS256)
    #[serde(default)]
    pub n: Option<String>,
    #[serde(default)]
    pub e: Option<String>,
    // EC P-256 (ES256)
    #[serde(default)]
    pub crv: Option<String>,
    #[serde(default)]
    pub x: Option<String>,
    #[serde(default)]
    pub y: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct JwksKeySet {
    pub keys: Vec<JwkKey>,
}

impl JwksKeySet {
    /// Build an ES256 JWK entry from a P-256 `VerifyingKey` (useful for tests and local fixtures).
    pub fn from_p256_key(kid: impl Into<String>, key: &VerifyingKey) -> Self {
        let point = key.to_encoded_point(false);
        let x = URL_SAFE_NO_PAD.encode(point.x().expect("affine x"));
        let y = URL_SAFE_NO_PAD.encode(point.y().expect("affine y"));
        Self {
            keys: vec![JwkKey {
                kty: "EC".into(),
                kid: Some(kid.into()),
                alg: Some("ES256".into()),
                n: None,
                e: None,
                crv: Some("P-256".into()),
                x: Some(x),
                y: Some(y),
            }],
        }
    }

    pub fn from_rsa_components(kid: impl Into<String>, n_bytes: &[u8], e_bytes: &[u8]) -> Self {
        Self {
            keys: vec![JwkKey {
                kty: "RSA".into(),
                kid: Some(kid.into()),
                alg: Some("RS256".into()),
                n: Some(URL_SAFE_NO_PAD.encode(n_bytes)),
                e: Some(URL_SAFE_NO_PAD.encode(e_bytes)),
                crv: None,
                x: None,
                y: None,
            }],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedIdToken {
    pub subject: String,
    pub issuer: String,
    pub audience: String,
    pub email: Option<String>,
    pub nonce: Option<String>,
    pub exp: i64,
}

#[derive(Clone, Debug)]
pub struct ProviderOidcConfig {
    pub issuer: String,
    pub allowed_audiences: Vec<String>,
    pub jwks: JwksKeySet,
    /// Apple sends `hex(sha256(raw_nonce))` in the `id_token` `nonce` claim.
    pub accept_sha256_hashed_nonce: bool,
}

/// Real OIDC JWT verifier validating RS256 (`ring`) and ES256 (`p256`) signatures
/// plus `iss`, `aud`, `exp`, and `nonce`.
pub fn verify_oidc_jwt(
    jwt: &str,
    config: &ProviderOidcConfig,
    expected_raw_nonce: Option<&str>,
    now_secs: i64,
) -> Result<VerifiedIdToken, String> {
    let mut parts = jwt.split('.');
    let h_b64 = parts.next().ok_or("malformed JWT: missing header")?;
    let p_b64 = parts.next().ok_or("malformed JWT: missing payload")?;
    let s_b64 = parts.next().ok_or("malformed JWT: missing signature")?;
    if parts.next().is_some() {
        return Err("malformed JWT: extra segments".into());
    }

    let header_bytes = URL_SAFE_NO_PAD
        .decode(h_b64)
        .map_err(|e| format!("JWT header base64: {e}"))?;
    let header: serde_json::Value =
        serde_json::from_slice(&header_bytes).map_err(|e| format!("JWT header json: {e}"))?;
    let alg = header
        .get("alg")
        .and_then(|v| v.as_str())
        .ok_or("JWT missing alg")?;
    let kid = header.get("kid").and_then(|v| v.as_str());

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(s_b64)
        .map_err(|e| format!("JWT sig base64: {e}"))?;
    let signing_input = format!("{h_b64}.{p_b64}");

    let candidates: Vec<&JwkKey> = config
        .jwks
        .keys
        .iter()
        .filter(|k| match (kid, k.kid.as_deref()) {
            (Some(want), Some(have)) => want == have,
            (None, _) => true,
            (Some(_), None) => false,
        })
        .collect();
    if candidates.is_empty() {
        return Err(format!("no JWKS key matching kid={kid:?}"));
    }

    let mut verified_sig = false;
    for key in candidates {
        match (alg, key.kty.as_str()) {
            ("ES256", "EC") => {
                if key.crv.as_deref() != Some("P-256") {
                    continue;
                }
                let (Some(x_b64), Some(y_b64)) = (&key.x, &key.y) else {
                    continue;
                };
                let Ok(x) = URL_SAFE_NO_PAD.decode(x_b64) else {
                    continue;
                };
                let Ok(y) = URL_SAFE_NO_PAD.decode(y_b64) else {
                    continue;
                };
                let mut sec1 = Vec::with_capacity(1 + x.len() + y.len());
                sec1.push(0x04);
                sec1.extend_from_slice(&x);
                sec1.extend_from_slice(&y);
                let Ok(point) = EncodedPoint::from_bytes(&sec1) else {
                    continue;
                };
                let Ok(vk) = VerifyingKey::from_encoded_point(&point) else {
                    continue;
                };
                let Ok(sig) = P256Signature::from_slice(&sig_bytes) else {
                    continue;
                };
                if vk.verify(signing_input.as_bytes(), &sig).is_ok() {
                    verified_sig = true;
                    break;
                }
            }
            ("RS256", "RSA") => {
                let (Some(n_b64), Some(e_b64)) = (&key.n, &key.e) else {
                    continue;
                };
                let Ok(n) = URL_SAFE_NO_PAD.decode(n_b64) else {
                    continue;
                };
                let Ok(e) = URL_SAFE_NO_PAD.decode(e_b64) else {
                    continue;
                };
                let rsa = RsaPublicKeyComponents { n, e };
                if rsa
                    .verify(&RSA_PKCS1_2048_8192_SHA256, signing_input.as_bytes(), &sig_bytes)
                    .is_ok()
                {
                    verified_sig = true;
                    break;
                }
            }
            _ => continue,
        }
    }
    if !verified_sig {
        return Err(format!("JWT signature verification failed (alg={alg}, kid={kid:?})"));
    }

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(p_b64)
        .map_err(|e| format!("JWT payload base64: {e}"))?;
    let claims: serde_json::Value =
        serde_json::from_slice(&payload_bytes).map_err(|e| format!("JWT claims json: {e}"))?;

    let iss = claims
        .get("iss")
        .and_then(|v| v.as_str())
        .ok_or("JWT missing iss")?
        .to_owned();
    if iss != config.issuer {
        return Err(format!("JWT issuer mismatch: expected {}, got {iss}", config.issuer));
    }

    let aud = claims
        .get("aud")
        .and_then(|v| v.as_str())
        .ok_or("JWT missing aud")?
        .to_owned();
    if !config.allowed_audiences.iter().any(|a| a == &aud) {
        return Err(format!("JWT audience `{aud}` not allowed"));
    }

    let exp = claims
        .get("exp")
        .and_then(|v| v.as_i64())
        .ok_or("JWT missing exp")?;
    if now_secs >= exp {
        return Err(format!("JWT expired at {exp} (now={now_secs})"));
    }

    let sub = claims
        .get("sub")
        .and_then(|v| v.as_str())
        .ok_or("JWT missing sub")?
        .to_owned();
    let email = claims
        .get("email")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let token_nonce = claims
        .get("nonce")
        .and_then(|v| v.as_str())
        .map(str::to_owned);

    if let Some(expected_raw) = expected_raw_nonce {
        let Some(actual) = token_nonce.as_deref() else {
            return Err("JWT missing required nonce".into());
        };
        let raw_ok = actual == expected_raw;
        let hashed_ok = config.accept_sha256_hashed_nonce
            && actual.eq_ignore_ascii_case(&hex_encode(&sha256(expected_raw.as_bytes())));
        if !raw_ok && !hashed_ok {
            return Err("JWT nonce mismatch".into());
        }
    }

    Ok(VerifiedIdToken {
        subject: sub,
        issuer: iss,
        audience: aud,
        email,
        nonce: token_nonce,
        exp,
    })
}

/// Pluggable OAuth assertion verifier used by `HttpServerState`.
pub trait OAuthVerifier: Send + Sync {
    fn verify_id_token(
        &self,
        provider: &str,
        id_token: &str,
        expected_nonce: Option<&str>,
        now_secs: i64,
    ) -> Result<String, String>;
}

/// Production JWKS verifier supporting real Apple/Google RS256 & ES256 signed JWTs.
#[derive(Clone, Debug, Default)]
pub struct JwksOAuthVerifier {
    pub providers: BTreeMap<String, ProviderOidcConfig>,
}

impl OAuthVerifier for JwksOAuthVerifier {
    fn verify_id_token(
        &self,
        provider: &str,
        id_token: &str,
        expected_nonce: Option<&str>,
        now_secs: i64,
    ) -> Result<String, String> {
        let cfg = self
            .providers
            .get(provider)
            .ok_or_else(|| format!("unconfigured OAuth provider `{provider}`"))?;
        let verified = verify_oidc_jwt(id_token, cfg, expected_nonce, now_secs)?;
        Ok(verified.subject)
    }
}

/// Deterministic offline verifier for unit/integration tests that do not supply signed JWTs.
/// Accepts either `"sub:<subject>"` or verifies real JWTs if a JWKS config is installed.
#[derive(Clone, Debug, Default)]
pub struct DevOrJwksOAuthVerifier {
    pub jwks: JwksOAuthVerifier,
    pub allow_dev_prefix: bool,
}

impl OAuthVerifier for DevOrJwksOAuthVerifier {
    fn verify_id_token(
        &self,
        provider: &str,
        id_token: &str,
        expected_nonce: Option<&str>,
        now_secs: i64,
    ) -> Result<String, String> {
        if self.jwks.providers.contains_key(provider) {
            return self
                .jwks
                .verify_id_token(provider, id_token, expected_nonce, now_secs);
        }
        if self.allow_dev_prefix
            && let Some(sub) = id_token.strip_prefix("sub:")
            && !sub.is_empty()
        {
            return Ok(sub.to_owned());
        }
        Err(format!("invalid or unverified id_token for provider `{provider}`"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::pkcs8::EncodePrivateKey;

    #[test]
    fn chacha20poly1305_aead_binds_aad_and_detects_tampering() {
        let key = sha256(b"test-aead-sealing-key");
        let sealed = seal_aead(&key, "acct:1", "apple", "rt_super_secret").unwrap();
        assert!(sealed.starts_with("v2:"));
        assert_eq!(
            unseal_aead(&key, "acct:1", "apple", &sealed).unwrap(),
            "rt_super_secret"
        );
        // Wrong account AAD must fail!
        assert!(unseal_aead(&key, "acct:2", "apple", &sealed).is_err());
        // Wrong provider AAD must fail!
        assert!(unseal_aead(&key, "acct:1", "google", &sealed).is_err());
        // Wrong key must fail!
        let bad_key = sha256(b"other-key");
        assert!(unseal_aead(&bad_key, "acct:1", "apple", &sealed).is_err());
    }

    #[test]
    fn apple_p8_es256_client_secret_and_oidc_jwks_verification() {
        let mut raw_key = [0u8; 32];
        raw_key[31] = 7;
        let sk = SigningKey::from_bytes((&raw_key).into()).unwrap();
        let pem = sk
            .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
            .unwrap()
            .to_string();

        let signer =
            AppleP8Signer::from_pkcs8_pem("KEY123", "TEAM999", "com.wiggleroom.app", &pem).unwrap();
        let client_secret = signer.sign_client_secret(1_700_000_000, 300);

        // Verify the minted Apple ES256 client secret with our real JWKS verifier!
        let cfg = ProviderOidcConfig {
            issuer: "TEAM999".into(),
            allowed_audiences: vec!["https://appleid.apple.com".into()],
            jwks: JwksKeySet::from_p256_key("KEY123", &signer.verifying_key()),
            accept_sha256_hashed_nonce: true,
        };
        let verified = verify_oidc_jwt(&client_secret, &cfg, None, 1_700_000_100).unwrap();
        assert_eq!(verified.subject, "com.wiggleroom.app");
        assert_eq!(verified.issuer, "TEAM999");

        // Expired token must be refused!
        assert!(verify_oidc_jwt(&client_secret, &cfg, None, 1_700_000_400).is_err());

        // Sign an Apple-style id_token with SHA-256 hashed nonce and verify it!
        let raw_nonce = "nonce-random-42";
        let hashed_nonce = hex_encode(&sha256(raw_nonce.as_bytes()));
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"ES256","kid":"APPLE_JWKS_1"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&serde_json::json!({
                "iss": "https://appleid.apple.com",
                "aud": "com.wiggleroom.app",
                "sub": "001234.apple-user",
                "nonce": hashed_nonce,
                "exp": 1_700_000_900i64,
            }))
            .unwrap(),
        );
        let input = format!("{header}.{payload}");
        let sig: P256Signature = sk.sign(input.as_bytes());
        let id_token = format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()));

        let apple_cfg = ProviderOidcConfig {
            issuer: "https://appleid.apple.com".into(),
            allowed_audiences: vec!["com.wiggleroom.app".into()],
            jwks: JwksKeySet::from_p256_key("APPLE_JWKS_1", &signer.verifying_key()),
            accept_sha256_hashed_nonce: true,
        };
        let ok = verify_oidc_jwt(&id_token, &apple_cfg, Some(raw_nonce), 1_700_000_100).unwrap();
        assert_eq!(ok.subject, "001234.apple-user");
        // Wrong nonce MUST fail!
        assert!(verify_oidc_jwt(&id_token, &apple_cfg, Some("wrong-nonce"), 1_700_000_100).is_err());
    }
}
