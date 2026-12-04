mod discord;
mod netease;
mod storage;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use clap::{Args, Parser, Subcommand};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::discord::{BotConfig, BotMode, run_bot};
use crate::netease::{LoginStatus, NeteaseClient, sanitize_music_u};
use crate::storage::crypto::LocalCipher;
use crate::storage::{AccountKey, AppStore, GitHubActionsStore, GitHubSecretsClient, LocalFileStore};

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "Unlock overseas NetEase Music with automatic expiry detection & Discord renewal (VPS + GitHub Actions)",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Default options used when invoking without a subcommand (same as `once`).
    #[command(flatten)]
    once: OnceArgs,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run a single check & unlock pass (ideal for GitHub Actions / cron).
    /// If MUSIC_U is missing or expired and DISCORD_BOT_TOKEN is set, temporarily brings
    /// the Discord bot online to renew credentials via one-tap mobile login or modal.
    Once(OnceArgs),

    /// Run as a persistent multi-server Discord bot + periodic scheduler (ideal for VPS / Docker).
    Daemon(DaemonArgs),
}

#[derive(Args, Debug, Clone)]
struct OnceArgs {
    /// Legacy single-account NetEase MUSIC_U cookie (or set env MUSIC_U)
    #[arg(long, env = "MUSIC_U")]
    music_u: Option<String>,

    /// Encrypted multi-server accounts JSON blob (for GitHub Actions secret NCM_ACCOUNTS_JSON)
    #[arg(long, env = "NCM_ACCOUNTS_JSON")]
    accounts_json: Option<String>,

    /// Discord Bot Token (optional; enables semi-auto Discord renewal when MUSIC_U expires)
    #[arg(long, env = "DISCORD_BOT_TOKEN")]
    discord_bot_token: Option<String>,

    /// Local storage directory (if set without GITHUB_REPOSITORY+GH_PAT, persists encrypted files locally)
    #[arg(long, env = "DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Dedicated passphrase for AES-256-GCM encryption (defaults to deriving from DISCORD_BOT_TOKEN)
    #[arg(long, env = "STORAGE_ENCRYPTION_KEY")]
    encryption_key: Option<String>,

    /// GitHub repository in 'owner/repo' format (auto-provided by GitHub Actions)
    #[arg(long, env = "GITHUB_REPOSITORY")]
    github_repository: Option<String>,

    /// GitHub Fine-grained PAT with 'Secrets: Read and write' permission on the repository
    #[arg(long, env = "GH_PAT")]
    gh_pat: Option<String>,

    /// Minutes to keep the Discord bot online waiting for renewal in `once` mode
    #[arg(long, env = "DISCORD_WAIT_MINUTES", default_value_t = 45)]
    wait_minutes: u64,

    /// Restrict Discord interactions strictly to the Discord Bot Application Owner
    #[arg(long, env = "DISCORD_OWNER_ONLY", default_value_t = false)]
    owner_only: bool,
}

#[derive(Args, Debug, Clone)]
struct DaemonArgs {
    /// Discord Bot Token (required in daemon mode)
    #[arg(long, env = "DISCORD_BOT_TOKEN")]
    discord_bot_token: String,

    /// Directory to store encrypted per-server/per-user JSON files
    #[arg(long, env = "DATA_DIR", default_value = "./data")]
    data_dir: PathBuf,

    /// Dedicated passphrase for AES-256-GCM local encryption (recommended; falls back to DISCORD_BOT_TOKEN)
    #[arg(long, env = "STORAGE_ENCRYPTION_KEY")]
    encryption_key: Option<String>,

    /// Interval in hours between scheduled unlock checks
    #[arg(long, env = "UNLOCK_INTERVAL_HOURS", default_value_t = 8)]
    interval_hours: u64,

    /// Restrict Discord interactions strictly to the Discord Bot Application Owner
    #[arg(long, env = "DISCORD_OWNER_ONLY", default_value_t = false)]
    owner_only: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    let cli = Cli::parse();

    match cli.command {
        Some(Commands::Daemon(args)) => run_daemon(args).await,
        Some(Commands::Once(args)) => run_once(args).await,
        None => run_once(cli.once).await,
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("netease_music_world_rs=info,serenity=warn")
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

fn build_local_cipher(
    encryption_key: Option<&str>,
    discord_token: Option<&str>,
) -> Result<LocalCipher> {
    if let Some(key) = encryption_key.map(str::trim).filter(|s| !s.is_empty()) {
        return LocalCipher::from_secret(key);
    }
    if let Some(token) = discord_token.map(str::trim).filter(|s| !s.is_empty()) {
        warn!(
            "STORAGE_ENCRYPTION_KEY is not set; deriving AES-256-GCM key from DISCORD_BOT_TOKEN. \
             Set a dedicated STORAGE_ENCRYPTION_KEY if you want to rotate your bot token without re-logging in."
        );
        return LocalCipher::from_secret(token);
    }
    Err(anyhow!(
        "STORAGE_ENCRYPTION_KEY or DISCORD_BOT_TOKEN is required for encrypted storage"
    ))
}

async fn run_daemon(args: DaemonArgs) -> Result<()> {
    let netease = NeteaseClient::new()?;
    let cipher = build_local_cipher(
        args.encryption_key.as_deref(),
        Some(args.discord_bot_token.as_str()),
    )?;
    let local_store = LocalFileStore::open(args.data_dir.clone(), cipher)?;
    let store = AppStore::Local(Arc::new(local_store));

    info!(
        data_dir = %args.data_dir.display(),
        interval_hours = args.interval_hours,
        owner_only = args.owner_only,
        "starting netease-music-world-rs in VPS daemon mode"
    );

    run_bot(
        netease,
        store,
        BotConfig {
            token: args.discord_bot_token,
            mode: BotMode::Daemon,
            interval_hours: args.interval_hours,
            wait_timeout_secs: 0,
            owner_only: args.owner_only,
            initial_expired_keys: vec![],
            initial_legacy_expired: false,
        },
    )
    .await?;

    Ok(())
}

async fn run_once(args: OnceArgs) -> Result<()> {
    let netease = NeteaseClient::new()?;
    let discord_token = args
        .discord_bot_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    // Pure minimal CLI path: no Discord bot configured, just verify & unlock a single MUSIC_U.
    if discord_token.is_none() {
        let raw = args
            .music_u
            .as_deref()
            .and_then(sanitize_music_u)
            .ok_or_else(|| anyhow!("Provide --music-u / env MUSIC_U (or configure DISCORD_BOT_TOKEN)"))?;

        return match netease.verify_and_unlock(&raw).await? {
            LoginStatus::Valid(info) => {
                info!(
                    netease_uid = info.user_id,
                    nickname = %info.nickname,
                    "MUSIC_U valid and overseas unlock succeeded"
                );
                Ok(())
            }
            LoginStatus::Invalid { reason } => Err(anyhow!("MUSIC_U expired or invalid: {reason}")),
        };
    }

    let discord_token = discord_token.unwrap();
    let cipher = build_local_cipher(args.encryption_key.as_deref(), Some(&discord_token))?;

    // Choose persistence backend for `once` mode:
    // 1. GitHub Actions Secret store if GITHUB_REPOSITORY + GH_PAT are set (or NCM_ACCOUNTS_JSON is used without data_dir)
    // 2. Local encrypted file store if `--data-dir` is explicitly given without GitHub PAT
    let store = if let (Some(repo), Some(pat)) = (
        args.github_repository
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        args.gh_pat
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        let gh_client = GitHubSecretsClient::new(repo.to_string(), pat.to_string())?;
        let actions_store = GitHubActionsStore::new(
            cipher,
            Some(gh_client),
            args.accounts_json.as_deref(),
            true,
        )?;
        AppStore::GitHubActions(Arc::new(actions_store))
    } else if let Some(data_dir) = args.data_dir.clone() {
        let local_store = LocalFileStore::open(data_dir, cipher)?;
        AppStore::Local(Arc::new(local_store))
    } else {
        warn!(
            "Neither (GITHUB_REPOSITORY + GH_PAT) nor --data-dir is configured; \
             renewals completed in Discord will not be persisted across runs."
        );
        let actions_store = GitHubActionsStore::new(
            cipher,
            None,
            args.accounts_json.as_deref(),
            false,
        )?;
        AppStore::GitHubActions(Arc::new(actions_store))
    };

    let stored_accounts = store.list_all().await?;
    let mut expired_keys: Vec<AccountKey> = Vec::new();
    let mut legacy_expired = false;

    if stored_accounts.is_empty() {
        // Check legacy single `MUSIC_U` env/CLI if provided.
        match args.music_u.as_deref().and_then(sanitize_music_u) {
            Some(cookie) => match netease.verify_and_unlock(&cookie).await {
                Ok(LoginStatus::Valid(info)) => {
                    info!(
                        netease_uid = info.user_id,
                        nickname = %info.nickname,
                        "legacy MUSIC_U is valid and overseas unlock succeeded"
                    );
                    return Ok(());
                }
                Ok(LoginStatus::Invalid { reason }) => {
                    warn!(%reason, "legacy MUSIC_U is expired/invalid; opening Discord renewal window");
                    legacy_expired = true;
                }
                Err(err) => {
                    return Err(err).context("failed to verify legacy MUSIC_U");
                }
            },
            None => {
                warn!("no MUSIC_U or stored accounts configured; opening Discord onboarding window");
                legacy_expired = true;
            }
        }
    } else {
        let mut had_transport_error = false;
        for mut rec in stored_accounts {
            let key = rec.key();
            match netease.verify_and_unlock(&rec.music_u).await {
                Ok(LoginStatus::Valid(info)) => {
                    info!(
                        key = %key.encode(),
                        netease_uid = info.user_id,
                        nickname = %info.nickname,
                        "account valid and overseas unlock succeeded"
                    );
                    rec.netease_uid = Some(info.user_id);
                    rec.netease_nickname = Some(info.nickname);
                    rec.last_unlock_at = Some(Utc::now());
                    rec.last_alert_at = None;
                    // For local store, update timestamp; for GitHub Actions avoid extra secret writes on normal runs.
                    if matches!(store, AppStore::Local(_)) {
                        let _ = store.upsert(&rec).await;
                    }
                }
                Ok(LoginStatus::Invalid { reason }) => {
                    warn!(key = %key.encode(), %reason, "account MUSIC_U expired");
                    expired_keys.push(key);
                }
                Err(err) => {
                    error!(key = %key.encode(), error = %err, "transient NetEase request error");
                    had_transport_error = true;
                }
            }
        }

        if expired_keys.is_empty() {
            if had_transport_error {
                return Err(anyhow!("one or more NetEase checks failed due to network errors"));
            }
            info!("all stored accounts verified and unlocked cleanly");
            return Ok(());
        }
    }

    info!(
        expired_count = expired_keys.len(),
        legacy_expired,
        wait_minutes = args.wait_minutes,
        "starting temporary Discord bot session for renewal"
    );

    let all_resolved = run_bot(
        netease,
        store,
        BotConfig {
            token: discord_token,
            mode: BotMode::ActionsWait,
            interval_hours: 8,
            wait_timeout_secs: args.wait_minutes.saturating_mul(60),
            owner_only: args.owner_only,
            initial_expired_keys: expired_keys,
            initial_legacy_expired: legacy_expired,
        },
    )
    .await?;

    if all_resolved {
        info!("all expired MUSIC_U credentials were renewed successfully");
        Ok(())
    } else {
        Err(anyhow!(
            "renewal wait window ({} min) expired before all MUSIC_U accounts were updated",
            args.wait_minutes
        ))
    }
}
