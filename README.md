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
| Read only | read macros, auto macros, commands, rewards, dashboard cards, assets, overlays, events with their macro and asset, variables, OBS scenes, music, audio, viewers, money systems and the live state, list media, and look for updates |
| Standard | also create, change, move and delete these files (no whole folders), upload media, set and delete variables, set up and delete events, change and delete viewers and their balances, and save money systems and dashboard cards. It can only read audio and music |
| Full access | also run macros, use dashboard cards, simulate events, control music and audio, upload and delete songs, save and delete audio presets, delete money systems, send any obs-websocket request and call every bot API except the token management and installing updates |

- Standard cannot run anything itself, but what it writes runs when its event, command, reward or schedule fires.
- What has no tool of its own is reached with `call_api`. `list_apis` shows the APIs the profile of the token allows; an API that `mcp::access` does not list needs full access.
- Viewer data (names, notes, balances, transactions) is readable with every profile and goes to the provider of the AI model you use.
- No profile can install updates through a tool. This is no wall against Full access, which can also write and run macros that call the REST API.
- Uploads go through a one-time link from the `upload_file` tool (`PUT /upload/<id>` on the MCP port, valid for 10 minutes). Uploads to the REST API of the panel work without a token, so the bot cannot tell that a client made them.
- Files are returned as they are: every profile can read secrets written into macros, such as webhook URLs.
- The panel marks what a client read, changed, deleted or ran in the last 10 minutes, on the entry itself, in the navigation and in the top bar. The mark pulses while a client is working on the entry (until its next action, at most 5 seconds after its last read or edit), and an open editor warns when a client changed its file.
- The connection is plain HTTP and the REST and WebSocket APIs of the panel need no login, so keep all ports inside your own network.

## Dashboard cards

Own cards for the dashboard of the admin panel, made of ready-made controls. Build them in the panel (edit the dashboard, then "New card"), let an MCP client do it (`save_dashboard_card`), or write a file in `~/.config/streambot/dashboard_cards/`:

```yaml
name: Stream background
icon: mdi-image
controls:
  - id: background
    type: picker
    label: Background
    variable: background
    options:
      - { value: forest, label: Forest, image: backgrounds/forest.webp }
      - { value: space, label: Space, color: "#102030" }
```

| Type | Value | Extra fields |
|---|---|---|
| `button` | none, runs `macro` | `image` (path in the media folder) |
| `picker` | `value` of the option | `options`: `value`, `label`, `image` (path in the media folder), `color` |
| `switch` | `true` or `false` | |
| `slider` | number | `min` (0), `max` (100), `step` |
| `text`, `color` | text, `#rrggbb` | |
| `value` | only shows `variable` | |

- `id` is unique in the card. `label`, `icon` and `color` are optional everywhere.
- `variable` stores the value as a bot variable that survives a restart. `macro` runs a macro with `${value}`, `${card}` and `${control}`. A control needs one of them or both.
- An overlay element follows the variable without a macro. It gets the value as text and as an attribute for CSS:

```html
<div class="scene" data-controller="variable" data-variable-key="background"></div>
<style>
  .scene { font-size: 0; }
  .scene[data-variable-value="forest"] { background-image: url("/backgrounds/forest.webp"); }
  .scene[data-variable-value="space"] { background: #102030; }
</style>
```

- Cards are not sent to the cloud panel, and requests for them from the cloud are refused.

## AMD NPU for the webcam blur

The webcam blur can detect faces and license plates on the NPU of AMD Ryzen AI processors (x86_64, `amdxdna` kernel driver).

| NPU | Processors | Status |
| --- | --- | --- |
| XDNA2 | Strix, Strix Halo, Krackan | Supported by AMD on Ubuntu 24.04 only; `auto` uses it when there is no GPU runtime |
| XDNA1 | Phoenix, Hawk Point (Ryzen 7040/8040) | Experimental: AMD does not support it on Linux. Only used when selected |

On a Ryzen 5 7640U, XDNA1 detects faces and license plates at the same time 26 times per second each and uses 1.2 CPU cores for it, instead of 6.6 with the faces on the CPU (`scripts/test_xdna.sh`, 640x640 test pictures; wide pictures are checked in several parts). More cameras share the NPU and have not been measured.

On a Ryzen 5 7640U (XDNA1, Arch) both models run on the NPU; for plates the backend calculates the boxes from the output of the model. XDNA2 has not been tested on real hardware. At every start the backend checks that the NPU does the work (log line `XDNA1 test run of ...`) and that it finds a drawn test face or plate; otherwise the detection runs on the CPU.

`bash scripts/test_xdna.sh` (with the runtime installed) builds the backend, runs the face and plate models on the NPU, on XDNA1 also both at the same time, and compares results and speed with the CPU and writes a report. It changes nothing in the installation.

1. Install XRT with the `amdxdna` plugin. Arch: `sudo pacman -S xrt xrt-plugin-amdxdna`. Ubuntu: [AMD's packages](https://ryzenai.docs.amd.com/en/latest/linux.html).

   Arch, December 2026: `xrt` 2.25 cannot load the plugin 2.21.75 ("0 devices found", [bug report](https://github.com/amd/xdna-driver/issues/1806)). Until the plugin is updated, install the matching version and add `IgnorePkg = xrt` to `/etc/pacman.conf`:

   ```sh
   sudo pacman -U 'https://archive.archlinux.org/packages/x/xrt/xrt-1%3A2.21.75-14-x86_64.pkg.tar.zst'
   ```
2. Your user must be able to open `/dev/accel/accel0` (group `render` on most systems).
3. Allow the backend to lock memory: `LimitMEMLOCK=infinity` in `streambotbackend.service` (new installs have it).
4. Install the runtime (3 GB download, XDNA1 reads another 1.5 GB; 15 GB of free space): "Install AMD NPU support" on the webcam card of the admin panel, once a camera uses the blur and the blur is installed. It asks you to accept [AMD's license](https://ryzenai.docs.amd.com/en/latest/licenses.html). Or on the command line:

   ```sh
   WEBCAM_XDNA_ACCEPT_EULA=yes bash scripts/install_webcam_blur.sh
   ```

   From the Debian package the script is `/usr/lib/streambot-backend/scripts/install_webcam_blur.sh`.
5. Choose "AMD NPU" as the detection hardware of the camera in the admin panel (after an installation on the command line, restart the backend first).

The first start compiles the models and can take minutes; the whole picture stays pixelated until the detection runs. If the NPU cannot be used, the detection runs on the CPU and the camera status shows a warning. A camera that uses the NPU for one filter cannot use the GPU for the other one.

## Bot2Bot

Bots on the same network, or registered in the cloud under the same streamer, can send each other alerts, macro triggers and events. The page "Bot2Bot" of the admin panel lists them.

1. Connect the bots: on the same network with a pairing code ("Connect a bot on your network": create it on one bot, enter it on the other), or link both to the cloud under the same account.
2. In the admin panel of the bot that should react, allow what the other one may do ("Allow everything" selects all of it) and save.
3. In the admin panel of the other bot, send a message, a macro or an event. What was sent lately can be repeated with one click.

On the local network the panel shows whether the other bot accepted it, or why not. Through the cloud it only knows that something was sent; the reason for a refusal is in the log of the other bot.

Local network:

- Bots talk directly over the REST port (`POST /bot2bot/lan`, 8105 by default), which has to be reachable in both directions. Only IPv4 addresses of private networks and VPNs such as Tailscale (100.64.0.0/10) are accepted.
- A pairing code works for one bot and 10 minutes. It holds the addresses of the bot and a random key, so whoever has it can pair: do not show it on stream.
- Every request and reply is signed (HMAC-SHA256) and cannot be repeated by others, but not encrypted: others on the network could read the messages.
- The bots check every 10 seconds whether the other one is there. When one gets a new address, it tells the other. When both change at the same time, pair them again.
- A bot that is paired and in the cloud is listed once. Messages go over the local network first and through the cloud when that fails; one that arrives twice runs once.
- The pairings with their keys are in `integrations.json` (`bot2bot.lan`).
- Bots that are online in the cloud under the same account pair by themselves when they reach each other on the local network. They exchange their addresses and public keys (X25519) through the cloud, which cannot calculate the key from them. This happens when a bot comes online in the cloud or with "Connect" on the audio page. A bot that you disconnected is not paired again until you do it.

Sound between bots (audio page, "Other bots"), only over the local network:

- Every paired bot has a card on the audio page, below the grid with the local channels and outputs. "Send there" links channels to the bot, "From there" has the volume and the outputs for what it sends; that starts on the default output. This channel cannot be linked to a bot, that would be a loop.
- Chosen microphones of the device streaming page are recording devices on the other computer, for OBS or a camera. Volume, mute and filters are applied before they are sent. The device stays while the sender is offline.
- Nothing is sent until you link or choose something. A bot accepts sound unless "Accept sound from this bot" is off (`refuse_audio`).
- The connection is a websocket on the REST port (`/bot2bot/lan/audio`), encrypted with ChaCha20-Poly1305 and a new key each time. The sound is not compressed: 1.5 Mbit/s for the linked channels, 0.8 for each microphone, nothing during silence. From a channel to the speakers of the other bot it takes about 0.14 seconds.
- Needs `parec` and `pacat`, which come with `pactl`.

Nothing is accepted or forwarded until it is set, per bot:

| Setting | Meaning |
|---|---|
| `allow_alerts` | The other bot may show alerts here |
| `allowed_macros` | Macros the other bot may run here |
| `allowed_events` | Events of the other bot that run the macro and asset with the same name here |
| `forward_events` | Events of this bot that are sent to the other bot, which has to allow them as well |

Macros send with the channel `bot2bot`. `to` is `all`, a bot (id or name) or a list of them:

```yaml
- { channel: bot2bot, method: alert, data: { to: all, asset: hype, message: "Hype on the main bot!" } }
- { channel: bot2bot, method: macro, data: { to: "Second PC", macro: wave, variables: { user: "${userDisplayName}" } } }
- { channel: bot2bot, method: event, data: { to: all, event: event_music_start, variables: { title: "${title}" } } }
```

- The receiving macro or alert asset finds the variables in `${bot2bot.variables.user}` and the sender in `${bot2bot.from}`. They never replace variables of the receiving bot. Events have their fields at the top level as well, like the bot's own events.
- An alert uses the look, sounds and macros of the asset on the receiving bot.
- Twitch events of a channel the receiving bot is connected to itself are skipped, otherwise they would run twice. They are useful for a bot without its own Twitch connection.
- Chat messages, announcements, new chatters, currency rewards, Ko-fi (the cloud sends it to every bot itself) and system events are never forwarded, and neither are simulated events or an event another bot sent.
- Bots that trigger each other stop after 3 messages. What a bot sends within 5 seconds after a message counts as an answer to it, so in a busy exchange an independent message can be dropped too (it is logged). A loop with longer pauses, for example over a timer, is not detected.
- A message-only alert is shown for 1 to 300 seconds. Shield Mode stops events of other bots, but not their macros and alerts.
- 60 messages per 10 seconds and bot are allowed, 32 KiB each. Messages to a bot that is offline or still starting are lost.
- APIs: `bot2bot_get`, `bot2bot_peer_save` (`id` and the settings above), `bot2bot_peer_remove` (`id`), `bot2bot_send` (`kind` and the `data` of the macro task), `bot2bot_lan_code`, `bot2bot_lan_join` (`code`), `bot2bot_lan_unpair` (`id`), `bot2bot_lan_search` (`id`), `bot2bot_audio_save` (`id`, `refuse_audio`, `send_microphones`). None of them is available through the cloud. The rules are stored in `integrations.json`.

Events about the bots themselves, without any setup in the rules:

| Event | When | Variables |
|---|---|---|
| `event_bot2bot_connected` | Another bot is connected, over the local network or the cloud | `bot`, `botId`, `connected` |
| `event_bot2bot_disconnected` | It has not been reachable on either way for 12 seconds | the same and `reason` |
| `event_bot2bot_bitrate_unstable` | The stream of an OBS of this bot (`remote: false`) or of another connected bot (`remote: true`) is unstable | `bot`, `botId`, `remote`, `connectionName`, `bitrateKbps`, `usualBitrateKbps`, `droppedFramesPercent`, `reconnecting` |

- Every bot watches the others itself, so both sides run their event when the connection between them is lost. A bot that loses its own cloud connection reports the bots it only reaches through the cloud as disconnected. Unpairing is not a lost connection.
- A stream is unstable when in 3 of 10 checks (every 2 seconds) OBS dropped 2 % of the frames, was reconnecting, or sent less than 60 % of the usual bitrate while the connection was congested. It is reported again after a minute without trouble. Only streams of a connected OBS are measured, not the webcam streams of the bot or a YoloBox.
- A bot with an older version refuses the report about the bitrate; its log says so.

## Interaction log

The page "Log" of the admin panel shows the commands, events, channel points and API calls that ran, who started them, and the money and variables they changed. It needs the PostgreSQL database. Interactions and variable changes are kept for 90 days, money changes stay. Money changes without an interaction (admin panel, Twitch rewards, chat transfers) are listed on their own; chat message and watch time rewards are never stored, so they are not listed.

- Variable changes are logged with the old and new value when an interaction, a dashboard card, the admin panel or an API client makes them. Changes by auto macros and poll results are not logged.
- Reverting a money change books the opposite amount, so everything that happened since stays. It works once per change, and a transfer is always reverted on both sides.
- When the user has already spent the money, the revert is refused unless `partial` is set. Then it takes what is left, and the sender of a transfer gets only that back.
- Reverting a variable change puts the old value back, or deletes the variable when it did not exist. When it has changed again since, the revert is refused unless `overwrite` is set. Values over 500 characters are cut in the log and cannot be put back.
- A revert of money fires `event_currency_changed` like any other balance change.
- APIs: `interaction_log` (`search`, `only_money`, `only_variables`, `limit`, `offset`), `interaction_log_revert` (`id`, `partial`) and `interaction_log_revert_variable` (`key`, `index`, `overwrite`). MCP clients reach them through `call_api`: reading needs the profile Read only, reverting Standard. None of them is available through the cloud.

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
