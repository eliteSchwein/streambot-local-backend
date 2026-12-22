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
