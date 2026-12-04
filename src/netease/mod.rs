pub mod weapi;

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use qrcode::{Color, QrCode};
use reqwest::{Client, header};
use serde::Deserialize;
use serde_json::json;

const UNLOCK_TARGET_URL: &str = "https://music.163.com/song?id=22699066";
const ACCOUNT_GET_URL: &str = "https://music.163.com/weapi/w/nuser/account/get";
const QR_UNIKEY_URL: &str = "https://music.163.com/weapi/login/qrcode/unikey";
const QR_CHECK_URL: &str = "https://music.163.com/weapi/login/qrcode/client/login";
const SPOOFED_CHINA_IP: &str = "211.161.244.70";
const REQUEST_TIMEOUT_SECS: u64 = 15;

#[derive(Debug, Clone)]
pub struct AccountInfo {
    pub user_id: i64,
    pub nickname: String,
}

#[derive(Debug, Clone)]
pub enum LoginStatus {
    Valid(AccountInfo),
    Invalid { reason: String },
}

#[derive(Debug, Clone)]
pub struct QrLoginSession {
    pub unikey: String,
    pub login_url: String,
    pub qr_png: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum QrPollStatus {
    Expired,
    WaitingScan,
    WaitingConfirm { nickname: Option<String> },
    Authorized { music_u: String },
    Other { code: i64, message: String },
}

#[derive(Clone)]
pub struct NeteaseClient {
    client: Client,
}

impl NeteaseClient {
    pub fn new() -> Result<Self> {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            "X-Real-IP",
            header::HeaderValue::from_static(SPOOFED_CHINA_IP),
        );
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static(
                "text/html,application/xhtml+xml,application/xml;q=0.9,application/json,*/*;q=0.8",
            ),
        );
        headers.insert(
            header::ACCEPT_LANGUAGE,
            header::HeaderValue::from_static("zh-CN,zh;q=0.9,en;q=0.8"),
        );
        headers.insert(
            header::USER_AGENT,
            header::HeaderValue::from_static(
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36",
            ),
        );

        let client = Client::builder()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .default_headers(headers)
            .build()
            .context("failed to build NetEase HTTP client")?;

        Ok(Self { client })
    }

    /// Perform the spoofed-IP song page fetch that unlocks overseas access.
    pub async fn unlock(&self, music_u: &str) -> Result<()> {
        let cookie_value = format!("MUSIC_U={music_u};");
        let response = self
            .client
            .get(UNLOCK_TARGET_URL)
            .header(header::COOKIE, cookie_value)
            .header(header::REFERER, "https://music.163.com/")
            .send()
            .await
            .context("unlock request failed")?;

        if response.status() != reqwest::StatusCode::OK {
            return Err(anyhow!(
                "unexpected unlock response status: {}",
                response.status()
            ));
        }
        Ok(())
    }

    /// Verify whether `MUSIC_U` corresponds to an active logged-in NetEase account.
    /// Returns `Err` only on transport/HTTP failures so transient network issues are not
    /// misclassified as expired cookies.
    pub async fn check_login(&self, music_u: &str) -> Result<LoginStatus> {
        let payload = weapi::encrypt("{}")?;
        let cookie_value = format!("MUSIC_U={music_u}; os=pc;");

        let response = self
            .client
            .post(ACCOUNT_GET_URL)
            .header(header::COOKIE, cookie_value)
            .header(header::REFERER, "https://music.163.com/")
            .form(&[
                ("params", payload.params.as_str()),
                ("encSecKey", payload.enc_sec_key.as_str()),
            ])
            .send()
            .await
            .context("account check request failed")?;

        if !response.status().is_success() {
            return Err(anyhow!(
                "account check returned HTTP {}",
                response.status()
            ));
        }

        let body: AccountGetResponse = response
            .json()
            .await
            .context("failed to decode account check JSON")?;

        if body.code != 200 {
            return Ok(LoginStatus::Invalid {
                reason: format!("API code {}", body.code),
            });
        }

        match (body.account, body.profile) {
            (Some(account), Some(profile))
                if !account.anonimous_user.unwrap_or(false) && account.id > 0 =>
            {
                let nickname = profile
                    .nickname
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("uid:{}", account.id));
                Ok(LoginStatus::Valid(AccountInfo {
                    user_id: account.id,
                    nickname,
                }))
            }
            (Some(account), None)
                if !account.anonimous_user.unwrap_or(false) && account.id > 0 =>
            {
                Ok(LoginStatus::Valid(AccountInfo {
                    user_id: account.id,
                    nickname: format!("uid:{}", account.id),
                }))
            }
            _ => Ok(LoginStatus::Invalid {
                reason: "账号未登录或 MUSIC_U 已失效".to_string(),
            }),
        }
    }

    /// Check login validity first; if valid, execute the overseas unlock request.
    pub async fn verify_and_unlock(&self, music_u: &str) -> Result<LoginStatus> {
        let status = self.check_login(music_u).await?;
        if matches!(status, LoginStatus::Valid(_)) {
            self.unlock(music_u).await?;
        }
        Ok(status)
    }

    /// Request a fresh NetEase QR / deep-link login session.
    pub async fn create_qr_session(&self) -> Result<QrLoginSession> {
        let payload = weapi::encrypt(&json!({ "type": 1 }).to_string())?;
        let response = self
            .client
            .post(QR_UNIKEY_URL)
            .header(header::REFERER, "https://music.163.com/")
            .form(&[
                ("params", payload.params.as_str()),
                ("encSecKey", payload.enc_sec_key.as_str()),
            ])
            .send()
            .await
            .context("failed to request QR unikey")?;

        if !response.status().is_success() {
            return Err(anyhow!(
                "QR unikey endpoint returned HTTP {}",
                response.status()
            ));
        }

        let body: QrUnikeyResponse = response
            .json()
            .await
            .context("failed to parse QR unikey JSON")?;

        if body.code != 200 {
            return Err(anyhow!("QR unikey failed with code {}", body.code));
        }

        let unikey = body
            .unikey
            .filter(|k| !k.is_empty())
            .ok_or_else(|| anyhow!("QR unikey missing in response"))?;

        let login_url = format!("https://music.163.com/login?codekey={unikey}");
        let qr_png = render_qr_png(&login_url)?;

        Ok(QrLoginSession {
            unikey,
            login_url,
            qr_png,
        })
    }

    /// Poll NetEase for the current QR / mobile confirmation status.
    pub async fn poll_qr_status(&self, unikey: &str) -> Result<QrPollStatus> {
        let payload = weapi::encrypt(&json!({ "key": unikey, "type": 1 }).to_string())?;
        let response = self
            .client
            .post(QR_CHECK_URL)
            .header(header::REFERER, "https://music.163.com/")
            .form(&[
                ("params", payload.params.as_str()),
                ("encSecKey", payload.enc_sec_key.as_str()),
            ])
            .send()
            .await
            .context("failed to poll QR login status")?;

        if !response.status().is_success() {
            return Err(anyhow!(
                "QR status endpoint returned HTTP {}",
                response.status()
            ));
        }

        let extracted_music_u = extract_music_u_from_headers(response.headers());
        let body: QrCheckResponse = response
            .json()
            .await
            .context("failed to parse QR status JSON")?;

        match body.code {
            800 => Ok(QrPollStatus::Expired),
            801 => Ok(QrPollStatus::WaitingScan),
            802 => Ok(QrPollStatus::WaitingConfirm {
                nickname: body.nickname,
            }),
            803 => {
                let music_u = extracted_music_u.ok_or_else(|| {
                    anyhow!("QR authorization succeeded (803), but MUSIC_U cookie was missing")
                })?;
                Ok(QrPollStatus::Authorized { music_u })
            }
            code => Ok(QrPollStatus::Other {
                code,
                message: body.message.unwrap_or_default(),
            }),
        }
    }
}

/// Sanitize a raw user-provided `MUSIC_U` value (supports pasting `MUSIC_U=...;` or bare value).
pub fn sanitize_music_u(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if trimmed.is_empty() {
        return None;
    }

    // Check if the user pasted a full Cookie header containing `MUSIC_U=...`
    for part in trimmed.split(';') {
        let part = part.trim();
        if let Some(val) = part.strip_prefix("MUSIC_U=") {
            let val = val.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }

    // Otherwise treat the first segment before ';' as the bare cookie value.
    let first = trimmed.split(';').next()?.trim();
    if first.is_empty() || first.contains(char::is_whitespace) {
        return None;
    }
    Some(first.to_string())
}

pub fn extract_music_u_from_headers(headers: &header::HeaderMap) -> Option<String> {
    let mut found = None;
    for value in headers.get_all(header::SET_COOKIE) {
        if let Ok(cookie_str) = value.to_str() {
            if let Some(first_pair) = cookie_str.split(';').next() {
                if let Some(raw_val) = first_pair.trim().strip_prefix("MUSIC_U=") {
                    let val = raw_val.trim();
                    if !val.is_empty() {
                        found = Some(val.to_string());
                    }
                }
            }
        }
    }
    found
}

/// Render a crisp black-on-white PNG QR code with quiet zone.
pub fn render_qr_png(content: &str) -> Result<Vec<u8>> {
    let code = QrCode::new(content.as_bytes()).context("failed to encode QR code")?;
    let modules = code.width();
    let quiet_zone = 4usize;
    let scale = 8usize;
    let total_modules = modules + quiet_zone * 2;
    let img_size = total_modules * scale;

    let mut pixels = vec![255u8; img_size * img_size];

    for y in 0..modules {
        for x in 0..modules {
            if code[(x, y)] == Color::Dark {
                let start_x = (x + quiet_zone) * scale;
                let start_y = (y + quiet_zone) * scale;
                for dy in 0..scale {
                    let row_offset = (start_y + dy) * img_size;
                    for dx in 0..scale {
                        pixels[row_offset + start_x + dx] = 0u8;
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, img_size as u32, img_size as u32);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .context("failed to write PNG header")?;
        writer
            .write_image_data(&pixels)
            .context("failed to write PNG image data")?;
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
struct AccountGetResponse {
    code: i64,
    account: Option<AccountObj>,
    profile: Option<ProfileObj>,
}

#[derive(Debug, Deserialize)]
struct AccountObj {
    id: i64,
    #[serde(rename = "anonimousUser")]
    anonimous_user: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct ProfileObj {
    nickname: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QrUnikeyResponse {
    code: i64,
    unikey: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QrCheckResponse {
    code: i64,
    message: Option<String>,
    nickname: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_music_u_handles_common_inputs() {
        assert_eq!(sanitize_music_u("abc123").as_deref(), Some("abc123"));
        assert_eq!(
            sanitize_music_u("  MUSIC_U=abc123; __csrf=xyz  ").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            sanitize_music_u("os=pc; MUSIC_U=token_val; Path=/").as_deref(),
            Some("token_val")
        );
        assert_eq!(sanitize_music_u("   "), None);
    }

    #[test]
    fn extract_music_u_from_set_cookie_headers() {
        let mut headers = header::HeaderMap::new();
        headers.append(
            header::SET_COOKIE,
            header::HeaderValue::from_static("__csrf=deadbeef; Path=/"),
        );
        headers.append(
            header::SET_COOKIE,
            header::HeaderValue::from_static("MUSIC_U=secret_cookie_value; Max-Age=1296000; HttpOnly"),
        );
        assert_eq!(
            extract_music_u_from_headers(&headers).as_deref(),
            Some("secret_cookie_value")
        );
    }

    #[test]
    fn qr_png_renders_valid_png_signature() {
        let png_bytes = render_qr_png("https://music.163.com/login?codekey=test123")
            .expect("QR PNG should render");
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png_bytes.len() > 100);
    }
}
