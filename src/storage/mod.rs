pub mod crypto;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use reqwest::{Client, header};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::warn;

use self::crypto::{EncryptedBlob, LocalCipher, seal_github_secret};

pub const GITHUB_SECRET_MUSIC_U: &str = "MUSIC_U";
pub const GITHUB_SECRET_ACCOUNTS_JSON: &str = "NCM_ACCOUNTS_JSON";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Scope {
    Guild { guild_id: u64 },
    Dm,
}

impl Scope {
    pub fn short_label(&self) -> String {
        match self {
            Scope::Guild { guild_id } => format!("guild:{guild_id}"),
            Scope::Dm => "dm".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccountKey {
    pub scope: Scope,
    pub discord_user_id: u64,
}

impl AccountKey {
    pub fn new(scope: Scope, discord_user_id: u64) -> Self {
        Self {
            scope,
            discord_user_id,
        }
    }

    pub fn encode(&self) -> String {
        match self.scope {
            Scope::Guild { guild_id } => format!("g:{guild_id}:{}", self.discord_user_id),
            Scope::Dm => format!("d:{}", self.discord_user_id),
        }
    }

    pub fn decode(raw: &str) -> Option<Self> {
        let parts: Vec<&str> = raw.split(':').collect();
        match parts.as_slice() {
            ["g", guild_id, user_id] => Some(Self {
                scope: Scope::Guild {
                    guild_id: guild_id.parse().ok()?,
                },
                discord_user_id: user_id.parse().ok()?,
            }),
            ["d", user_id] => Some(Self {
                scope: Scope::Dm,
                discord_user_id: user_id.parse().ok()?,
            }),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct AccountRecord {
    pub scope: Scope,
    pub discord_user_id: u64,
    pub notify_channel_id: u64,
    pub music_u: String,
    pub netease_uid: Option<i64>,
    pub netease_nickname: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub last_unlock_at: Option<DateTime<Utc>>,
    pub last_alert_at: Option<DateTime<Utc>>,
}

impl AccountRecord {
    pub fn key(&self) -> AccountKey {
        AccountKey::new(self.scope.clone(), self.discord_user_id)
    }
}

impl fmt::Debug for AccountRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountRecord")
            .field("scope", &self.scope)
            .field("discord_user_id", &self.discord_user_id)
            .field("notify_channel_id", &self.notify_channel_id)
            .field("music_u", &"<redacted>")
            .field("netease_uid", &self.netease_uid)
            .field("netease_nickname", &self.netease_nickname)
            .field("updated_at", &self.updated_at)
            .field("last_unlock_at", &self.last_unlock_at)
            .field("last_alert_at", &self.last_alert_at)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAccount {
    version: u8,
    scope: Scope,
    discord_user_id: u64,
    notify_channel_id: u64,
    music_u_encrypted: EncryptedBlob,
    netease_uid: Option<i64>,
    netease_nickname: Option<String>,
    updated_at: DateTime<Utc>,
    last_unlock_at: Option<DateTime<Utc>>,
    last_alert_at: Option<DateTime<Utc>>,
}

impl StoredAccount {
    fn encrypt_from(record: &AccountRecord, cipher: &LocalCipher) -> Result<Self> {
        Ok(Self {
            version: 1,
            scope: record.scope.clone(),
            discord_user_id: record.discord_user_id,
            notify_channel_id: record.notify_channel_id,
            music_u_encrypted: cipher.encrypt(&record.music_u)?,
            netease_uid: record.netease_uid,
            netease_nickname: record.netease_nickname.clone(),
            updated_at: record.updated_at,
            last_unlock_at: record.last_unlock_at,
            last_alert_at: record.last_alert_at,
        })
    }

    fn decrypt_into(self, cipher: &LocalCipher) -> Result<AccountRecord> {
        let music_u = cipher.decrypt(&self.music_u_encrypted)?;
        Ok(AccountRecord {
            scope: self.scope,
            discord_user_id: self.discord_user_id,
            notify_channel_id: self.notify_channel_id,
            music_u,
            netease_uid: self.netease_uid,
            netease_nickname: self.netease_nickname,
            updated_at: self.updated_at,
            last_unlock_at: self.last_unlock_at,
            last_alert_at: self.last_alert_at,
        })
    }
}

/// Encrypted multi-server / multi-user storage on local filesystem (VPS mode).
pub struct LocalFileStore {
    data_dir: PathBuf,
    cipher: LocalCipher,
    greeted_guilds: RwLock<HashSet<u64>>,
    io_lock: RwLock<()>,
}

impl LocalFileStore {
    pub fn open(data_dir: PathBuf, cipher: LocalCipher) -> Result<Self> {
        ensure_dir_private(&data_dir)?;
        ensure_dir_private(&data_dir.join("guilds"))?;
        ensure_dir_private(&data_dir.join("dm"))?;

        let greeted_path = data_dir.join("greeted_guilds.json");
        let greeted: HashSet<u64> = if greeted_path.exists() {
            let content = fs::read_to_string(&greeted_path)
                .with_context(|| format!("failed to read {}", greeted_path.display()))?;
            serde_json::from_str(&content).unwrap_or_default()
        } else {
            HashSet::new()
        };

        Ok(Self {
            data_dir,
            cipher,
            greeted_guilds: RwLock::new(greeted),
            io_lock: RwLock::new(()),
        })
    }

    fn record_path(&self, key: &AccountKey) -> PathBuf {
        match key.scope {
            Scope::Guild { guild_id } => self
                .data_dir
                .join("guilds")
                .join(guild_id.to_string())
                .join(format!("{}.json", key.discord_user_id)),
            Scope::Dm => self
                .data_dir
                .join("dm")
                .join(format!("{}.json", key.discord_user_id)),
        }
    }

    pub async fn list_all(&self) -> Result<Vec<AccountRecord>> {
        let _guard = self.io_lock.read().await;
        let mut records = Vec::new();

        // Read guilds/<guild_id>/<user_id>.json
        let guilds_dir = self.data_dir.join("guilds");
        if guilds_dir.exists() {
            for guild_entry in fs::read_dir(&guilds_dir)? {
                let guild_entry = guild_entry?;
                let guild_path = guild_entry.path();
                if !guild_path.is_dir() {
                    continue;
                }
                for user_entry in fs::read_dir(&guild_path)? {
                    let user_entry = user_entry?;
                    let file_path = user_entry.path();
                    if file_path.extension().and_then(|e| e.to_str()) != Some("json") {
                        continue;
                    }
                    match self.read_record_file(&file_path) {
                        Ok(rec) => records.push(rec),
                        Err(err) => {
                            warn!(path = %file_path.display(), error = %err, "failed to load encrypted account file");
                        }
                    }
                }
            }
        }

        // Read dm/<user_id>.json
        let dm_dir = self.data_dir.join("dm");
        if dm_dir.exists() {
            for user_entry in fs::read_dir(&dm_dir)? {
                let user_entry = user_entry?;
                let file_path = user_entry.path();
                if file_path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                match self.read_record_file(&file_path) {
                    Ok(rec) => records.push(rec),
                    Err(err) => {
                        warn!(path = %file_path.display(), error = %err, "failed to load encrypted DM account file");
                    }
                }
            }
        }

        Ok(records)
    }

    pub async fn get(&self, key: &AccountKey) -> Result<Option<AccountRecord>> {
        let _guard = self.io_lock.read().await;
        let path = self.record_path(key);
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(self.read_record_file(&path)?))
    }

    pub async fn upsert(&self, record: &AccountRecord) -> Result<()> {
        let _guard = self.io_lock.write().await;
        let path = self.record_path(&record.key());
        if let Some(parent) = path.parent() {
            ensure_dir_private(parent)?;
        }
        let stored = StoredAccount::encrypt_from(record, &self.cipher)?;
        let json = serde_json::to_string_pretty(&stored)?;
        write_file_atomic_private(&path, json.as_bytes())
    }

    pub async fn delete(&self, key: &AccountKey) -> Result<bool> {
        let _guard = self.io_lock.write().await;
        let path = self.record_path(key);
        if !path.exists() {
            return Ok(false);
        }
        fs::remove_file(&path).with_context(|| format!("failed to remove {}", path.display()))?;
        // Best-effort cleanup of empty guild directory.
        if let Scope::Guild { .. } = key.scope {
            if let Some(parent) = path.parent() {
                let _ = fs::remove_dir(parent);
            }
        }
        Ok(true)
    }

    /// Mark a guild as greeted; returns `true` if this is the first time seeing it.
    pub async fn mark_guild_greeted(&self, guild_id: u64) -> Result<bool> {
        let mut greeted = self.greeted_guilds.write().await;
        if !greeted.insert(guild_id) {
            return Ok(false);
        }
        let path = self.data_dir.join("greeted_guilds.json");
        let json = serde_json::to_string_pretty(&*greeted)?;
        let _guard = self.io_lock.write().await;
        write_file_atomic_private(&path, json.as_bytes())?;
        Ok(true)
    }

    fn read_record_file(&self, path: &Path) -> Result<AccountRecord> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let stored: StoredAccount = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        stored.decrypt_into(&self.cipher)
    }
}

/// Client for updating GitHub Actions repository secrets via REST API + libsodium sealed box.
#[derive(Clone)]
pub struct GitHubSecretsClient {
    http: Client,
    repo: String,
    token: String,
}

impl GitHubSecretsClient {
    pub fn new(repo: String, token: String) -> Result<Self> {
        if !repo.contains('/') {
            return Err(anyhow!(
                "GITHUB_REPOSITORY must be in 'owner/repo' format, got: {repo}"
            ));
        }
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::USER_AGENT,
            header::HeaderValue::from_static("netease-music-world-rs"),
        );
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "X-GitHub-Api-Version",
            header::HeaderValue::from_static("2022-11-28"),
        );

        let http = Client::builder()
            .timeout(Duration::from_secs(15))
            .default_headers(headers)
            .build()
            .context("failed to build GitHub API HTTP client")?;

        Ok(Self { http, repo, token })
    }

    pub async fn put_secret(&self, secret_name: &str, plaintext_value: &str) -> Result<()> {
        let pk_url = format!(
            "https://api.github.com/repos/{}/actions/secrets/public-key",
            self.repo
        );
        let pk_resp = self
            .http
            .get(&pk_url)
            .bearer_auth(&self.token)
            .send()
            .await
            .context("failed to fetch GitHub Actions repository public key")?;

        if !pk_resp.status().is_success() {
            let status = pk_resp.status();
            let body = pk_resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "GitHub public-key API returned HTTP {status}: {body}"
            ));
        }

        let pk: GitHubPublicKey = pk_resp
            .json()
            .await
            .context("failed to parse GitHub public key response")?;

        let encrypted_value = seal_github_secret(&pk.key, plaintext_value)?;

        let put_url = format!(
            "https://api.github.com/repos/{}/actions/secrets/{}",
            self.repo, secret_name
        );
        let put_resp = self
            .http
            .put(&put_url)
            .bearer_auth(&self.token)
            .json(&serde_json::json!({
                "encrypted_value": encrypted_value,
                "key_id": pk.key_id,
            }))
            .send()
            .await
            .with_context(|| format!("failed to update GitHub secret {secret_name}"))?;

        if !put_resp.status().is_success() {
            let status = put_resp.status();
            let body = put_resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "GitHub update secret '{secret_name}' returned HTTP {status}: {body}"
            ));
        }

        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct GitHubPublicKey {
    key_id: String,
    key: String,
}

/// In-memory multi-account store backed by GitHub Actions Secrets (for `once` / Actions mode).
pub struct GitHubActionsStore {
    cipher: LocalCipher,
    github: Option<GitHubSecretsClient>,
    accounts: RwLock<HashMap<AccountKey, AccountRecord>>,
    greeted_guilds: RwLock<HashSet<u64>>,
    sync_legacy_music_u: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct ActionsStatePayload {
    version: u8,
    accounts: Vec<StoredAccount>,
}

impl GitHubActionsStore {
    pub fn new(
        cipher: LocalCipher,
        github: Option<GitHubSecretsClient>,
        initial_accounts_json: Option<&str>,
        sync_legacy_music_u: bool,
    ) -> Result<Self> {
        let mut map = HashMap::new();
        if let Some(raw) = initial_accounts_json.map(str::trim).filter(|s| !s.is_empty()) {
            let payload: ActionsStatePayload = serde_json::from_str(raw)
                .context("failed to parse NCM_ACCOUNTS_JSON secret")?;
            for stored in payload.accounts {
                match stored.decrypt_into(&cipher) {
                    Ok(rec) => {
                        map.insert(rec.key(), rec);
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to decrypt an account in NCM_ACCOUNTS_JSON");
                    }
                }
            }
        }

        Ok(Self {
            cipher,
            github,
            accounts: RwLock::new(map),
            greeted_guilds: RwLock::new(HashSet::new()),
            sync_legacy_music_u,
        })
    }

    pub async fn list_all(&self) -> Result<Vec<AccountRecord>> {
        let guard = self.accounts.read().await;
        Ok(guard.values().cloned().collect())
    }

    pub async fn get(&self, key: &AccountKey) -> Result<Option<AccountRecord>> {
        let guard = self.accounts.read().await;
        Ok(guard.get(key).cloned())
    }

    pub async fn upsert(&self, record: &AccountRecord) -> Result<()> {
        {
            let mut guard = self.accounts.write().await;
            guard.insert(record.key(), record.clone());
        }
        self.flush_to_github(Some(record)).await
    }

    pub async fn delete(&self, key: &AccountKey) -> Result<bool> {
        let removed = {
            let mut guard = self.accounts.write().await;
            guard.remove(key).is_some()
        };
        if removed {
            self.flush_to_github(None).await?;
        }
        Ok(removed)
    }

    pub async fn mark_guild_greeted(&self, guild_id: u64) -> Result<bool> {
        let mut guard = self.greeted_guilds.write().await;
        Ok(guard.insert(guild_id))
    }

    async fn flush_to_github(&self, latest_updated: Option<&AccountRecord>) -> Result<()> {
        let Some(gh) = &self.github else {
            return Ok(());
        };

        let stored_accounts = {
            let guard = self.accounts.read().await;
            let mut list = Vec::with_capacity(guard.len());
            for rec in guard.values() {
                list.push(StoredAccount::encrypt_from(rec, &self.cipher)?);
            }
            list
        };

        let payload = ActionsStatePayload {
            version: 1,
            accounts: stored_accounts,
        };
        let serialized = serde_json::to_string(&payload)?;
        gh.put_secret(GITHUB_SECRET_ACCOUNTS_JSON, &serialized)
            .await?;

        // Keep legacy `MUSIC_U` secret updated as well when in single-account or primary workflow mode.
        if self.sync_legacy_music_u {
            if let Some(rec) = latest_updated {
                gh.put_secret(GITHUB_SECRET_MUSIC_U, &rec.music_u).await?;
            }
        }
        Ok(())
    }
}

/// Unified thread-safe storage backend supporting both VPS (local encrypted files)
/// and GitHub Actions (encrypted GitHub Secrets).
#[derive(Clone)]
pub enum AppStore {
    Local(Arc<LocalFileStore>),
    GitHubActions(Arc<GitHubActionsStore>),
}

impl AppStore {
    pub async fn list_all(&self) -> Result<Vec<AccountRecord>> {
        match self {
            AppStore::Local(s) => s.list_all().await,
            AppStore::GitHubActions(s) => s.list_all().await,
        }
    }

    pub async fn get(&self, key: &AccountKey) -> Result<Option<AccountRecord>> {
        match self {
            AppStore::Local(s) => s.get(key).await,
            AppStore::GitHubActions(s) => s.get(key).await,
        }
    }

    pub async fn upsert(&self, record: &AccountRecord) -> Result<()> {
        match self {
            AppStore::Local(s) => s.upsert(record).await,
            AppStore::GitHubActions(s) => s.upsert(record).await,
        }
    }

    pub async fn delete(&self, key: &AccountKey) -> Result<bool> {
        match self {
            AppStore::Local(s) => s.delete(key).await,
            AppStore::GitHubActions(s) => s.delete(key).await,
        }
    }

    pub async fn mark_guild_greeted(&self, guild_id: u64) -> Result<bool> {
        match self {
            AppStore::Local(s) => s.mark_guild_greeted(guild_id).await,
            AppStore::GitHubActions(s) => s.mark_guild_greeted(guild_id).await,
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            AppStore::Local(_) => "本地加密存储 (AES-256-GCM)",
            AppStore::GitHubActions(_) => "GitHub Actions Secret (加密存储)",
        }
    }
}

fn ensure_dir_private(path: &Path) -> Result<()> {
    fs::create_dir_all(path)
        .with_context(|| format!("failed to create directory {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_file_atomic_private(path: &Path, data: &[u8]) -> Result<()> {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp"));

    fs::write(&tmp_path, data)
        .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod 0600 {}", tmp_path.display()))?;
    }

    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to rename temp file to {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn local_file_store_separates_servers_and_encrypts_music_u() {
        let dir = temp_dir("ncm_store_test");
        let cipher = LocalCipher::from_secret("unit-test-key").unwrap();
        let store = LocalFileStore::open(dir.clone(), cipher).unwrap();

        let rec_a = AccountRecord {
            scope: Scope::Guild { guild_id: 111 },
            discord_user_id: 1001,
            notify_channel_id: 2001,
            music_u: "cookie_server_a_secret".to_string(),
            netease_uid: Some(42),
            netease_nickname: Some("Alice".to_string()),
            updated_at: Utc::now(),
            last_unlock_at: None,
            last_alert_at: None,
        };
        let rec_b = AccountRecord {
            scope: Scope::Guild { guild_id: 222 },
            discord_user_id: 1001,
            notify_channel_id: 3001,
            music_u: "cookie_server_b_secret".to_string(),
            netease_uid: Some(99),
            netease_nickname: Some("AliceAlt".to_string()),
            updated_at: Utc::now(),
            last_unlock_at: None,
            last_alert_at: None,
        };
        let rec_dm = AccountRecord {
            scope: Scope::Dm,
            discord_user_id: 1002,
            notify_channel_id: 4001,
            music_u: "cookie_dm_secret".to_string(),
            netease_uid: Some(77),
            netease_nickname: Some("Bob".to_string()),
            updated_at: Utc::now(),
            last_unlock_at: None,
            last_alert_at: None,
        };

        store.upsert(&rec_a).await.unwrap();
        store.upsert(&rec_b).await.unwrap();
        store.upsert(&rec_dm).await.unwrap();

        // Check files exist in separate guild/dm paths and contain NO plaintext cookie.
        let path_a = dir.join("guilds/111/1001.json");
        let path_b = dir.join("guilds/222/1001.json");
        let path_dm = dir.join("dm/1002.json");
        assert!(path_a.exists());
        assert!(path_b.exists());
        assert!(path_dm.exists());

        let raw_a = fs::read_to_string(&path_a).unwrap();
        assert!(!raw_a.contains("cookie_server_a_secret"));

        // Verify readback & isolation.
        let loaded_a = store.get(&rec_a.key()).await.unwrap().unwrap();
        let loaded_b = store.get(&rec_b.key()).await.unwrap().unwrap();
        let loaded_dm = store.get(&rec_dm.key()).await.unwrap().unwrap();
        assert_eq!(loaded_a.music_u, "cookie_server_a_secret");
        assert_eq!(loaded_b.music_u, "cookie_server_b_secret");
        assert_eq!(loaded_dm.music_u, "cookie_dm_secret");
        assert_eq!(store.list_all().await.unwrap().len(), 3);

        // Delete one server record without affecting the other server.
        assert!(store.delete(&rec_a.key()).await.unwrap());
        assert!(store.get(&rec_a.key()).await.unwrap().is_none());
        assert!(store.get(&rec_b.key()).await.unwrap().is_some());
        assert_eq!(store.list_all().await.unwrap().len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_key_encode_decode_roundtrip() {
        let g = AccountKey::new(Scope::Guild { guild_id: 987654 }, 123456);
        assert_eq!(AccountKey::decode(&g.encode()), Some(g));

        let d = AccountKey::new(Scope::Dm, 555555);
        assert_eq!(AccountKey::decode(&d.encode()), Some(d));
    }
}
