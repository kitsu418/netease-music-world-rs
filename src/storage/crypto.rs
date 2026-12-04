use aes_gcm::aead::{Aead, KeyInit, OsRng, rand_core::RngCore};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use crypto_box::PublicKey;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

const HKDF_SALT: &[u8] = b"netease-music-world-rs/salt/v1";
const HKDF_INFO: &[u8] = b"netease-music-world-rs/aes-256-gcm/music_u/v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedBlob {
    pub version: u8,
    pub nonce: String,
    pub ciphertext: String,
}

#[derive(Clone)]
pub struct LocalCipher {
    key: [u8; 32],
}

impl LocalCipher {
    /// Derive a 256-bit AES-GCM key from an arbitrary passphrase/secret via HKDF-SHA256.
    pub fn from_secret(secret: &str) -> Result<Self> {
        if secret.trim().is_empty() {
            return Err(anyhow!("encryption key material cannot be empty"));
        }
        let hk = Hkdf::<Sha256>::new(Some(HKDF_SALT), secret.as_bytes());
        let mut key = [0u8; 32];
        hk.expand(HKDF_INFO, &mut key)
            .map_err(|_| anyhow!("HKDF key derivation failed"))?;
        Ok(Self { key })
    }

    pub fn encrypt(&self, plaintext: &str) -> Result<EncryptedBlob> {
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|_| anyhow!("failed to initialize AES-256-GCM cipher"))?;

        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let ciphertext = cipher
            .encrypt(nonce, plaintext.as_bytes())
            .map_err(|_| anyhow!("AES-256-GCM encryption failed"))?;

        Ok(EncryptedBlob {
            version: 1,
            nonce: BASE64.encode(nonce_bytes),
            ciphertext: BASE64.encode(ciphertext),
        })
    }

    pub fn decrypt(&self, blob: &EncryptedBlob) -> Result<String> {
        if blob.version != 1 {
            return Err(anyhow!(
                "unsupported encrypted blob version: {}",
                blob.version
            ));
        }
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|_| anyhow!("failed to initialize AES-256-GCM cipher"))?;

        let nonce_bytes = BASE64
            .decode(&blob.nonce)
            .context("invalid base64 nonce in encrypted storage")?;
        if nonce_bytes.len() != 12 {
            return Err(anyhow!("invalid AES-GCM nonce length"));
        }
        let ciphertext = BASE64
            .decode(&blob.ciphertext)
            .context("invalid base64 ciphertext in encrypted storage")?;

        let plaintext = cipher
            .decrypt(Nonce::from_slice(&nonce_bytes), ciphertext.as_ref())
            .map_err(|_| {
                anyhow!(
                    "failed to decrypt stored MUSIC_U (check STORAGE_ENCRYPTION_KEY or DISCORD_BOT_TOKEN)"
                )
            })?;

        String::from_utf8(plaintext).context("decrypted MUSIC_U is not valid UTF-8")
    }
}

/// Encrypt a secret value using GitHub Actions' libsodium sealed box format
/// (X25519 + Blake2b nonce + XSalsa20-Poly1305) and return base64 ciphertext.
pub fn seal_github_secret(public_key_b64: &str, plaintext: &str) -> Result<String> {
    let key_bytes = BASE64
        .decode(public_key_b64.trim())
        .context("failed to decode GitHub Actions public key")?;
    let key_arr: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| anyhow!("GitHub Actions public key must be 32 bytes"))?;

    let public_key = PublicKey::from(key_arr);
    let mut rng = crypto_box::aead::OsRng;
    let sealed = public_key
        .seal(&mut rng, plaintext.as_bytes())
        .map_err(|_| anyhow!("failed to seal GitHub Actions secret"))?;

    Ok(BASE64.encode(sealed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto_box::SecretKey;

    #[test]
    fn local_cipher_roundtrip_and_tamper_detection() {
        let cipher = LocalCipher::from_secret("my-strong-secret-key").unwrap();
        let blob = cipher.encrypt("MUSIC_U_SAMPLE_VALUE_12345").unwrap();

        // Plaintext must not appear in serialized blob.
        let serialized = serde_json::to_string(&blob).unwrap();
        assert!(!serialized.contains("MUSIC_U_SAMPLE_VALUE_12345"));

        // Decryption succeeds with the right key.
        let decrypted = cipher.decrypt(&blob).unwrap();
        assert_eq!(decrypted, "MUSIC_U_SAMPLE_VALUE_12345");

        // Decryption fails with a wrong key.
        let wrong_cipher = LocalCipher::from_secret("wrong-key").unwrap();
        assert!(wrong_cipher.decrypt(&blob).is_err());

        // Each encryption produces a unique random nonce.
        let blob2 = cipher.encrypt("MUSIC_U_SAMPLE_VALUE_12345").unwrap();
        assert_ne!(blob.nonce, blob2.nonce);
        assert_ne!(blob.ciphertext, blob2.ciphertext);
    }

    #[test]
    fn github_sealed_box_roundtrip() {
        let mut rng = crypto_box::aead::OsRng;
        let sk = SecretKey::generate(&mut rng);
        let pk_b64 = BASE64.encode(sk.public_key().as_bytes());

        let sealed_b64 = seal_github_secret(&pk_b64, "top-secret-cookie").unwrap();
        let sealed_bytes = BASE64.decode(sealed_b64).unwrap();
        let opened = sk.unseal(&sealed_bytes).unwrap();
        assert_eq!(String::from_utf8(opened).unwrap(), "top-secret-cookie");
    }
}
