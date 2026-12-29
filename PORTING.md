# Porting the TypeScript backend

Source: `~/WebstormProjects/dynamic-scene/backend/src` (TS, ~61k lines).
Target: this crate. This file is the contract every ported module follows.

## Building blocks

| Need | Use |
|---|---|
| REST + WebSocket API | `server::apis::register(FnApi::post("rest/path", "ws_method", \|data\| async move { ... }))` (`abstracts::api`). Implement `Api` directly only for uploads (`handle_upload`). Errors: `api_error(msg)` → `{"error": msg}`. |
| Register APIs | `pub fn register_apis() -> Result<(), String>` in the module, called from `server::api_handlers::register_all`. |
| Push state to panels (TS `websocket.send(method, data)`) | `server::registry::notify("notify_x", data)` — keeps a snapshot and sends deltas. |
| Macro task channel (TS `BaseMacroTask`) | `impl MacroTask` (`abstracts::macro_task`), `macros::register_task(...)`. Store results with `variables.set(key, value)`. |
| `channel: function` methods owned by a module (speak, send_message, ...) | `macros::tasks::register_function("method", \|data, vars\| Box::pin(async move { ... }))` |
| Trigger a macro | `macros::trigger(name, vars).await`; `macros::store::is_present(name)` |
| Template roots (`${music...}`, `${obs...}`) | `macros::context::register("music", \|data\| ...)` — synchronous and cheap, return cached state |
| `${...}` interpolation | `macros::template::{interpolate_value, fill, lookup, to_js_string}` |
| Background work | `internal::runtime::spawn(fut)` (main runtime, not the server threads) |
| Logging | `internal::log::{regular, info, notice, success, warn, error, debug}` |
| `.env` sections (TS `getConfig(/wled /)`) | `config::get().section("obs")`, `config::get().sections_with_prefix("wled")` |
| streambot-settings.json | `config::settings::{get, section, update, subscribe, language, command_language}` |
| integrations.json | `config::integrations::{read, section, update, set_section}` — add typed accessors in your own module |
| YAML/JSON config folders (`macros/`, `commands/`, ...) | `config::file::get_config_files()` (`read_config`, `write_config`, `update_config`, `delete_config`, `list_configs`, `walk_configs`) — cached in Redis/file cache |
| Cache / Redis | `cache::get_cache()` / `try_get_cache()` |
| Variables | `variables::{get, set, delete, cached}` |
| Run something as an interaction (TS `enqueueInteraction`) | `interactions::enqueue(Options { uuid, name, source, estimated_duration, execute })`; `begin_work`/`end_work`/`mark_alert_started` for alerts/TTS |
| Twitch event → macro (TS `triggerConfiguredEvent`) | `twitch::events::trigger_configured_event(config_name, variables, interaction_name)`; add an `Event` to `EVENTS` (+ a handler) to subscribe to a new EventSub type |
| MCP tool (Rust only) | an entry in `TOOLS` with its profile and an arm in `run` (`mcp::tools`); it calls the registered API. A new API needs full access until `mcp::access` lists it for a lower profile. `mcp::uploads` takes files over one-time links. `mcp::activity` shows the calls of the last 10 minutes in the panel (`notify_mcp_activity`: names and paths only; `active` until the next call of the client, at most 5 seconds after a read or edit) |
| Paths | `config::file::config_root()` = `~/.config/streambot` |
| Errors | `anyhow::Result` inside modules; APIs turn errors into `api_error` |

## Rules

1. **Behaviour and wire format match the TS backend.** Same REST paths, WebSocket
   method names, request fields and response JSON. Frontends are not changed.
   Read the TS file before writing its Rust counterpart; do not port from memory.
2. **One module per domain** (`src/obs/`, `src/music/`, ...). It owns its state
   (`OnceLock` + `RwLock`/`Mutex`, as in `system/` and `server/registry.rs`),
   its APIs, its macro tasks and its context providers. Expose `init()` and
   `register_apis()`.
3. Write it the way the existing code is written: compact, direct, `serde_json::Value`
   where the TS code was dynamic, typed structs where data has a fixed shape.
   No speculative abstractions, no feature flags, no dead code, no `todo!()`,
   no `unwrap()` on IO or user input.
4. Never block an async thread: external programs through `tokio::process`,
   heavy sync work through `spawn_blocking`.
5. Pure logic (parsing, normalizing, state machines) gets unit tests.
6. Anything not ported is listed in a `//! Not ported:` note at the top of the
   module with the reason — never silently dropped.
7. Calls into a domain that is not ported yet are marked
   `// PORT-LINK(<domain>): <what is needed>` at the call site, so they can be
   found and wired later.

## Status: Twitch + interactions

Ported (`src/twitch/`, `src/interactions/`, `src/macros/`, `src/locale/`, `src/text/`):
- interaction queue and APIs; EventSub WebSocket transport (`eventsub.rs`: welcome, subscribe, keepalive timeout, reconnect with drain, dedupe, backoff); token refresh through the cloud (`auth.rs`: `POST {cloud}/api/v1/twitch/refresh/{control|message}`; no client secret in this backend).
- event runtime with limits/cooldown and a data-driven `EVENTS` table (`events/mod.rs`, `events/chat.rs`): **follow, stream online/offline, ban/unban, moderator/vip add/remove, ad break, cheer, chat message/delete, shield begin/end, sub/resub, sub gift, community sub, raid, user/channel update, goals, charity, announcement, shared chat, polls, predictions, hype train (v2)** (the last four from `channel.chat.notification`, routed by `notice_type`; gift bombs are told apart by `community_gift_id`, `community_gifts.rs`). Affiliate/partner gating, shield gate, `strip_emotes`/`strip_urls`.
- moderator/VIP cache (`permissions.rs`), channel/stream/category data (`data.rs`), `${user}`/`${gifter}` (`users.rs`), sub months (`sub_months.rs`), access requirements (`access.rs`), message→event links, shield mode (`shield.rs`), locale (`locale/`), outgoing chat with account fallback (`client.rs`).
- chat commands (`commands/`): easy-bot matching and cooldowns over EventSub `channel.chat.message` (no IRC), file commands (`~/.config/streambot/commands`) with runtime overrides, built-ins info/setgame/toggleerror/followage/subtime, `commands` overview.
Verified with a mock EventSub server and unit tests; **not verified against live Twitch** (stored tokens are expired).

The admin starts cloud sign-in through `/auth/twitch/control` or `/auth/twitch/message`. The cloud returns to `/auth/twitch/callback`. The broker supplies the Twitch client ID, and the validated control token identifies the broadcaster. A saved authorization restarts the Twitch session in the background. The message account is optional and is used for outgoing messages. Legacy configured client IDs remain a fallback for older stored control tokens. The local backend does not need a Twitch client secret or a channel list.

Open the backend at localhost or its LAN IP address for browser sign-in. For a reverse proxy, `STREAMDING_PUBLIC_URL` supplies the browser-facing callback origin, which must be accepted by the cloud broker.

Open `PORT-LINK`s (grep for them): `overlay` (alerts/assets for commands and events, slot held until the alert finished, shield colour).
Also: command panel APIs (`commands/list|read|edit|delete|move|toggle|exists|upload`), the `shield` API and the `command` macro channel.
Channel points are ported (`twitch/channel_points/`: config files, panel APIs `channel_points/*`, `channel_point` macro channel, redemption + reward-update events with refunds/whispers, startup sync). User list (`user_list.rs`, `notify_twitch_user_list`, 30 s reconcile; currency payouts will read `user_list::payload()`) is ported. Not ported yet: simulation fields (EventHelper), 
The registry keeps one snapshot per `registry::state_key`: per method, except `notify_obs_scene_update_named` / `notify_obs_audio_update_named`, which are kept per OBS connection like in TS.

## Twitch migration checklist

Remaining Twitch-scope: other `channel.chat.notification` notices (gift upgrades, pay it forward, bits badge) · event index/simulation (EventHelper).

Other subsystem (PORT-LINK, not ported): `CurrencyHelper`/`UserDatabaseHelper`/`DatabaseHelper` (database), `AlertHelper`/`AssetHelper`/`EmojiHelper`/`TTShelper`/`GameHelper` (overlay/audio), `ChannelPointHelper` (channel points, 1356 lines: own slice), `CategoryLibraryHelper`, `SchedulerHelper`, `WorkerHelper`.

Deviations from TS (deliberate): gift bombs are correlated by `community_gift_id`, not timing; a gifted sub no longer stores months under the gifter's id (Twurple's `userId` quirk is kept in the event object); `twitch_poll`/`twitch_prediction` hold the event (TS stored `{}`); charity `amount`/`currentAmount`/`targetAmount` expose their values (TS macros saw `{}`); `${event.months}` of a gift is the gifted duration (EventSub has no recipient total); the current category for `channel.update` is tracked in `events/channel.rs` (TS: GameHelper); the `result` of moderation/chat-setting APIs is the Helix `data[0]` (TS serialised the Twurple object to `{}`); `twitch_eventsub_status` reports the single control-account socket (TS: one per authorised user); macro `twitch: poll` end always sends TERMINATED, exactly as TS effectively did (it passed text where Twurple wants a boolean); channel point `toggle` keeps TS's inverted `enable`/`disable` states (the panel is written against them); `channel_points/delete` answers with the result fields (TS forgot to await it and said only `okay`); the category library selectors (`channel_points`, `blocked_channel_points`) and point assets/alerts wait for their ports; macro user lookups skip the extra stream call for `gameName`.

## Macro system status

Ported channels (`src/macros/`, `src/overlay/`, `src/system/power.rs`, `src/twitch/`): `macro`, `websocket`, `function` (random, random_color, dump_variables, sleep, strip_emojis, strip_urls, send_message, send_dm, reply, announce), `variable` (get, set, local_set with JS expression semantics), `format` (date, duration, case, truncate, replace, pad, number; Intl output built in for `en`/`de`, other locales format like `en`), `api_request`, `file`, `webhook`, `color_converter`, `effect`, `animation`, `overlay_variable`, `timer`, `system`, `twitch`, `channel_point`, `command`. Macro file APIs: `macro/{list,read,edit,delete,move,exists,create_folder,metadata,upload}`; the generic `config::managed::Folder` is meant for the other file based domains (auto macros, rotating scenes, overlay, assets).

Not ported yet: see the inventory below (`auto_macro`, `theme` and `currency` are ported); `function` methods are registered with `macros::tasks::register_function`; `rest` (TS never registered it).

Deviations: `format` for locales other than `de`/`en`; `JSON.stringify`-like number output (`js::number`); the `system` macro and `system/halt` never run in tests; `dump_variables` writes four-space JSON like TS.

## OBS (`src/obs/`)

Ported: all six APIs, the `obs` macro channel (any request, `reload_browser_sources`, `transition_source_filter`, screenshots, `set_media_path`), connections with 5 s reconnect, scene/audio data (canvas-aware, filters, groups), the `switching` marks, the `event_obs_*` macros and `notify_integrations_update` (`src/integrations.rs`, read-only view).
obs-websocket is spoken directly (`obs/protocol.rs`, tokio-tungstenite) instead of through `obws`, so requests/replies pass through like in `obs-websocket-js`.
Open: `updateSourceFilters()` waits for the sources port (PORT-LINK).

## Overlay, settings, category library, database (ported in the full migration)

- **Settings/config** (`config/api.rs`): `settings/get|save|touch_wallpaper|language`, `config/update` (writes the `.env`; the new value is only used after a restart), `integrations/steam/api-key`; initial `notify_settings_update`/`notify_config_update` at startup.
- **Overlay** (`overlay/`): files, assets (config files), alert queue and asset alerts, theme (`theme.rs`: game info, manual colour, `theme` macro channel, `theme/edit_color`, `gameinfo`/`theme` template roots), timers (`timer.rs`: `timer` macro channel, `timers` template root by name), `toggle_element` (implements the intended `data.state`, TS called `data.state()` and always threw), test mode, `effect/get`.
- **Category library** (`category/`): one file per category in `category_library/`, legacy `categories.json` migrated; cover/Steam wallpaper/theme colour (ffmpeg) downloads; website import; `notify_category_*`, replay of `notify_media_update`; `notify_category_active` always carries the full payload.
- **Sources** (`sources.rs`): the OBS filters/transforms of the active category are applied/saved/added (`sources/add|refresh|save`); called after OBS (re)connects, a category change and at boot.
- **Website** (`website.rs`): `getGames`, `web_request` (keeps the TS bug: only the last attribute is sent). The ads system (`get_ads`, the scheduled `notify_ads`) is not ported: a macro can load `getAd` through `web_request` and send it with `websocket: notify_ads`, which is still kept as state for new clients.
- **Event index** (`events/`, `entries.json`): data extracted from the TS event classes (49 static + 44 Twitch entries, TS registration order), `events/list|simulate`, `notify_events_update`.
- **Auto macros** (`macros/auto.rs`): files in `auto_macros/`, 50 ms scheduler, `notify_auto_macros_update` (at most every 250 ms), `auto_macro` macro channel, `macro/toggle_auto`.
- **Macro editor** (`macros/editor.rs`): `macro/template_variables`; every path is listed (TS skipped an object it had already visited).
- **Database** (`database/`): Postgres through `tokio-postgres` + `deadpool-postgres` (no TLS), same migrations/`schema_migrations`/advisory lock as TS, retried in the background (2/5/10/30/60 s), status in the integrations view, `integrations/postgres/reconnect`; users (batched `notify_users_changed`, first-message greeting assets, `users/*`), money systems (`currencies/*`, `users/balance`, rewards for chat/watch time/Twitch events, 60 s watch-time timer, command costs, `!currency` commands, `currency` macro channel, `event_user_*`/`event_currency_*`), JSON export/restore (`backup.rs`, format shared with TS). Rows become JSON by column type (BIGINT as number, timestamps like `Date.toJSON()`).
  The macro currency-event loop guard is a `task_local!`: it only holds for work awaited inside the macro task (that is where TS used `AsyncLocalStorage` too).
- The Postgres defaults (socket `/var/run/postgresql`, user = OS user) mean a fresh install connects to a local database by itself.

## Wire-surface inventory (TS `api/**` endpoints not yet in Rust)

Computed by diffing the TS REST paths against the string literals in `src/` (approximate). Still missing:


All macro channels and `function` methods are ported.
Initial-state notifies: a fresh client now gets everything TS `initialSend`s that exists without outside services: dynamic data (`overlay/dynamic_data.rs`, scanned from every overlay `.html`, warm start from Redis), the category library/active/style, `service_reload {}`, `reload_update`, currencies and the Twitch data. Sent only when there is something to send, like TS: `css_update` (overrides), `visible_element` (elements), the named OBS notifies (OBS connected), `variables_update` (commented out in TS).
Cava: the feeds start with the first listener (`src/cava.rs`), so the TS music-player start/stop hooks have no counterpart.

## Cloud integration (`src/cloud/`, `src/connection.rs`)
- Registration (PIN flow), enable/disable, reconnect policy (5 s, 5 failures), heartbeat watchdog, snapshot + per-key deltas, `moderators` sync, remote API actions (dispatched through the shared WS API registry, so an action works as soon as its API exists), Ko-fi events, `cloud/*` APIs.
- Rust only: the cloud sends the moderators that have its panel open (`notify_cloud_moderators`); the local panels get them under the same name, empty while the cloud is disconnected. `cloud/moderators/kick` (`{id, kicked}`) leaves a moderator out of the synced `moderators` until the next restart, so the cloud revokes their access. The cloud may not call `cloud_*` or `mcp_*` APIs.
- Rust only: Bot2Bot (`src/bot2bot/`, see the README; `lan.rs` is the way without the cloud). The cloud sends `bot2bot_peers`, `bot2bot_message` and `bot2bot_result`; `cloud/mod.rs` hands them over before the API dispatch, so they never reach the panel APIs. Events are forwarded from `trigger_configured_event`, also when this bot has nothing configured for them. The static events `event_bot2bot_*` are Rust only too (`watch.rs`).
- `connection.rs` is TS ConnectionHelper (`notify_connection_update`); Twitch and cloud report into it.
- Cloud transport runs on its own two-worker Tokio pool. The reader and heartbeat watchdog continue independently of the ordered writer. Registry updates and reconnect timers also use this pool. API actions and Ko-fi macros use the main runtime. The cloud dashboard snapshot has every TS section, and `webcam_stream_credentials` goes to the webcam module.
- Rust only: a WebSocket client can give itself a name with `?name=` in the URL (at most 64 characters, does not have to be unique). It is shown in the logs and sent as `notify_connection_names` (`{"ip:port": "name"}`, named clients only); `notify_connection` keeps its format. The panel connects as `admin-panel`, an overlay page as `overlay-<file>`.
- REST, WebSocket, and Twitch each have their own two-worker pool. REST and WebSocket connections can run across workers. Twitch retains one ordered EventSub reader while chatter refresh, reward sync, and ordered event dispatch run as separate session tasks.

## Audio (`src/audio/`)
- `mod.rs`: state (`streambot-audio.json`, `streambot-audio-presets.json` next to the settings), volume math, `set_volume`, link volumes, per-link control, outputs, linking, presets, startup (`init`), notifies `notify_audio_update|outputs_update|presets_update`.
- `pulse.rs`: all `pactl` access through one replaceable runner. In tests the default runner always fails, so no test ever reaches the sound server; `test_support::FakePactl` pretends to be one.
- `sink.rs`: the null sink + loopbacks per interface (per-interface setup lock, volumes on the loopback sink-inputs, the cubic start volume), readback, the `pactl subscribe` follower (75 ms batching, reconnects after 1 s and restores the virtual sinks, loopbacks, and saved mixer levels).
- `cable_runtime.rs`: virtual audio cable sinks and the ffmpeg -> MediaMTX publisher, `notify_virtual_audio_cables`. The mixer uses the configured cable name. PipeWire sets the desktop sink description when it creates the sink.
- `api.rs`: the 9 APIs and the `audio` macro channel.
- Not ported on purpose: `cleanupPipewireAudioSink`, `cleanupExistingPipewireAudioSinkModules`, `cleanupAllStreambotAudioSinks` (never called in TS), `getPipewireSinkOutputVolumePercent` (music slice).
- Sound previews and TTS use `audio::data()` / `pulse::streambot_sink_name` to route playback.
- Smoke runs need `PULSE_SERVER=unix:/nonexistent PIPEWIRE_REMOTE=/nonexistent`, otherwise `pactl` talks to the real session.

## Backup, restore, log (`src/system/backup.rs`)
- `GET /api/system/backup` (tar.zst of the config folder + `streambot-backup.json` + the database export, streamed in chunks, work folder removed afterwards), `GET /api/system/log/download` and `/api/system/log` (journalctl, scopes combined/system/user/backend), `POST /api/system/restore` (multipart `file`, streamed to a temp file, 20 GB limit like TS; of the dot files only the top-level `.env` is offered for restore; a `backend.env` from a backup without `.env` is restored as `.env` where one exists), `system/restore/apply|cancel|state` (WS `restore_apply|restore_cancel|restore_state`), notifies `notify_restore_ready|complete|cancelled`.
- Needs the `tar`, `zstd` (and `unzip` for zip) tools like TS. Restore keys are validated against the extracted tree and may never leave the config folder.
- `server/rest.rs` merges `system::backup::routes()`: the place for routes that are not plain JSON APIs.

## Update manager (`src/update/`)
- `system/update` (GET: `action=check|all` or `name`), `system/update/all` (POST), `system/update/refresh`, `system/update/state` (WS `update|update_all|update_refresh|update_state`), notifies `notify_update_manager` (throttled to 250 ms during progress) and `notify_service_reload` (after overlay/admin updates).
- Managers: the TS defaults (backend, touch, overlay, admin, ollama, piper) merged with `[update_manager <name>]` sections, plus the `system` apt entry. The check runs at startup and every 24 h; the backend always updates last in update-all.
- Every tool (git, apt, sudo, curl, npm, systemctl, bash install scripts) goes through `update/runner.rs`; the tests replace it, so no test ever starts one. `scripts/install_ollama.sh` and `scripts/install_tts.sh` are copied from the TS repo and found next to the binary or in the working directory.
- Not smoke-tested: starting the backend runs `sudo -n apt-get update`, `git fetch/clone` and `curl` for real.
- PORT-LINK(ollama): `restartOllama()` after an ollama update.
- The `backend` manager is an apt package like `touch` (package `streambot-backend`, service `streambotbackend`; `[update_manager backend]` in the `.env` overrides either). Packaging constraints: the update runs `sudo -n apt-get install --only-upgrade streambot-backend` from inside the backend, then `sudo -n systemctl restart streambotbackend`. The package's postinst must therefore **not** restart the unit (systemd would kill the whole cgroup, including the running `apt-get`, and leave dpkg half-configured), and `streambotbackend` has to be in the passwordless sudo list (`scripts/install_systemctl_restart_sudo.sh streambottouch streambotbackend`). The restart ends the process, so the last state the panel sees is "restarting"; update-all runs the backend last.
- The tests use a temp home (`TEST_HOME`), never the real one.
- `config/value.rs` is the shared conf value parser (the audio one moved there).

## Media (`src/media/`)
- `assets/media/list|create_folder|move|delete|compress|delete-compressed` (WS `media_*`), `recovery/compress_assets`, uploads at `POST /api/assets/media/upload` and `/api/assets/upload` (multipart `file`s + `path`, 50 files / 1 GiB each, answer `{data, status}` with HTTP 200 like TS), the `media` macro channel (`show_media`, `clear_media`, `ffmpeg`) and `notify_media_update`.
- Compression (`tune.rs`): video -> webm, image -> webp, audio -> opus in `compressed_assets/`, same encoder choice as TS (VP9, or AV1 via nvenc/amf/qsv/vaapi/svt/aom), alpha-aware VP9 for transparent videos. The tests use a fake ffmpeg.
- The asset watcher (`init_watcher`) removes orphaned compressed copies, auto-compresses new files when `asset_tune.auto_compress_upload` is on and announces the library (bursts of events are handled once, 400 ms).
- Deviations: TS `getGpu()` is an empty function, so its encoder probe throws and every TS compression fails; Rust reads the GPU vendors from `/sys/class/drm` instead. Deleting or moving the assets root itself is refused (TS would wipe the folder for `/`). Uploads stream to `compressed_assets/.uploads` (same file system, not the small `/tmp`) and are renamed into place. Names are no longer mangled to latin1.
- With `auto_compress_upload` on, an upload is compressed by the upload path and by the watcher (same as TS); both are forced and can race on the output file.
- Backup work folders and restore uploads use the system temp dir (`os.tmpdir()` in TS too).

## TTS (`src/tts/`)
- Piper install/purge (the bundled `scripts/install_tts.sh`), voice download from the `rhasspy/piper-voices` repository (paged tree, early stop), pruning of unconfigured voices, `fetch_voices` (hourly, `notify_voice_list_update`), `function: speak`, alert speech (`speakFinished`), and `interrupt_by_event_uuid` (deleted chat messages stop their speech).
- The settings hook mirrors TS `applyTtsSettingsChange`: only the `enabled` toggle installs/purges, changed voices are hot-applied.
- Deviations: Piper and the player (`pw-play`) are started directly and piped together instead of through `bash -c` + base64 (no quoting, and an interrupt kills both processes); voice downloads are written to `*.part` and renamed; HTTP calls time out after 120 s.
- Not smoke-tested: speaking and installing (they use the speakers / download the runtime). The tests run the pipeline with `cat`/`sh` stand-ins.

## Giveaways, game endpoints, and sound previews

- **Giveaways** (`src/giveaway/`): `giveaway/start|stop|remove_user`, `notify_giveaway_update`, the configured Twitch entry command and its eligibility checks, and start/register/progress/end events. The Rust backend uses the TS `giveaway_state` key when Redis is configured, and the file cache when Redis is disabled or unavailable at startup. Registrations are tied to the round that began their eligibility check. Removing a known entrant uses the supplied ID directly.
- **Games** (`src/website.rs`): `games/all` and `games/current` both return the website's `getGames` data, as TS did. `games/set` validates the ID and updates the primary Twitch channel.
- **Sound previews** (`src/overlay/sound.rs`): `overlay/play_sound` uses the alert mute/volume settings, Streambot sink, and `[shell] play_command`. Paths support the `assets/`, `compressed/`, and `compressed_assets/` prefixes. The configured player receives the local path as one argument. Previewing a missing file or a path outside the selected asset root returns an API error.

## CAVA visualizers (`src/cava.rs`)

- The `default`, `music_preview`, and configured feeds use `/cava/<target>` on the existing WebSocket port. `/ws/cava/<target>` also works when a panel uses `/ws` as its base URL. Each socket receives `notify_music_cava` JSON-RPC messages for its target, independent of the normal notification registry.
- CAVA reads the PipeWire PulseAudio monitor for `music`, `tts`, or `alert`. Feeds share a process per target, start on demand, follow live changes to `cava` settings, and stop on the last disconnect. They work with an idle or missing music player. The backend retains one frame per feed so slow clients can skip stale data.
- Install the `cava` executable with PulseAudio input support. The backend logs process failures with the target name and retries while the target is subscribed.

## Webcam (`src/webcam/`)

`mod.rs` (settings, `notify_webcam_update`, APIs), `devices.rs` (v4l2 cameras, microphones, Corals/GPU/Rockchip and AMD NPUs), `encoders.rs` (ffmpeg argument lists, probe at startup in the background), `pipeline.rs` (capture choice, tee outputs, blur commands, URL redaction), `stream.rs` (cloud session, process supervision, restarts), `microphones.rs` (their settings), `tuning.rs` (their filters), `control.rs` (changes the filters of a running ffmpeg), `meter.rs` (sound levels), `hotplug.rs`, `tools.rs` (replaceable command runner, errors under test).
- `notify_webcam_update` is a stateful notify: a panel that connects late gets the snapshot (the card was stuck on "loading" without it).
- Streams stop with SIGTERM to the process group and SIGKILL after 5 s (the blur worker owns two ffmpeg children); shutdown waits for them. The worker config (publish password) is written 0600 in a 0700 dir. Publish URLs are redacted in every log line.
- Blur cameras never stream without the blur installed (fail closed).
- The webcam blur worker is a native Rust subprocess of the backend. It uses OpenCV for image processing and optical flow, ONNX Runtime for CPU/GPU inference, and the native delegates for Coral and Rockchip. The installer uses vendor wheels to provision ONNX shared libraries. For Rockchip, keep an existing compiled YuNet model or supply one for the host SoC via `WEBCAM_RKNN_MODEL`. For Coral, provide the TensorFlow Lite C shared library via `TFLITE_C_LIBRARY` if it is unavailable on the system.
- Rust only: AMD NPUs (`amdxdna` driver, x86_64) detect faces and plates with the accelerator setting `xdna` (`blur/xdna.rs`, Vitis AI provider). See "AMD NPU" in the README. The worker loads AMD's ONNX Runtime instead of the normal one, so a camera cannot use the GPU for its other filter. The provider leaves unsupported models to the CPU without an error; therefore a profiled test run has to show that the convolutions are not on the CPU, otherwise the FP32 model runs there and the status has a warning. The nodes the provider lists as its own prove nothing, it also has CPU kernels.
- Rust only: microphones have their own list (`webcam.microphones`: name, source, volume, muted, noise reduction and its strength, low cut, gate, compressor, bass, treble, delay; APIs `webcam_microphone_add/update/remove`) and a camera names the ones it sends (`microphones`). The TS setting `audio_source` is migrated and still accepted by the camera APIs. Everything except the source and the noise reduction switch reaches the running ffmpeg as filter commands over a FIFO on its stdin; without a confirmation (`ret:0`) the stream restarts with the right volume. A microphone that is not connected is left out. `ws://<bot>:8100/microphone/<id>` sends the level before and after the filters 20 times per second (`{"in": [average, peak], "out": [average, peak]}` in dB) from its own ffmpeg, which only runs while a client is connected.
- Not verified against a real camera, ffmpeg, MediaMTX, or the cloud's `webcam_stream_*` messages.

## Ollama (`src/ollama/`)

`config.rs` (section defaults, migration of the old external fields, setters), `models.rs` (`meta/ollama.json` tiers, context sizes), `service.rs` (systemd user service `streambot-ollama.service`, CLI link, linger), `client.rs` (HTTP to Ollama / OpenAI-compatible servers), `chat.rs` (`ollama/direct`, chat, model change), `vulkan.rs`, `macro_task.rs` (`ollama` channel, `chat`), `tools.rs` (replaceable systemctl/loginctl runner).
- Same install dir, service name and unit as the TS backend, so an existing install is taken over (an unchanged unit does not restart the service).
- Boot stage `starting_ollama` waits for install and model download like TS. Deviation: a failing install/pull is logged and the boot goes on.
- Deviation: an external model is preloaded in the background for up to 5 minutes (TS: 5 s, too short for a cold load). The next preload, an unload or the shutdown cancels it; an unreachable server gets no preload.
- `notify_integrations_update` only carries the stored AI settings; `models`, `running`, `progress` and `error` come from `notify_ollama_update` only. A panel merges both.
- `ollama/*` requests answer when the work is done (an install or a download takes minutes). The WebSocket keeps sending updates meanwhile: a request that runs longer than 1 s no longer holds up the client's next ones.
- Disabling Ollama deletes `~/.local/share/streambot/ollama` (TS `purgeOllama`); the external mode deletes the local models and the service.
- Tests use a temp home (`Layout::real()`), a fake HTTP server, and never a real systemctl.
- Not verified against a real Ollama, systemd user manager, or the install scripts.

## Rotating scenes (`src/rotating_scene.rs`)

Ported: the ten `rotating_scene/*` APIs plus `rotating_scene/upload`, the `rotate_scene` macro channel (`start`, `stop`), `notify_rotating_scene_update` / `_runtime_update`, `notify_visible_element`, the `rotating_scenes` template root, the cloud snapshot section, the boot stage `loading_scene_rotations`, and the OBS hook. `overlay/timer.rs` gained a finish callback, `set_time`, `activate` and `deactivate`.

Deviations (TS never rotated past the first scene):
- The countdown lives in the timer `scene_rotation`, but nothing in TS created it, so `registerTimerCallback`/`setTimerTime`/`activateTimer` did nothing. `start` creates it (interval in minutes, at least one second).
- `RotatingSceneEvent` compared the event's scene *name* with the rotation's scene *uuid*, so the rotation's own switch stopped it. The uuids are compared.
- A failed switch in a later round is logged and the next round is still scheduled.
- `scenes` that is not a list is an error with its own message (TS threw a `TypeError`).
- With OBS not connected `start` still succeeds, as in TS (`send` only warns).

## Overlay custom style and fonts (`src/overlay/style.rs`, `src/overlay/fonts.rs`)

Ported: `overlay/custom-style` (+ `list|save|delete|exists|download|download-compiled`), `overlay/fonts` (+ `delete|download|upload`), `GET /custom.css`, `GET /fonts.css`, and the legacy `custom.scss`/`mode.txt` migration. Files live in `streambot-customization/{styles,fonts}`. `/fonts/...` now serves that folder (it served `~/.config/streambot/fonts`, which TS never used, so every `@font-face` URL was a 404). The REST GET endpoints get no data, as in TS (save/delete are WebSocket calls in practice).

Deviations:
- SCSS is compiled by `grass` (new dependency) instead of dart-sass in a worker thread. The five styles of the owner's config compile to the same CSS; the text of a compile error differs.
- ZIP font packs are read with the `zip` crate (new dependency, deflate only; one entry is at most 100 MB when unpacked).
- `overlay/fonts/upload` answers with the bare object like TS (`Api::raw_response`). Uploads are limited by the REST server (24 MB per file, 32 MB per request) instead of 100 MB.
- `/fonts/...` has no one hour cache header.

## Speedtest (`src/system/speedtest.rs`)

Ported: `speedtest` (`start`/`run`, `status`/`get`, `busy` while running), `notify_speedtest_update` (published idle at boot, throttled to 150 ms while measuring). Ping is the median of 5 requests, download 6 IPv4 streams for 12 s, upload 6 streams of 20 MB, against `https://brrt.tludwig.dev`. `reqwest` got its `stream` feature for the upload bodies. `GET /status` was already served by `rest.rs`, so the old "System: status" gap was not one.

Deviations: upload bodies carry a `Content-Length` (TS sent them chunked); ping and upload requests have a timeout and a stalled download ends at its deadline. A real run against the server has not been tried (the tests use a local fake server).

## LEDs: WLED (`src/led/wled.rs`)

Ported: `wled/add|remove`, the `wled` macro channel (`custom`, `off`), `setLedColor` (alerts call it with the asset's `wled` controls before the lifecycle starts), the boot stage `sending_default_wled_colors`. The request is WLED's legacy `http://<ip>/win&A=..&R=..&G=..&B=..&W=..&FX=..`; a `preset` is POSTed to `/json/state` as `{"ps": ...}`.

Not in TS: the macro method `wled: get` (`name`, `key`, default `wled_state`) reads `/json/state` of a lamp into a macro variable: `{ok, name, ip, on, brightness, red, green, blue, white, effect, preset, state}`. The channels are those of the main segment and carry the names `custom` takes; `brightness` is 0 while the lamp is off, `preset` is null without an active one, `state` is WLED's unchanged answer. A failure stores `{ok: false, name, error}` and the macro goes on.

TS quirks kept on purpose (owner's call):
- `setLedColor()` without controls only logs `no wled controls`. The boot stage and the reset of the manual theme colour therefore do not send the `[wled <name>]` colours of the `.env` to the lamps.
- A control that only has `color` (what a plain string `wled` on an asset becomes: `{default: {color}}`) is not turned into R/G/B, so the lamp goes black. Probably not intended in TS either.

Deviation: lamp requests have a 10 s connect and 30 s overall timeout (TS only had undici's 10 s connect limit), so an offline lamp cannot hold up the alert queue.

## LEDs: NeoPixel (`src/led/neopixel.rs`)

Ported: `neopixel/add|color|remove` (WS `neopixel_add`, `color_neopixel`, `neopixel_remove`), the `neopixel` macro channel (`color`), the boot stage `starting_neopixel`, a `reload` hook (TS runs `initNeopixels` on reload) and the 15 s heartbeat (the heartbeat LED goes green from its index to the end of the strip for 25 ms, then black).

The Rust backend sends frames directly through a Linux device. It uses 30% brightness and GRB wire order, like the old helper. Initialization clears the strips, and removing a strip or stopping the backend clears its last frame. Hardware failures are logged at debug level.

Strip definitions live under `neopixel` in `~/.config/streambot/integrations.json`. The backend recreates the default `tablet_leds` entry (GPIO 17, two LEDs, heartbeat index 1) when it is absent. Each frame supports up to 4096 pixels, subject to the kernel and controller transfer limits.

### Device setup

- **Raspberry Pi 5:** Keep the existing GPIO wiring and strip definition. The kernel must expose `/dev/pio0` and the backend service user needs read/write access. On Raspberry Pi OS this can be granted through the `gpio` group and the PIO udev rule if required. Each active strip uses one RP1 PIO state machine. See [Raspberry Pi's PIO documentation](https://www.raspberrypi.com/news/piolib-a-userspace-library-for-pio-control/) and [PIO device permissions](https://github.com/adafruit/Adafruit_Blinka_Raspberry_Pi5_Neopixel#system-setup).
- **ArmSoM CM5 Lite:** Enable an SPI controller and its spidev node using your OS image's device-tree settings. Use a dedicated SPI bus and the MOSI pin selected by the carrier's pinmux. The official CM5-IO carrier exposes SPI3 MOSI M0 on header pin 19 (GPIO 97). Add `"spi_device": "/dev/spidev3.0"` to the strip entry, using the actual node on your system, and grant the backend service user access to it. SPI uses the pinmux to select the output, while `gpio` remains in the strip definition for the panel. See the [ArmSoM CM5-IO pinout](https://docs.armsom.org/armsom-cm5#pin-definition).

On an upgrade, stop and disable `stream-overlord-neopixel.service` before starting the Rust backend on the same pins. Fresh installs use the Rust backend and the kernel devices above, with no NeoPixel service to install; `migrate-from-typescript.sh` stops and removes the old service.

## Uploads and `recovery/remove_event`

- `auto_macro/upload` (`macros/auto.rs`): same naming and validation as TS (sanitized stem, `.yaml` default, only yaml/yml/json, content must parse, a bad file stops the upload and keeps the earlier ones), then `init()` and the storage notify. The reply keeps the TS shape `{data: {status, added}, status}`; errors are `{error: true, message}`. Deviation: the HTTP status of an error is 400 (TS answered 200 with `status: 400` inside the body).
- `overlay/upload` and the alias `overlays/upload` (`overlay/files.rs`): bare JSON body like TS (`{status, added}`, errors `{error: true, message}` with HTTP 400), files land by base name in `path|target_path|targetPath`, an empty upload is `no files uploaded`, invalid names are skipped with a warning. TS also rebuilt its overlay cache; Rust has none, only the `notify_overlays_update` is sent.
- `recovery/remove_event` (WS `remove_event`) releases an event that waits for its alerts (see "Events wait for their alerts"): the manual way out of a stuck event.

## Yolobox client (`src/yolobox/`)

Ported: the client (scan of the local /24 ranges plus `additionalDevices` for port 8887, the `authenticate`/`heartbeat`/`postOrder` sockets and the four data endpoints, `notify_yolobox_update`, the 500 ms heartbeat check, reconnect after 5 s), `integrations.yolobox.enabled|connected`, the connected/disconnected events, the `yolobox` template data, the boot stage `connecting_yolobox` and the `yolobox` reload hook. The legacy `[yolobox] enable` in `.env` is still the fallback when `integrations.json` has no `enabled` key.

Kept from TS: a reset (also on a heartbeat miss) does not send `notify_yolobox_update`, so the panels keep the last data until new data arrives; the second `authenticate` socket is opened as TS does; heartbeat and order sockets wait up to 2 s for a first message each.

Deviations: a new `connect()` cancels a pending 5 s retry and an older `connect()` stops as soon as it notices (TS could run two at once); a handshake that does not finish in 2 s counts as no device (TS waited for the socket to fail or open). Interface ranges come from `getifaddrs` (the `libc` dependency, already in the lock file).

Tests never scan the real network: under `cfg(test)` no interface is enumerated and the port is a test seam.

### Yolobox APIs and macro channel

`yolobox/execute` (`execute_yolobox`), `yolobox/toggle` (`yolobox_toggle`) and the `yolobox` macro channel (`switch_video_source`, `set_overlay`, `set_audio_volume|muted|delay|afv`, `set_audio`, `set_live_status`, the raw `order_*` passthroughs) are ported as in TS, including:
- `toggle` reads `Boolean(enabled ?? enable)`, so the text `"false"` switches it on.
- **Probably a TS bug, kept:** a `set_audio_volume`, `set_audio` or `set_audio_delay` task without `volume` / `delayTime` sends 0, not the current value (`Number("")` is 0 and finite, so the fallback never applies). Muting by leaving the volume out is easy to hit by accident.
- Without a connected device a macro task only logs `send yolobox command: ...`; the order is dropped without a warning.

### Yolobox preview and the cloud (found late: `yolobox/preview` lives in TS `clients/webserver`)

- `POST /api/yolobox/preview` (`yolobox/preview.rs`) proxies `http://<device>:8080/<target>` with status and the headers content-type, content-length, cache-control, etag and last-modified. Errors as TS: 400 `Target is required` / `Invalid target`, 504 after 8 s without an answer, 502 otherwise (also without a device). Only the wait for the first headers is limited, like TS.
- The cloud dashboard has the `yolobox` section (`{connection, ip, data}`; `ip` and `data` are `null` until the client exists). `yolobox.preview` is answered as in TS (`{content_type, etag?, last_modified?, base64}`).
- Deviation: the cloud actions `yolobox.toggle` and `yolobox.execute` run the panel APIs, so their answers are the APIs' (`{status, enabled}` / `{status: "okay"}`), not TS's `{enabled, data}` / the device data. The same holds for the other sections: the cloud calls the panel APIs.

## Last macro channels

- `dummy_alert` (in `overlay/alerts.rs`; the `alert` channel itself was ported with the alert queue, the old inventory line was stale), `css` (`overlay/css.rs`: `set`/`append`/`reset` per selector, `notify_css_update`, every override replayed to fresh overlays as a `set`), `keyboard` (`macros/keyboard.rs`: `press` normalizes keys and sends `trigger_keyboard`, now a known WebSocket endpoint) and `function: toggle_auto_macro`.
- TS behaviour kept: `toggle_auto_macro` needs a text `name` and any `enabled` that is not undefined (so `"false"` enables); the `css` `append` joins with `;`; a keyboard press without `duration` sends 0 (firmware default).

## Clips (`twitch/clips.rs`)

Ported: the streamer clip cache (primary channel, up to 300 clips, refreshed every 15 s, restored from and written to Redis when Redis is the cache; `clip` tasks add their clip at the front), the random clip player (`notify_random_clips` play/disable, rotate or single, random or top, recent-10 history, category and age filters) and the macro methods `enable_random_clip` / `disable_random_clip`.

Deviations: Twitch connects in the background, so the cache identifies the channel on its own first refresh (retrying every 2 s) rather than at a boot stage; clips are fetched with a 300 cap (Twurple's paginator also stopped there); the pool and cache are only written to Redis, never to the file cache (TS also needed Redis); `removeStreamerClip` has no caller in TS and is not ported. (The old inventory item "hold the alert slot until done" is not about clips: it is the event wait, see the events section.)

`GET /api/random-clips/media/{clipId}` (`twitch/clip_media.rs`, TS `RandomClipsMediaApi`): resolves the clip through Twitch's web GraphQL (the web client id and persisted query hash TS used), picks the best quality (resolution, then frame rate), adds the playback token unless the URL has one, and streams the video with `Range` support. It is the only place that talks to `gql.twitch.tv`; the tests use a fake server and were checked behind the server's CORS layer (one `Access-Control-Allow-Origin`, set by the layer, not by the route). **Not run against Twitch from here:** the first real clip is the live check.

## Events wait for their alerts (`twitch/events/mod.rs`)

Like TS `queryEvent` / `waitUntil(!isEventQueried)`, a handled event keeps its slot (limit 25 per event and channel, cooldown) until its alerts have left the queue: the uuid made by `handle_event` travels through the macro variables to the alerts' `event-uuid`, and is released when the last alert of the event is removed (`alerts::remove`, also `alert/remove`), when a deleted chat message cancels its event, by `recovery/remove_event`, or when the handler is done. Events that return early (shield mode) do not wait. Waiting events are the generic ones (follow, stream online/offline, ban/unban, moderator/VIP, user update, charity, poll/prediction progress and lock, ad break, bits) and sub, resub, gift, community gift and raid.
Deviations: an event with no macro and no asset configured does not wait at all (TS waited the full 10 minutes for alerts that cannot come); TS waited for ever for bits, subs, gifts and raids; an event that queued no alert (nothing configured) then kept its slot until restart. Rust gives up after 10 minutes for every event (and logs it). Hype train, poll/prediction begin/end, redemptions and chat messages do not wait in TS either (goals do, with the other generic events).

Test mode: leaving it re-sends the state of every endpoint to every client (`server::websocket::resend_all`, TS `sendUpdate()`).

## Installation scripts (`scripts/`, `INSTALL.md`)

`install-remote.sh` (curl one-liner, no clone) downloads and runs `install.sh`: APT repository, runtime tools, `streambot-backend` package, admin/overlay checkouts, PostgreSQL, Redis cache, MediaMTX, sudo/polkit rules, the `streambotbackend` system unit and an optional Streambot Touch install. `migrate-from-typescript.sh` moves a TypeScript install over (config conversion to `~/.config/streambot/.env` with `[include]` files inlined, backup, old service removal, deletion of the old checkout unless it holds unsaved work). NeoPixel needs no daemon any more; the migration only removes the old one. The scripts were tested with shimmed `sudo`/`apt-get`/`systemctl`/`curl`/`git` only: **never run on a real Debian Trixie machine**, and the APT repository has to carry `streambot-backend`.

