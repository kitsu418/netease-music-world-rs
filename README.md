# netease-music-world-rs

<div align="center">
	<img src="images/ferris-ncm.svg" width="283" alt="Ferris NCM ver." />
</div>

> ~~Chrome extension~~ A CLI & Discord Bot tool for unlocking overseas access to NetEase Music, with automatic `MUSIC_U` expiry detection and semi-automatic Discord renewal.

This tool is written in Rust to help overseas users keep NetEase Cloud Music unlocked, inspired by [NetEaseMusicWorldNext](https://github.com/kogamitora/NetEaseMusicWorldNext). Relying on a browser sucks when you are on a road trip without a laptop—and manually digging cookies out of DevTools when `MUSIC_U` expires is even worse. :)

## Features

- **Real Login-Status Verification**: Validates `MUSIC_U` against NetEase's `weapi` endpoint (`nuser/account/get`) instead of relying on a public song page HTTP `200`, distinguishing expired cookies from transient network errors.
- **One-Tap Mobile Renewal via Discord**: When `MUSIC_U` expires, the bot alerts you in Discord with **ephemeral (visible only to you)** renewal flows:
  - **`🚀 One-Tap Login` Link Button**: Opens NetEase Cloud Music directly on your phone to confirm login—no camera scanning needed.
  - **QR Code Fallback**: Attached PNG QR code for desktop or album scanning.
  - **Manual Cookie Modal**: Private modal input for pasting `MUSIC_U` directly.
- **Zero-ID Configuration & Multi-Server Isolation**: No need to copy-paste Discord channel or user IDs locally. Invite the bot to any server (or DM it) and it automatically interacts with that server/channel/user, storing credentials separately per `(server/DM, user)`.
- **End-to-End Encrypted Storage**:
  - **VPS Mode (`daemon`)**: Encrypts every `MUSIC_U` at rest using **AES-256-GCM** (random 96-bit nonce + HKDF-SHA256 key derivation), with `0600` file permissions—never stored in plaintext.
  - **GitHub Actions Mode (`once`)**: Encrypts secrets client-side with **Libsodium Sealed Box (X25519 + XSalsa20-Poly1305)** and updates your repository secrets automatically via the GitHub REST API.
- **Dual Deployment Modes**: One binary supports both **VPS / Docker daemon mode** (`daemon`) and **GitHub Actions scheduled mode** (`once`), while remaining backwards-compatible with plain `--music-u` CLI usage.

---

## Prerequisite: Create a Discord Bot (No Privileged Intents Needed)

1. Go to the [Discord Developer Portal](https://discord.com/developers/applications) and create a **New Application**.
2. Open the **Bot** tab and click **Reset Token** to copy your `DISCORD_BOT_TOKEN` (no privileged intents such as Message Content Intent are required).
3. Open **OAuth2 → URL Generator**:
   - **Scopes**: check `bot` and `applications.commands`
   - **Bot Permissions**: check `View Channels`, `Send Messages`, `Attach Files`, and `Embed Links`
4. Open the generated invite URL to add the bot to one or more Discord servers.

> **Note**: Discord only allows bots to proactively DM users with whom they share at least one server. Once the bot is in any server with you (e.g., a private server of your own), it can proactively notify you in either that server's channel or via DM.

---

## Mode 1: VPS / Docker Deployment (`daemon`, Recommended for Multi-Server & 24/7 Interaction)

### Option A: Docker Compose

1. Create a `.env` file in the project root:
   ```bash
   DISCORD_BOT_TOKEN=your_discord_bot_token
   # Recommended: independent high-entropy passphrase for local AES-256-GCM encryption
   # (if omitted, derives a key from DISCORD_BOT_TOKEN; rotating the bot token would then require re-login)
   STORAGE_ENCRYPTION_KEY=your_random_encryption_passphrase
   # Optional: check & unlock interval in hours (default: 8)
   UNLOCK_INTERVAL_HOURS=8
   # Optional: set to true to restrict all interactions to the Bot Application Owner (default: false)
   DISCORD_OWNER_ONLY=false
   ```
2. Start the container:
   ```bash
   docker compose up -d --build
   ```
3. Invite the bot to any Discord server (or DM it) and click the login button or run `/login`.

Encrypted credentials are stored separately per server and user under `./data/`:

```text
data/
├── guilds/
│   ├── <server_A_id>/<user_1_id>.json   # AES-256-GCM encrypted
│   └── <server_B_id>/<user_2_id>.json
└── dm/
    └── <user_3_id>.json
```

### Option B: Bare-Metal Binary + systemd

```bash
cargo build --release
mkdir -p /opt/netease-music-world-rs/data
cp target/release/netease-music-world-rs /opt/netease-music-world-rs/
# Create /opt/netease-music-world-rs/.env with DISCORD_BOT_TOKEN and STORAGE_ENCRYPTION_KEY
sudo cp deploy/netease-music-world-rs.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now netease-music-world-rs
```

---

## Mode 2: Serverless Automation with GitHub Actions (`once`)

Runs on a schedule every 8 hours. When `MUSIC_U` is valid, the job finishes silently in seconds. When `MUSIC_U` is missing or expired, the job temporarily brings the Discord bot online (default: 45 minutes), pushes a renewal prompt to Discord, and automatically writes the refreshed encrypted secret back to your repository once you confirm on your phone.

1. **Fork this repository** so the workflow runs under your GitHub account.
2. Create a repository-scoped **Fine-grained Personal Access Token**:
   - Go to GitHub **Settings → Developer settings → Personal access tokens → Fine-grained tokens → Generate new token**.
   - **Repository access**: select only your fork of this repository.
   - **Repository permissions → Secrets**: set to **Read and write**.
3. In your fork, go to **Settings → Secrets and variables → Actions → Secrets** and add:
   - `DISCORD_BOT_TOKEN`: your Discord bot token
   - `GH_PAT`: the fine-grained PAT created above
   - `STORAGE_ENCRYPTION_KEY` *(recommended)*: custom encryption passphrase (falls back to `DISCORD_BOT_TOKEN` if omitted)
   - `MUSIC_U` *(optional)*: an initial cookie; or leave blank and let the bot onboard you in Discord on the first run (it automatically populates `NCM_ACCOUNTS_JSON` and `MUSIC_U`).
4. Invite the bot to your Discord server and keep [.github/workflows/auto-fetch.yml](.github/workflows/auto-fetch.yml) enabled. You can trigger **Run workflow** manually to test immediately.

> **Notes:**
> - If you miss the 45-minute online window (e.g., while asleep), the job exits and the next scheduled run will send a fresh interactive prompt in Discord—still without needing to open GitHub.
> - GitHub pauses scheduled workflows after 60 days of repository inactivity; trigger a manual run occasionally to keep the schedule active.

---

## Discord Slash Commands

All sensitive outputs (login links, QR codes, cookie input modals, and account status) are sent as **ephemeral** responses visible only to you:

| Command | Description |
| :--- | :--- |
| `/login` | Generate a one-tap mobile login button + QR code to bind or renew your NetEase account in the current server/DM |
| `/set-cookie` | Open a private modal to paste `MUSIC_U` (or a full `Cookie` header) manually |
| `/status` | Check your current NetEase login validity, nickname, last unlock time, and bound notification channel |
| `/unlock` | Verify your cookie and trigger an overseas unlock request immediately |
| `/bind` | Move your expiry alerts to the current channel (or current DM) |
| `/logout` | Delete your encrypted credentials for the current server/DM and stop scheduled unlocks |

---

## Minimal CLI Usage (Backwards-Compatible)

If you prefer not to use Discord, the original one-shot CLI still works:

```bash
# Pass MUSIC_U via CLI argument:
cargo run --release -- --music-u='...'

# Or via environment variable:
MUSIC_U='...' cargo run --release
```

## Build & Test

Make sure you have the Rust toolchain installed:

```bash
git clone https://github.com/kitsu418/netease-music-world-rs.git
cd netease-music-world-rs
cargo test
cargo build --release
```
