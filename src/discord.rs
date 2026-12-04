use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use serenity::all::{
    ActionRowComponent, ButtonStyle, ChannelId, ChannelType, Command, ComponentInteraction,
    Context as SerenityContext, CreateActionRow, CreateAttachment, CreateButton, CreateCommand,
    CreateInputText, CreateInteractionResponse, CreateInteractionResponseMessage, CreateMessage,
    CreateModal, EditAttachments, EditInteractionResponse, EventHandler, GatewayIntents, Guild,
    GuildId, Http, InputTextStyle, Interaction, ModalInteraction, Permissions, Ready, UserId,
};
use serenity::async_trait;
use serenity::Client as SerenityClient;
use tokio::sync::{RwLock, watch};
use tracing::{error, info, warn};

use crate::netease::{AccountInfo, LoginStatus, NeteaseClient, QrPollStatus, sanitize_music_u};
use crate::storage::{AccountKey, AccountRecord, AppStore, Scope};

const BTN_QR_PREFIX: &str = "ncm_qr:";
const BTN_MODAL_PREFIX: &str = "ncm_modal:";
const MODAL_COOKIE_PREFIX: &str = "ncm_cookie_modal:";
const INPUT_MUSIC_U_ID: &str = "music_u_input";

const QR_POLL_INTERVAL_SECS: u64 = 3;
const QR_MAX_POLL_SECS: u64 = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotMode {
    /// Persistent VPS / Docker daemon serving multiple servers + scheduled checks.
    Daemon,
    /// Temporary online session for GitHub Actions (`once` mode) when cookies are missing/expired.
    ActionsWait,
}

pub struct BotConfig {
    pub token: String,
    pub mode: BotMode,
    pub interval_hours: u64,
    pub wait_timeout_secs: u64,
    pub owner_only: bool,
    pub initial_expired_keys: Vec<AccountKey>,
    pub initial_legacy_expired: bool,
}

struct SharedState {
    netease: NeteaseClient,
    store: AppStore,
    mode: BotMode,
    interval_hours: u64,
    wait_timeout_secs: u64,
    owner_only: bool,
    bot_owner_id: RwLock<Option<u64>>,
    pending_renewals: RwLock<HashSet<AccountKey>>,
    pending_legacy_renewal: AtomicBool,
    actions_initialized: AtomicBool,
    daemon_scheduler_started: AtomicBool,
    shutdown_tx: watch::Sender<bool>,
}

struct BotHandler {
    state: Arc<SharedState>,
}

/// Run the Discord bot in either `Daemon` (VPS) or `ActionsWait` (GitHub Actions) mode.
/// In `ActionsWait` mode, returns `Ok(true)` if all expired accounts were renewed,
/// or `Ok(false)` if the wait window timed out with unresolved renewals.
pub async fn run_bot(
    netease: NeteaseClient,
    store: AppStore,
    config: BotConfig,
) -> Result<bool> {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let pending_set: HashSet<AccountKey> = config.initial_expired_keys.into_iter().collect();
    let state = Arc::new(SharedState {
        netease,
        store,
        mode: config.mode,
        interval_hours: config.interval_hours.max(1),
        wait_timeout_secs: config.wait_timeout_secs.max(30),
        owner_only: config.owner_only,
        bot_owner_id: RwLock::new(None),
        pending_renewals: RwLock::new(pending_set),
        pending_legacy_renewal: AtomicBool::new(config.initial_legacy_expired),
        actions_initialized: AtomicBool::new(false),
        daemon_scheduler_started: AtomicBool::new(false),
        shutdown_tx,
    });

    // Non-privileged intents only: Slash commands, buttons, modals, guild discovery & DMs work
    // without enabling Message Content Intent in the Discord Developer Portal.
    let intents = GatewayIntents::GUILDS;

    let mut client = SerenityClient::builder(&config.token, intents)
        .event_handler(BotHandler {
            state: Arc::clone(&state),
        })
        .await
        .context("failed to build Discord client")?;

    let shard_manager = Arc::clone(&client.shard_manager);
    let state_for_shutdown = Arc::clone(&state);

    // Watch for either programmatic shutdown (Actions renewal complete / timeout) or Ctrl+C/SIGTERM.
    tokio::spawn(async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };

        #[cfg(unix)]
        let terminate = async {
            if let Ok(mut sigterm) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sigterm.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();

        let timeout_fut = async {
            if state_for_shutdown.mode == BotMode::ActionsWait {
                tokio::time::sleep(Duration::from_secs(state_for_shutdown.wait_timeout_secs)).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            _ = shutdown_rx.changed() => {
                info!("received graceful shutdown signal");
            }
            _ = timeout_fut => {
                warn!(
                    timeout_secs = state_for_shutdown.wait_timeout_secs,
                    "Actions wait window timed out before all accounts were renewed"
                );
            }
            _ = ctrl_c => {
                info!("received SIGINT, shutting down Discord bot");
            }
            _ = terminate => {
                info!("received SIGTERM, shutting down Discord bot");
            }
        }

        shard_manager.shutdown_all().await;
    });

    client
        .start()
        .await
        .context("Discord client exited with error")?;

    let all_resolved = state.pending_renewals.read().await.is_empty()
        && !state.pending_legacy_renewal.load(Ordering::SeqCst);
    Ok(all_resolved)
}

#[async_trait]
impl EventHandler for BotHandler {
    async fn ready(&self, ctx: SerenityContext, ready: Ready) {
        info!(
            bot_user = %ready.user.name,
            bot_id = ready.user.id.get(),
            guilds = ready.guilds.len(),
            mode = ?self.state.mode,
            "Discord bot connected"
        );

        // Automatically identify Bot Application Owner (zero manual OWNER_ID config needed!).
        match ctx.http.get_current_application_info().await {
            Ok(app) => {
                let owner_id = app
                    .owner
                    .map(|u| u.id.get())
                    .or_else(|| app.team.map(|t| t.owner_user_id.get()));
                if let Some(uid) = owner_id {
                    *self.state.bot_owner_id.write().await = Some(uid);
                    info!(owner_id = uid, "auto-detected Discord bot owner");
                }
            }
            Err(err) => {
                warn!(error = %err, "failed to query Discord application info");
            }
        }

        // Register global slash commands (works across all invited servers + DMs).
        if let Err(err) = register_global_commands(&ctx.http).await {
            error!(error = %err, "failed to register global slash commands");
        }

        match self.state.mode {
            BotMode::Daemon => {
                if !self
                    .state
                    .daemon_scheduler_started
                    .swap(true, Ordering::SeqCst)
                {
                    let http = Arc::clone(&ctx.http);
                    let state = Arc::clone(&self.state);
                    tokio::spawn(async move {
                        run_daemon_scheduler(http, state).await;
                    });
                }
            }
            BotMode::ActionsWait => {
                if !self.state.actions_initialized.swap(true, Ordering::SeqCst) {
                    let http = Arc::clone(&ctx.http);
                    let state = Arc::clone(&self.state);
                    let guild_ids: Vec<GuildId> = ready.guilds.iter().map(|g| g.id).collect();
                    tokio::spawn(async move {
                        if let Err(err) = send_actions_alerts(&http, &state, &guild_ids).await {
                            error!(error = %err, "failed to send Actions expiry alerts");
                        }
                    });
                }
            }
        }
    }

    async fn guild_create(&self, ctx: SerenityContext, guild: Guild, is_new: Option<bool>) {
        // Only send a one-time welcome message in Daemon mode when newly invited to a guild.
        if self.state.mode != BotMode::Daemon {
            return;
        }
        let guild_id = guild.id.get();
        let should_greet = match self.state.store.mark_guild_greeted(guild_id).await {
            Ok(first_time) => first_time && is_new != Some(false),
            Err(err) => {
                warn!(guild_id, error = %err, "failed to check greeted guild state");
                false
            }
        };

        if !should_greet {
            return;
        }

        if let Some(channel_id) = pick_writable_guild_channel(&ctx.http, &guild).await {
            let msg = CreateMessage::new()
                .content(
                    "👋 **网易云海外解锁助手已就绪！**\n\
                     • 每个服务器/私信的登录凭据均独立加密存储（AES-256-GCM），互不干扰。\n\
                     • 登录链接与二维码均为**仅本人可见**，手机点一下即可唤起网易云 App 确认登录。\n\n\
                     点击下方按钮或发送 `/login` 即可绑定你的网易云账号：",
                )
                .components(vec![build_action_buttons("new")]);

            if let Err(err) = channel_id.send_message(&ctx.http, msg).await {
                warn!(guild_id, channel_id = channel_id.get(), error = %err, "failed to send guild welcome message");
            }
        }
    }

    async fn interaction_create(&self, ctx: SerenityContext, interaction: Interaction) {
        match interaction {
            Interaction::Command(cmd) => {
                if let Err(err) = handle_slash_command(&ctx, &self.state, &cmd).await {
                    error!(command = %cmd.data.name, error = %err, "slash command failed");
                }
            }
            Interaction::Component(comp) => {
                if let Err(err) = handle_button_click(&ctx, &self.state, &comp).await {
                    error!(custom_id = %comp.data.custom_id, error = %err, "button interaction failed");
                }
            }
            Interaction::Modal(modal) => {
                if let Err(err) = handle_modal_submit(&ctx, &self.state, &modal).await {
                    error!(custom_id = %modal.data.custom_id, error = %err, "modal interaction failed");
                }
            }
            _ => {}
        }
    }
}

async fn register_global_commands(http: &Http) -> Result<()> {
    let commands = vec![
        CreateCommand::new("login")
            .description("生成手机一键跳转登录链接和二维码，绑定或更新你的网易云 MUSIC_U"),
        CreateCommand::new("set-cookie")
            .description("弹窗私密粘贴你的网易云 MUSIC_U（备用更新方式）"),
        CreateCommand::new("status")
            .description("查看你在当前服务器/私信绑定的网易云登录状态"),
        CreateCommand::new("unlock")
            .description("立即校验并执行一次网易云海外解锁"),
        CreateCommand::new("bind")
            .description("将你的失效提醒切换推送到当前频道（或当前私信）"),
        CreateCommand::new("logout")
            .description("删除你在当前服务器/私信保存的网易云凭据并停止定时任务"),
    ];

    Command::set_global_commands(http, commands)
        .await
        .context("Discord set_global_commands failed")?;
    Ok(())
}

fn scope_from_guild(guild_id: Option<GuildId>) -> Scope {
    match guild_id {
        Some(gid) => Scope::Guild {
            guild_id: gid.get(),
        },
        None => Scope::Dm,
    }
}

fn build_action_buttons(tag: &str) -> CreateActionRow {
    CreateActionRow::Buttons(vec![
        CreateButton::new(format!("{BTN_QR_PREFIX}{tag}"))
            .label("📱 获取一键登录链接 / 二维码")
            .style(ButtonStyle::Primary),
        CreateButton::new(format!("{BTN_MODAL_PREFIX}{tag}"))
            .label("🔑 手动填入 MUSIC_U")
            .style(ButtonStyle::Secondary),
    ])
}

async fn check_owner_policy(state: &SharedState, user_id: u64) -> bool {
    if !state.owner_only {
        return true;
    }
    match *state.bot_owner_id.read().await {
        Some(owner_id) => owner_id == user_id,
        None => true,
    }
}

async fn handle_slash_command(
    ctx: &SerenityContext,
    state: &Arc<SharedState>,
    cmd: &serenity::all::CommandInteraction,
) -> Result<()> {
    let user_id = cmd.user.id.get();
    if !check_owner_policy(state, user_id).await {
        reply_ephemeral_command(
            ctx,
            cmd,
            "⛔ 当前 Bot 已启用仅所有者模式（`DISCORD_OWNER_ONLY=true`）。",
        )
        .await?;
        return Ok(());
    }

    let scope = scope_from_guild(cmd.guild_id);
    let key = AccountKey::new(scope.clone(), user_id);
    let channel_id = cmd.channel_id.get();

    match cmd.data.name.as_str() {
        "login" => {
            cmd.defer_ephemeral(&ctx.http).await?;
            start_qr_login_flow(
                Arc::clone(&ctx.http),
                Arc::clone(state),
                cmd.token.clone(),
                scope,
                user_id,
                channel_id,
            )
            .await?;
        }
        "set-cookie" => {
            let modal = build_cookie_modal(&key.encode());
            cmd.create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                .await?;
        }
        "status" => {
            cmd.defer_ephemeral(&ctx.http).await?;
            match state.store.get(&key).await? {
                None => {
                    cmd.edit_response(
                        &ctx.http,
                        EditInteractionResponse::new().content(
                            "ℹ️ 你在当前服务器/私信还没有绑定网易云账号。\n使用 `/login` 即可手机一键登录绑定。",
                        ),
                    )
                    .await?;
                }
                Some(rec) => {
                    let check_summary = match state.netease.check_login(&rec.music_u).await {
                        Ok(LoginStatus::Valid(info)) => {
                            format!("✅ **有效**（网易云用户：**{}**，UID: `{}`）", info.nickname, info.user_id)
                        }
                        Ok(LoginStatus::Invalid { reason }) => {
                            format!("❌ **已失效**（{}），请运行 `/login` 更新", reason)
                        }
                        Err(err) => format!("⚠️ 检测时网络异常：{}", err),
                    };

                    let last_unlock = rec
                        .last_unlock_at
                        .map(|t| format!("<t:{}:R>", t.timestamp()))
                        .unwrap_or_else(|| "尚未记录".to_string());
                    let updated = format!("<t:{}:R>", rec.updated_at.timestamp());

                    let text = format!(
                        "📊 **当前账号状态（仅你可见）**\n\
                         • 登录态：{check_summary}\n\
                         • 作用域：`{}`\n\
                         • 失效提醒频道：<#{}>\n\
                         • 上次更新：{updated}\n\
                         • 上次解锁：{last_unlock}\n\
                         • 存储方式：{}",
                        rec.scope.short_label(),
                        rec.notify_channel_id,
                        state.store.backend_name()
                    );
                    cmd.edit_response(&ctx.http, EditInteractionResponse::new().content(text))
                        .await?;
                }
            }
        }
        "unlock" => {
            cmd.defer_ephemeral(&ctx.http).await?;
            match state.store.get(&key).await? {
                None => {
                    cmd.edit_response(
                        &ctx.http,
                        EditInteractionResponse::new().content(
                            "ℹ️ 你还没有绑定网易云账号，请先运行 `/login`。",
                        ),
                    )
                    .await?;
                }
                Some(mut rec) => match state.netease.verify_and_unlock(&rec.music_u).await {
                    Ok(LoginStatus::Valid(info)) => {
                        rec.netease_uid = Some(info.user_id);
                        rec.netease_nickname = Some(info.nickname.clone());
                        rec.last_unlock_at = Some(Utc::now());
                        rec.last_alert_at = None;
                        state.store.upsert(&rec).await?;
                        cmd.edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!(
                                "✅ 解锁请求执行成功！当前账号：**{}**（UID: `{}`）",
                                info.nickname, info.user_id
                            )),
                        )
                        .await?;
                    }
                    Ok(LoginStatus::Invalid { reason }) => {
                        cmd.edit_response(
                            &ctx.http,
                            EditInteractionResponse::new()
                                .content(format!(
                                    "⚠️ 检测到 `MUSIC_U` 已失效（{reason}），请点击下方按钮重新登录："
                                ))
                                .components(vec![build_action_buttons(&key.encode())]),
                        )
                        .await?;
                    }
                    Err(err) => {
                        cmd.edit_response(
                            &ctx.http,
                            EditInteractionResponse::new()
                                .content(format!("⚠️ 请求网易云时发生网络错误：{err}")),
                        )
                        .await?;
                    }
                },
            }
        }
        "bind" => {
            cmd.defer_ephemeral(&ctx.http).await?;
            match state.store.get(&key).await? {
                None => {
                    cmd.edit_response(
                        &ctx.http,
                        EditInteractionResponse::new().content(
                            "ℹ️ 你在当前服务器/私信还没有绑定网易云账号，请先使用 `/login`（登录时会自动记住当前频道）。",
                        ),
                    )
                    .await?;
                }
                Some(mut rec) => {
                    rec.notify_channel_id = channel_id;
                    state.store.upsert(&rec).await?;
                    cmd.edit_response(
                        &ctx.http,
                        EditInteractionResponse::new().content(format!(
                            "✅ 已将你的失效提醒切换到 <#{channel_id}>。"
                        )),
                    )
                    .await?;
                }
            }
        }
        "logout" => {
            cmd.defer_ephemeral(&ctx.http).await?;
            let removed = state.store.delete(&key).await?;
            let text = if removed {
                "🗑️ 已彻底删除你在当前服务器/私信的加密凭据，并停止后续定时解锁。"
            } else {
                "ℹ️ 当前服务器/私信下没有找到你的绑定记录。"
            };
            cmd.edit_response(&ctx.http, EditInteractionResponse::new().content(text))
                .await?;
        }
        _ => {}
    }

    Ok(())
}

async fn handle_button_click(
    ctx: &SerenityContext,
    state: &Arc<SharedState>,
    comp: &ComponentInteraction,
) -> Result<()> {
    let user_id = comp.user.id.get();
    if !check_owner_policy(state, user_id).await {
        reply_ephemeral_component(
            ctx,
            comp,
            "⛔ 当前 Bot 已启用仅所有者模式（`DISCORD_OWNER_ONLY=true`）。",
        )
        .await?;
        return Ok(());
    }

    let custom_id = comp.data.custom_id.as_str();
    let (is_qr, tag) = if let Some(t) = custom_id.strip_prefix(BTN_QR_PREFIX) {
        (true, t)
    } else if let Some(t) = custom_id.strip_prefix(BTN_MODAL_PREFIX) {
        (false, t)
    } else {
        return Ok(());
    };

    // If this button belongs to a specific user's expiry alert, enforce ownership!
    if let Some(target_key) = AccountKey::decode(tag) {
        if target_key.discord_user_id != user_id {
            reply_ephemeral_component(
                ctx,
                comp,
                "⛔ 这是其他用户的失效提醒。如果你想绑定或更新你自己的网易云账号，请直接发送 `/login`。",
            )
            .await?;
            return Ok(());
        }
    }

    let scope = scope_from_guild(comp.guild_id);
    let channel_id = comp.channel_id.get();

    if is_qr {
        comp.defer_ephemeral(&ctx.http).await?;
        start_qr_login_flow(
            Arc::clone(&ctx.http),
            Arc::clone(state),
            comp.token.clone(),
            scope,
            user_id,
            channel_id,
        )
        .await?;
    } else {
        let modal = build_cookie_modal(tag);
        comp.create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
            .await?;
    }

    Ok(())
}

async fn handle_modal_submit(
    ctx: &SerenityContext,
    state: &Arc<SharedState>,
    modal: &ModalInteraction,
) -> Result<()> {
    let user_id = modal.user.id.get();
    if !check_owner_policy(state, user_id).await {
        modal
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .ephemeral(true)
                        .content("⛔ 当前 Bot 已启用仅所有者模式。"),
                ),
            )
            .await?;
        return Ok(());
    }

    if !modal.data.custom_id.starts_with(MODAL_COOKIE_PREFIX) {
        return Ok(());
    }

    modal.defer_ephemeral(&ctx.http).await?;

    let raw_input = modal
        .data
        .components
        .iter()
        .flat_map(|row| &row.components)
        .find_map(|comp| match comp {
            ActionRowComponent::InputText(input) if input.custom_id == INPUT_MUSIC_U_ID => {
                input.value.clone()
            }
            _ => None,
        })
        .unwrap_or_default();

    let Some(music_u) = sanitize_music_u(&raw_input) else {
        modal
            .edit_response(
                &ctx.http,
                EditInteractionResponse::new()
                    .content("❌ 未能识别有效的 `MUSIC_U` 内容，请重新检查后提交。"),
            )
            .await?;
        return Ok(());
    };

    match state.netease.verify_and_unlock(&music_u).await {
        Ok(LoginStatus::Valid(info)) => {
            let scope = scope_from_guild(modal.guild_id);
            let channel_id = modal.channel_id.get();
            save_renewed_account(state, scope, user_id, channel_id, music_u, &info).await?;

            modal
                .edit_response(
                    &ctx.http,
                    EditInteractionResponse::new().content(format!(
                        "✅ **`MUSIC_U` 验证并保存成功！**\n\
                         • 网易云账号：**{}**（UID: `{}`）\n\
                         • 存储方式：{}\n\
                         • 已立即完成一次海外解锁。",
                        info.nickname,
                        info.user_id,
                        state.store.backend_name()
                    )),
                )
                .await?;

            maybe_finish_actions_mode(state).await;
        }
        Ok(LoginStatus::Invalid { reason }) => {
            modal
                .edit_response(
                    &ctx.http,
                    EditInteractionResponse::new().content(format!(
                        "❌ `MUSIC_U` 校验未通过：{reason}\n请确认 Cookie 未过期，或直接使用 `/login` 手机一键登录。"
                    )),
                )
                .await?;
        }
        Err(err) => {
            modal
                .edit_response(
                    &ctx.http,
                    EditInteractionResponse::new()
                        .content(format!("⚠️ 校验时请求网易云失败：{err}")),
                )
                .await?;
        }
    }

    Ok(())
}

/// Start a fresh NetEase QR / one-tap deep-link login session and poll until authorized or expired.
async fn start_qr_login_flow(
    http: Arc<Http>,
    state: Arc<SharedState>,
    interaction_token: String,
    scope: Scope,
    user_id: u64,
    channel_id: u64,
) -> Result<()> {
    let session = match state.netease.create_qr_session().await {
        Ok(s) => s,
        Err(err) => {
            let _ = http
                .edit_original_interaction_response(
                    &interaction_token,
                    &EditInteractionResponse::new()
                        .content(format!("❌ 向网易云申请登录链接失败：{err}")),
                    vec![],
                )
                .await;
            return Ok(());
        }
    };

    let attachment = CreateAttachment::bytes(session.qr_png.clone(), "netease_login_qr.png");
    let link_row = CreateActionRow::Buttons(vec![
        CreateButton::new_link(&session.login_url).label("🚀 一键跳转网易云确认登录"),
    ]);

    let initial_text = "📱 **网易云音乐授权登录（仅你可见）**\n\n\
        **手机快捷方式**：点击下方 **「🚀 一键跳转网易云确认登录」**，自动唤起网易云音乐 App 点确认即可。\n\
        **备用方式**：用网易云音乐 App 扫描下方二维码（单手机可长按保存后相册扫码）。\n\n\
        ⏳ 等待确认中（约 3 分钟内有效）...";

    let edit = EditInteractionResponse::new()
        .content(initial_text)
        .components(vec![link_row]);

    http.edit_original_interaction_response(&interaction_token, &edit, vec![attachment])
        .await
        .context("failed to send QR login message")?;

    // Spawn polling loop so gateway handler stays responsive for other servers/users.
    tokio::spawn(async move {
        let max_attempts = QR_MAX_POLL_SECS / QR_POLL_INTERVAL_SECS;
        let mut notified_confirm = false;

        for _ in 0..max_attempts {
            tokio::time::sleep(Duration::from_secs(QR_POLL_INTERVAL_SECS)).await;

            match state.netease.poll_qr_status(&session.unikey).await {
                Ok(QrPollStatus::WaitingScan) => {}
                Ok(QrPollStatus::WaitingConfirm { nickname }) => {
                    if !notified_confirm {
                        notified_confirm = true;
                        let who = nickname
                            .filter(|s| !s.trim().is_empty())
                            .map(|n| format!("（{n}）"))
                            .unwrap_or_default();
                        let _ = http
                            .edit_original_interaction_response(
                                &interaction_token,
                                &EditInteractionResponse::new().content(format!(
                                    "📲 已检测到扫码/跳转{who}，请在**网易云音乐 App**内点击「确认登录」..."
                                )),
                                vec![],
                            )
                            .await;
                    }
                }
                Ok(QrPollStatus::Expired) => {
                    let _ = http
                        .edit_original_interaction_response(
                            &interaction_token,
                            &EditInteractionResponse::new()
                                .content(
                                    "⏰ 本次登录链接与二维码已过期，请重新点击按钮或发送 `/login` 获取。",
                                )
                                .components(vec![])
                                .attachments(EditAttachments::new()),
                            vec![],
                        )
                        .await;
                    return;
                }
                Ok(QrPollStatus::Authorized { music_u }) => {
                    match state.netease.verify_and_unlock(&music_u).await {
                        Ok(LoginStatus::Valid(info)) => {
                            if let Err(err) = save_renewed_account(
                                &state,
                                scope,
                                user_id,
                                channel_id,
                                music_u,
                                &info,
                            )
                            .await
                            {
                                error!(error = %err, "failed to persist renewed MUSIC_U");
                                let _ = http
                                    .edit_original_interaction_response(
                                        &interaction_token,
                                        &EditInteractionResponse::new()
                                            .content(format!(
                                                "⚠️ 网易云已授权成功，但保存凭据失败：{err}\n请检查存储配置或 `GH_PAT` 权限。"
                                            ))
                                            .components(vec![])
                                            .attachments(EditAttachments::new()),
                                        vec![],
                                    )
                                    .await;
                                return;
                            }

                            let _ = http
                                .edit_original_interaction_response(
                                    &interaction_token,
                                    &EditInteractionResponse::new()
                                        .content(format!(
                                            "✅ **登录并解锁成功！**\n\
                                             • 网易云账号：**{}**（UID: `{}`）\n\
                                             • 存储方式：{}\n\
                                             • 后续失效提醒将发送至此频道/私信。",
                                            info.nickname,
                                            info.user_id,
                                            state.store.backend_name()
                                        ))
                                        .components(vec![])
                                        .attachments(EditAttachments::new()),
                                    vec![],
                                )
                                .await;

                            maybe_finish_actions_mode(&state).await;
                            return;
                        }
                        Ok(LoginStatus::Invalid { reason }) => {
                            let _ = http
                                .edit_original_interaction_response(
                                    &interaction_token,
                                    &EditInteractionResponse::new()
                                        .content(format!("⚠️ 获取新 Cookie 后校验异常：{reason}"))
                                        .components(vec![])
                                        .attachments(EditAttachments::new()),
                                    vec![],
                                )
                                .await;
                            return;
                        }
                        Err(err) => {
                            let _ = http
                                .edit_original_interaction_response(
                                    &interaction_token,
                                    &EditInteractionResponse::new()
                                        .content(format!("⚠️ 授权后验证/解锁时出错：{err}"))
                                        .components(vec![])
                                        .attachments(EditAttachments::new()),
                                    vec![],
                                )
                                .await;
                            return;
                        }
                    }
                }
                Ok(QrPollStatus::Other { code, message }) => {
                    warn!(code, message, "unexpected QR login poll status");
                }
                Err(err) => {
                    warn!(error = %err, "transient error while polling QR login status");
                }
            }
        }

        let _ = http
            .edit_original_interaction_response(
                &interaction_token,
                &EditInteractionResponse::new()
                    .content("⏰ 等待确认超时，请重新点击按钮或发送 `/login` 获取新的登录链接。")
                    .components(vec![])
                    .attachments(EditAttachments::new()),
                vec![],
            )
            .await;
    });

    Ok(())
}

async fn save_renewed_account(
    state: &SharedState,
    scope: Scope,
    user_id: u64,
    channel_id: u64,
    music_u: String,
    info: &AccountInfo,
) -> Result<()> {
    let now = Utc::now();
    let record = AccountRecord {
        scope: scope.clone(),
        discord_user_id: user_id,
        notify_channel_id: channel_id,
        music_u,
        netease_uid: Some(info.user_id),
        netease_nickname: Some(info.nickname.clone()),
        updated_at: now,
        last_unlock_at: Some(now),
        last_alert_at: None,
    };
    let key = record.key();

    state.store.upsert(&record).await?;

    state.pending_renewals.write().await.remove(&key);
    state.pending_legacy_renewal.store(false, Ordering::SeqCst);

    info!(
        scope = %scope.short_label(),
        discord_user_id = user_id,
        channel_id,
        netease_uid = info.user_id,
        "saved renewed encrypted MUSIC_U"
    );
    Ok(())
}

async fn maybe_finish_actions_mode(state: &SharedState) {
    if state.mode != BotMode::ActionsWait {
        return;
    }
    let all_done = state.pending_renewals.read().await.is_empty()
        && !state.pending_legacy_renewal.load(Ordering::SeqCst);
    if all_done {
        info!("all expired accounts renewed in Actions mode; triggering clean shutdown");
        let _ = state.shutdown_tx.send(true);
    }
}

/// Persistent VPS scheduler: iterates through all servers/DMs and runs verify+unlock periodically.
async fn run_daemon_scheduler(http: Arc<Http>, state: Arc<SharedState>) {
    // Brief initial delay so gateway finishes connecting cleanly.
    tokio::time::sleep(Duration::from_secs(5)).await;

    let interval = Duration::from_secs(state.interval_hours * 3600);
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        ticker.tick().await;
        info!("starting scheduled NetEase unlock check across all stored servers/users");

        let accounts = match state.store.list_all().await {
            Ok(list) => list,
            Err(err) => {
                error!(error = %err, "failed to load stored accounts for scheduled check");
                continue;
            }
        };

        if accounts.is_empty() {
            info!("no bound accounts yet; waiting for users to run /login in Discord");
            continue;
        }

        for mut rec in accounts {
            let key = rec.key();
            match state.netease.verify_and_unlock(&rec.music_u).await {
                Ok(LoginStatus::Valid(info)) => {
                    rec.netease_uid = Some(info.user_id);
                    rec.netease_nickname = Some(info.nickname);
                    rec.last_unlock_at = Some(Utc::now());
                    rec.last_alert_at = None;
                    if let Err(err) = state.store.upsert(&rec).await {
                        warn!(key = %key.encode(), error = %err, "failed to save last_unlock_at");
                    } else {
                        info!(key = %key.encode(), "verified and unlocked successfully");
                    }
                }
                Ok(LoginStatus::Invalid { reason }) => {
                    warn!(key = %key.encode(), %reason, "detected expired MUSIC_U");
                    if let Err(err) = send_account_expiry_alert(&http, &rec, &reason, None).await {
                        error!(key = %key.encode(), error = %err, "failed to push expiry alert to Discord");
                    } else {
                        rec.last_alert_at = Some(Utc::now());
                        let _ = state.store.upsert(&rec).await;
                    }
                }
                Err(err) => {
                    warn!(key = %key.encode(), error = %err, "transient error checking NetEase account (skipping alert)");
                }
            }
        }
    }
}

/// Send expiry alerts on startup in GitHub Actions (`once`) mode.
async fn send_actions_alerts(
    http: &Http,
    state: &SharedState,
    ready_guilds: &[GuildId],
) -> Result<()> {
    let wait_mins = (state.wait_timeout_secs + 59) / 60;
    let pending_keys: Vec<AccountKey> = state.pending_renewals.read().await.iter().cloned().collect();

    for key in pending_keys {
        if let Some(rec) = state.store.get(&key).await? {
            if let Err(err) = send_account_expiry_alert(
                http,
                &rec,
                "定时检查发现登录已失效",
                Some(wait_mins),
            )
            .await
            {
                error!(key = %key.encode(), error = %err, "failed to alert bound account in Actions mode");
            }
        }
    }

    // Legacy / first-run case: no bound Discord channel yet -> auto-discover guild channel(s) or DM owner!
    if state.pending_legacy_renewal.load(Ordering::SeqCst) {
        let content = format!(
            "⚠️ **检测到网易云 `MUSIC_U` 未配置或已失效！**\n\
             请在 **{wait_mins} 分钟内**点击下方按钮完成手机一键登录（登录链接与二维码仅本人可见）。\n\
             更新完成后会自动加密写回 GitHub Actions Secret 并完成解锁。"
        );
        let msg = CreateMessage::new()
            .content(content)
            .components(vec![build_action_buttons("legacy")]);

        let mut sent_any = false;
        for &gid in ready_guilds {
            if let Ok(channel_id) = discover_writable_channel_by_guild_id(http, gid).await {
                if let Some(cid) = channel_id {
                    match cid.send_message(http, msg.clone()).await {
                        Ok(_) => {
                            info!(guild_id = gid.get(), channel_id = cid.get(), "sent auto-discovered Actions alert");
                            sent_any = true;
                        }
                        Err(err) => {
                            warn!(guild_id = gid.get(), channel_id = cid.get(), error = %err, "failed to send to guild channel");
                        }
                    }
                }
            }
        }

        if !sent_any {
            if let Some(owner_id) = *state.bot_owner_id.read().await {
                match UserId::new(owner_id).create_dm_channel(http).await {
                    Ok(dm) => {
                        dm.id
                            .send_message(http, msg)
                            .await
                            .context("failed to DM bot owner")?;
                        info!(owner_id, "sent fallback Actions alert via DM to bot owner");
                    }
                    Err(err) => {
                        return Err(anyhow!(
                            "no writable guild channel found and failed to DM bot owner {owner_id}: {err}"
                        ));
                    }
                }
            } else {
                return Err(anyhow!(
                    "Bot is not in any writable guild channel and owner ID could not be determined"
                ));
            }
        }
    }

    Ok(())
}

async fn send_account_expiry_alert(
    http: &Http,
    rec: &AccountRecord,
    reason: &str,
    wait_mins: Option<u64>,
) -> Result<()> {
    let account_label = rec
        .netease_nickname
        .as_deref()
        .map(|n| format!("（**{n}**）"))
        .unwrap_or_default();

    let window_note = match wait_mins {
        Some(mins) => format!("\n⏱️ 本次 GitHub Actions 在线等待窗口：**{mins} 分钟**。"),
        None => String::new(),
    };

    let content = format!(
        "<@{}> ⚠️ 你的网易云账号{account_label} `MUSIC_U` 已失效（{reason}）。\n\
         点击下方按钮即可手机一键跳转确认登录（链接和二维码仅你本人可见）。{window_note}",
        rec.discord_user_id
    );

    let msg = CreateMessage::new()
        .content(content)
        .components(vec![build_action_buttons(&rec.key().encode())]);

    let primary_channel = ChannelId::new(rec.notify_channel_id);
    match primary_channel.send_message(http, msg.clone()).await {
        Ok(_) => Ok(()),
        Err(primary_err) => {
            warn!(
                channel_id = rec.notify_channel_id,
                user_id = rec.discord_user_id,
                error = %primary_err,
                "failed to send alert to bound channel, falling back to DM"
            );
            let dm = UserId::new(rec.discord_user_id)
                .create_dm_channel(http)
                .await
                .context("DM fallback channel creation failed")?;
            dm.id
                .send_message(http, msg)
                .await
                .context("DM fallback send_message failed")?;
            Ok(())
        }
    }
}

async fn pick_writable_guild_channel(http: &Http, guild: &Guild) -> Option<ChannelId> {
    if let Some(sys) = guild.system_channel_id {
        if guild.channels.contains_key(&sys) {
            return Some(sys);
        }
    }
    for channel in guild.channels.values() {
        if channel.kind == ChannelType::Text {
            return Some(channel.id);
        }
    }
    discover_writable_channel_by_guild_id(http, guild.id)
        .await
        .ok()
        .flatten()
}

async fn discover_writable_channel_by_guild_id(
    http: &Http,
    guild_id: GuildId,
) -> Result<Option<ChannelId>> {
    if let Ok(guild) = http.get_guild(guild_id).await {
        if let Some(sys) = guild.system_channel_id {
            return Ok(Some(sys));
        }
    }
    let channels = http.get_channels(guild_id).await?;
    let bot_user = http.get_current_user().await.ok();

    for ch in channels {
        if ch.kind != ChannelType::Text {
            continue;
        }
        // Check if bot is explicitly denied VIEW_CHANNEL or SEND_MESSAGES.
        if let Some(ref me) = bot_user {
            let denied = ch.permission_overwrites.iter().any(|ow| {
                matches!(ow.kind, serenity::all::PermissionOverwriteType::Member(uid) if uid == me.id)
                    && (ow.deny.contains(Permissions::SEND_MESSAGES)
                        || ow.deny.contains(Permissions::VIEW_CHANNEL))
            });
            if denied {
                continue;
            }
        }
        return Ok(Some(ch.id));
    }
    Ok(None)
}

fn build_cookie_modal(tag: &str) -> CreateModal {
    let input = CreateInputText::new(
        InputTextStyle::Paragraph,
        "粘贴你的网易云 MUSIC_U（支持直接粘贴整段 Cookie）",
        INPUT_MUSIC_U_ID,
    )
    .placeholder("例如：002B1F... 或 MUSIC_U=002B1F...;")
    .required(true);

    CreateModal::new(
        format!("{MODAL_COOKIE_PREFIX}{tag}"),
        "手动更新网易云 MUSIC_U",
    )
    .components(vec![CreateActionRow::InputText(input)])
}

async fn reply_ephemeral_command(
    ctx: &SerenityContext,
    cmd: &serenity::all::CommandInteraction,
    content: &str,
) -> Result<()> {
    cmd.create_response(
        &ctx.http,
        CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .ephemeral(true)
                .content(content),
        ),
    )
    .await?;
    Ok(())
}

async fn reply_ephemeral_component(
    ctx: &SerenityContext,
    comp: &ComponentInteraction,
    content: &str,
) -> Result<()> {
    comp.create_response(
        &ctx.http,
        CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .ephemeral(true)
                .content(content),
        ),
    )
    .await?;
    Ok(())
}
