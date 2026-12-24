# Streambot local backend

The Rust backend of Streambot: Twitch bot, interactions, macros, alerts, OBS/WLED/Yolobox/NeoPixel control, music and TTS, webcam streaming, the update manager and the REST (port 8105) and JSON-RPC WebSocket (port 8100) APIs for the admin panel, the overlays and Streambot Touch. It replaces the TypeScript backend and keeps its API, configuration and data formats. Twitch login runs through the cloud.

## Install

On Debian 13 (Trixie) or Raspberry Pi OS based on it, as your normal user (no clone needed):

```sh
curl -fsSL https://raw.githubusercontent.com/eliteSchwein/streambot-local-backend/main/scripts/install-remote.sh | bash
```

The installer can also install the Streambot Touch kiosk and migrate an existing TypeScript install. See [INSTALL.md](INSTALL.md) for the options, what it sets up and the migration.

## Run from source

```sh
cargo run --locked --release
```

Configuration comes from `.env` in the checkout (installed package: `~/.config/streambot/.env`, or the path in `STREAMBOT_CONFIG`). See `.env.example` for the sections. Settings, macros, assets and `integrations.json` live in `~/.config/streambot/`. Debug logging is off until `[logging] debug: true`.

Redis is the default cache; PostgreSQL (socket, database `streambot`) holds users and money systems and is optional. Without them, set `[cache] backend: file` and the user features stay unavailable.

## MCP server

AI clients such as Claude Code can work with the bot over MCP (Streamable HTTP) at `http://<host>:8110/mcp`. It runs on its own thread, runtime and port (`[server] mcpport`, `0` turns it off); the bot runs on when it fails. Create one token per client in the admin panel under Integrations. A token is shown once, stored as a hash in `integrations.json` and stops working as soon as it is revoked. Its profile can be changed later and applies from the next request; reconnect the client so it loads its new tools. The panel also shows the setup for Claude Code, Codex, Gemini CLI, OpenCode, Cursor and VS Code; for Claude Code it is:

```sh
claude mcp add --scope user --transport http streambot http://<host>:8110/mcp --header "Authorization: Bearer <token>"
```

| Profile | Can |
|---|---|
| Read only | read macros, auto macros, commands, rewards, assets, overlays, events with their macro and asset, variables, OBS scenes, music, audio, viewers, money systems and the live state, list media, and look for updates |
| Standard | also create, change, move and delete these files (no whole folders), upload media, set and delete variables, set up and delete events, change and delete viewers and their balances, and save money systems. It can only read audio and music |
| Full access | also run macros, simulate events, control music and audio, upload and delete songs, save and delete audio presets, delete money systems, send any obs-websocket request and call every bot API except the token management and installing updates |

- Standard cannot run anything itself, but what it writes runs when its event, command, reward or schedule fires.
- What has no tool of its own is reached with `call_api`. `list_apis` shows the APIs the profile of the token allows; an API that `mcp::access` does not list needs full access.
- Viewer data (names, notes, balances, transactions) is readable with every profile and goes to the provider of the AI model you use.
- No profile can install updates through a tool. This is no wall against Full access, which can also write and run macros that call the REST API.
- Uploads go through a one-time link from the `upload_file` tool (`PUT /upload/<id>` on the MCP port, valid for 10 minutes). Uploads to the REST API of the panel work without a token, so the bot cannot tell that a client made them.
- Files are returned as they are: every profile can read secrets written into macros, such as webhook URLs.
- The panel marks what a client read, changed, deleted or ran in the last 10 minutes, on the entry itself, in the navigation and in the top bar. The mark pulses while a client is working on the entry (until its next action, at most 5 seconds after its last read or edit), and an open editor warns when a client changed its file.
- The connection is plain HTTP and the REST and WebSocket APIs of the panel need no login, so keep all ports inside your own network.

## Debian package

```sh
sudo apt-get install build-essential dpkg-dev pkg-config
./packaging/build-deb.sh
```

The package lands in `dist-artifacts/` and contains the binary, `scripts/` and `meta/`. The release workflow builds amd64 and arm64 packages for Trixie. The service is `streambotbackend`; its `postinst` must not restart it, because the update manager restarts it itself after `apt-get install --only-upgrade`.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --locked
python3 packaging/smoke-test.py target/release/streambot-local-backend
python3 packaging/test-migration.py
```

Tests only use temp directories and never start external tools. Never start the backend against your real `~/.config/streambot` while testing; use a scratch `HOME`.

## More

[PORTING.md](PORTING.md) documents the port from the TypeScript backend: what exists per area, deviations from TypeScript and open items.
