use aes::Aes128;
use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use num_bigint::BigUint;
use rand::Rng;

type Aes128CbcEnc = cbc::Encryptor<Aes128>;

const PRESET_KEY: &[u8; 16] = b"0CoJUm6Qyw8W8jud";
const AES_IV: &[u8; 16] = b"0102030405060708";
const BASE62: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

const RSA_MODULUS: &str = "00e0b509f6259df8642dbc35662901477df22677ec152b5ff68ace615bb7b725\
152b3ab17a876aea8a5aa76d2e417629ec4ee341f56135fccf695280104e0312\
ecbda92557c93870114af6c9d05c4f7f0c3685b7a46bee255932575cce10b424\
d813cfe4875d3e82047b97ddef52741d546b8e289dc6935b3ece0462db0a22b8e7";
const RSA_EXPONENT: &str = "010001";

#[derive(Debug, Clone)]
pub struct WeapiPayload {
    pub params: String,
    pub enc_sec_key: String,
}

pub fn encrypt(plaintext: &str) -> Result<WeapiPayload> {
    let mut rng = rand::thread_rng();
    let mut secret_key = [0u8; 16];
    for byte in &mut secret_key {
        let idx = rng.gen_range(0..BASE62.len());
        *byte = BASE62[idx];
    }
    encrypt_with_key(plaintext, &secret_key)
}

pub fn encrypt_with_key(plaintext: &str, secret_key: &[u8; 16]) -> Result<WeapiPayload> {
    let first_enc = aes_128_cbc_encrypt(plaintext.as_bytes(), PRESET_KEY, AES_IV)?;
    let first_b64 = BASE64.encode(first_enc);

    let second_enc = aes_128_cbc_encrypt(first_b64.as_bytes(), secret_key, AES_IV)?;
    let params = BASE64.encode(second_enc);

    let enc_sec_key = rsa_encrypt_reversed(secret_key)?;

    Ok(WeapiPayload {
        params,
        enc_sec_key,
    })
}

fn aes_128_cbc_encrypt(data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Result<Vec<u8>> {
    let block_size = 16;
    let padded_len = data.len() + (block_size - (data.len() % block_size));
    let mut buf = vec![0u8; padded_len];
    buf[..data.len()].copy_from_slice(data);

    let encryptor = Aes128CbcEnc::new(key.into(), iv.into());
    let encrypted = encryptor
        .encrypt_padded_mut::<Pkcs7>(&mut buf, data.len())
        .map_err(|err| anyhow!("AES-128-CBC padding failed: {err}"))?;
    Ok(encrypted.to_vec())
}

fn rsa_encrypt_reversed(secret_key: &[u8; 16]) -> Result<String> {
    let reversed: Vec<u8> = secret_key.iter().rev().copied().collect();
    let message = BigUint::from_bytes_be(&reversed);
    let exponent = BigUint::parse_bytes(RSA_EXPONENT.as_bytes(), 16)
        .context("failed to parse RSA exponent")?;
    let modulus = BigUint::parse_bytes(RSA_MODULUS.as_bytes(), 16)
        .context("failed to parse RSA modulus")?;

    let cipher = message.modpow(&exponent, &modulus);
    Ok(format!("{cipher:0256x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_weapi_encryption_has_expected_format() {
        let key = *b"0123456789abcdef";
        let payload = encrypt_with_key(r#"{"type":1}"#, &key).expect("encrypt should succeed");

        assert!(!payload.params.is_empty());
        assert_eq!(payload.enc_sec_key.len(), 256);
        assert!(payload.enc_sec_key.chars().all(|c| c.is_ascii_hexdigit()));

        // Re-running with the same key must produce identical output.
        let payload2 = encrypt_with_key(r#"{"type":1}"#, &key).expect("encrypt should succeed");
        assert_eq!(payload.params, payload2.params);
        assert_eq!(payload.enc_sec_key, payload2.enc_sec_key);
    }
}
