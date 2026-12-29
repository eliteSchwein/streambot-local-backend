# Handoff: Bot2Bot (28-12-2026)

Bots of one streamer send each other alerts, macro triggers and events through the cloud. Protocol: README of `streambot-remote-backend`, section "Bot2Bot". Behaviour and settings: README here, section "Bot2Bot".

## Decisions
- Only bots of the same streamer account, so no invites and no database migration
- The receiver decides: allowlist per bot, everything is off by default
- Sending through macros (`channel: bot2bot`) and automatic forwarding of chosen events
- Remote variables are only in `${bot2bot.variables.*}` for macros and alerts
- Twitch events are skipped when the receiver is connected to the same channel (double alerts)

## Deploy order
1. Cloud backend, 2. cloud frontend, 3. local backend and admin panel on every bot. Older bots ignore the new messages.

## Open
- Local network (`src/bot2bot/lan.rs`, 29-12-2026): tested with two bots in one process over HTTP, not yet on two PCs. No automatic discovery: the pairing code holds the addresses
- Through the cloud the sender does not learn that the other bot refused a message; that needs an answer through the cloud backend. The panel explains what to allow instead
- Try it with two real bots; so far only simulated bots and a mock panel were used
- Loops with pauses over 5 seconds (timers) are not detected
- `npm run type-check` of the cloud frontend was already broken (vue-tsc with TypeScript 7)

# Handoff: AMD NPU for the webcam blur (29-12-2026)

Behaviour and setup: README, section "AMD NPU for the webcam blur". Code: `src/webcam/blur/xdna.rs`.

## Decisions
- XDNA1 is experimental and never chosen by `auto`; AMD only supports XDNA2 on Linux
- XDNA2 uses A16W8 models, XDNA1 only runs XINT8 (faces). A8W8 and XINT8 lose too many plates (`packaging/quantize-xdna-models.py`)
- The runtime needs AMD's license, so the installer only fetches it with `WEBCAM_XDNA_ACCEPT_EULA=yes` (panel: `webcam_install_blur` with `accept_xdna_eula: true`)

## Open
- XDNA1 on a Ryzen 5 7640U with Arch: the XINT8 face model runs completely on the NPU with AMD's preset `RyzenAI_vision_config_2` (`X1-Benchmark` works too, the documented `X1` leaves everything to the CPU). Speed and accuracy on the NPU are not measured yet (`scripts/test_xdna.sh`)
- Faces: boxes of different tiles are joined (`merge`), because a tile border cuts a face in the middle of a wide picture; before, one half could stay visible. On the NPU the whole picture is checked too. The finetuned XINT8 model has not run on the laptop yet
- XDNA1 has no plate model: XINT8 misses a fifth of the plates, A16W8 does not compile for it
- Arch: `xrt` 2.25 does not load `xrt-plugin-amdxdna` 2.21.75 (undefined symbol, no device; https://github.com/amd/xdna-driver/issues/1806). `xrt` 1:2.21.75-14 from the Arch archive fits
- XDNA2 is not tested on a real NPU
- Without passwordless sudo the installer cannot install XRT; the panel then shows the command
