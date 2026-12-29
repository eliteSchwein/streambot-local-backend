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
- Try it with two real bots; so far only simulated bots and a mock panel were used
- Loops with pauses over 5 seconds (timers) are not detected
- `npm run type-check` of the cloud frontend was already broken (vue-tsc with TypeScript 7)

# Handoff: AMD NPU for the webcam blur (29-12-2026)

Behaviour and setup: README, section "AMD NPU for the webcam blur". Code: `src/webcam/blur/xdna.rs`.

## Decisions
- XDNA1 is experimental and never chosen by `auto`; AMD only supports XDNA2 on Linux
- One set of A16W8 models for both generations. A8W8 and XINT8 lose too many plates (`packaging/quantize-xdna-models.py`)
- The runtime needs AMD's license, so the installer only fetches it with `WEBCAM_XDNA_ACCEPT_EULA=yes` (panel: `webcam_install_blur` with `accept_xdna_eula: true`)

## Open
- XDNA1 on a Ryzen 5 7640U with Arch: driver, runtime and face model load, but the first check only counted nodes of the provider, which also has CPU kernels. The log line `test run of` now shows where the convolutions ran; the XINT8 face model is the second try
- XDNA2 is not tested on a real NPU
- Without passwordless sudo the installer cannot install XRT; the panel then shows the command
