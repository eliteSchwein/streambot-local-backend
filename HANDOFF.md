# Handoff: Bot2Bot (28-12-2026)

Bots of one streamer send each other alerts, macro triggers and events through the cloud. Protocol: README of `streambot-remote-backend`, section "Bot2Bot". Behaviour and settings: README here, section "Bot2Bot".

## Decisions
- Only bots of the same streamer account, so no invites and no database migration
- The receiver decides: allowlist per bot, everything is off by default
- Sending through macros (`channel: bot2bot`) and automatic forwarding of chosen events
- Remote variables are only in `${bot2bot.variables.*}` for macros and alerts
- The events `event_bot2bot_*` are never forwarded by rules. Connected and disconnected are what each bot sees itself; the unstable bitrate is sent to all connected bots and accepted without a rule (`src/bot2bot/watch.rs`)
- Twitch events are skipped when the receiver is connected to the same channel (double alerts)

## Deploy order
1. Cloud backend, 2. cloud frontend, 3. local backend and admin panel on every bot. Older bots ignore the new messages.

## Open
- Local network (`src/bot2bot/lan.rs`, 29-12-2026): tested with two bots in one process over HTTP, not yet on two PCs. No automatic discovery: the pairing code holds the addresses
- Through the cloud the sender does not learn that the other bot refused a message; that needs an answer through the cloud backend. The panel explains what to allow instead
- Try it with two real bots; so far only simulated bots and a mock panel were used
- The limits for an unstable bitrate (`src/bot2bot/bitrate.rs`) are not tried with a real stream
- Loops with pauses over 5 seconds (timers) are not detected
- `npm run type-check` of the cloud frontend was already broken (vue-tsc with TypeScript 7)

# Handoff: sound between bots (30-12-2026)

Behaviour: README, section "Bot2Bot". Code: `src/bot2bot/audio/`, `src/bot2bot/auto.rs` (pairing through the cloud), `src/audio/bots.rs` (devices).

## Decisions
- Direct over the local network only, never through the cloud. Uncompressed over the REST port, so there is no other port to open and nothing to install
- The cloud needs no update: the key exchange is an event it passes on. Bots with an older version log that they ignore `event_bot2bot_link`
- The cloud vouches for the bots, as for all messages. It does not learn the key by reading along, but a manipulated cloud could put itself in between
- `parec`/`pacat` run with `node.dont-fallback`, so an unplugged microphone is never replaced by another source
- The two clocks are evened out by one sample more or less per block (`playout.rs`)

## Open
- Tested with two complete bots, each with its own PipeWire without hardware, on one computer. Not yet between two computers, over Wi-Fi or with a real microphone and OBS

# Handoff: AMD NPU for the webcam blur (29-12-2026)

Behaviour and setup: README, section "AMD NPU for the webcam blur". Code: `src/webcam/blur/xdna.rs`.

## Decisions
- XDNA1 is experimental and never chosen by `auto`; AMD only supports XDNA2 on Linux
- XDNA2 uses A16W8 models, XDNA1 only runs XINT8 (`packaging/quantize-xdna-models.py`). AMD's compiler crashes on the box decoding of the plate model (`undo_transpose_shape`) and then leaves the whole model to the CPU, so the NPU models end before it and `yolo_plates` calculates the boxes
- XDNA1 takes every filter that is set to it, without a limit. A limit of one filter was removed after a test: faces and plates together reach 26 detections per second each on a Ryzen 5 7640U with 1.2 CPU cores, against 6.6 cores with the faces on the CPU
- Only European license plates are needed for now. Others are not filtered out: the shape does not tell a US plate from a European one seen at an angle, which would then stay visible
- The runtime needs AMD's license, so the installer only fetches it with `WEBCAM_XDNA_ACCEPT_EULA=yes` (panel: `webcam_install_blur` with `accept_xdna_eula: true`)

## Open
- XDNA1 on a Ryzen 5 7640U with Arch: the XINT8 face model runs completely on the NPU with AMD's preset `RyzenAI_vision_config_2`, the plate model with `X1-Benchmark`; each is faster than with the other preset, and the documented `X1` leaves everything to the CPU. Its values deviate up to 8 % from the CPU, the test face has the same confidence
- Faces: boxes of different tiles are joined (`merge`), because a tile border cuts a face in the middle of a wide picture; before, one half could stay visible. On the NPU the whole picture is checked too. The finetuned XINT8 model has not run on the laptop yet
- Own plate model for XDNA1: `plate_640_xdna_xint8.onnx` is `eu2` from the public repository `eliteSchwein/streambot-plate-model`, which continues the former model and keeps its structure. Measured on 3395 test pictures, former model at 0.50 -> `eu2` at 0.55: false hits per picture without a plate 0.031 -> 0.008, dark 0.024 -> 0.015; plates found 86.9 -> 83.2 %, dark 78.7 -> 79.8 %. The loss is only in plates under 30 px in the 640 px input (55 -> 41 %), wider ones are found as often or more often. At 0.50 it finds more of them (57 %), but dark pictures get 0.043 false hits. Not yet tested on a real NPU or camera
- Limits against false hits (dark webcam pictures on XDNA1 had up to 7 "faces" and 5 "plates" without a real one): a face starts a blur from 0.60 and continues a tracked one from 0.45, plates on XDNA1 count from 0.55, plates must not be narrow. Measured on COCO pictures, bright and darkened with noise: false faces per bright picture without people 1.33 -> 0.13, real faces found 98.4 -> 96.7 %; clear plates in bright pictures 91 of 91. The other plate models stay at 0.30, their confidence is lower. Coral keeps its own limits, not measured
- Tracking: every detection continues the nearest known face, and old boxes near a found face are removed unless both were found in one picture before (two people). Before, movement left old boxes behind: up to 22 for one person in moving test videos (COCO pictures, camera pans and shakes, 30 fps, real detection time), now at most 5, on average 1.6 instead of 3.0. The face was visible in 28 instead of 23 of 901 frames, during fast pans. A track found less than three times ends after a second. `merge` joins boxes only at a tile border, so a wrong large box cannot enlarge a face
- XDNA1 is only measured with drawn test pictures: not with a real camera and an encoder next to it, and not with more than one camera
- Arch: `xrt` 2.25 does not load `xrt-plugin-amdxdna` 2.21.75 (undefined symbol, no device; https://github.com/amd/xdna-driver/issues/1806). `xrt` 1:2.21.75-14 from the Arch archive fits
- XDNA2 is not tested on a real NPU
- Without passwordless sudo the installer cannot install XRT; the panel then shows the command
