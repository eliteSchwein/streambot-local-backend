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
| Trigger a macro | `macros::trigger(name, vars).await` or fire-and-forget `macros::spawn_trigger(name, vars)`; `macros::store::is_present(name)` |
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

Open `PORT-LINK`s (grep for them): `overlay` (alerts/assets for commands and events, slot held until the alert finished, shield colour), `database` (`awardEventRewards`, command costs, currency commands), `music` (MusicCommand), `giveaway` (GiveawayEnterCommand).
Also: command panel APIs (`commands/list|read|edit|delete|move|toggle|exists|upload`), the `shield` API and the `command` macro channel.
Channel points are ported (`twitch/channel_points/`: config files, panel APIs `channel_points/*`, `channel_point` macro channel, redemption + reward-update events with refunds/whispers, startup sync). User list (`user_list.rs`, `notify_twitch_user_list`, 30 s reconcile; currency payouts will read `user_list::payload()`) is ported. Not ported yet: `RandomClipsMediaApi` and the random-clip macro methods (PORT-LINK overlay), simulation fields (EventHelper), 
The registry keeps one snapshot per `registry::state_key`: per method, except `notify_obs_scene_update_named` / `notify_obs_audio_update_named`, which are kept per OBS connection like in TS.

## Twitch migration checklist

Remaining Twitch-scope: other `channel.chat.notification` notices (gift upgrades, pay it forward, bits badge) · `RandomClipsMediaApi` (overlay) · event index/simulation (EventHelper).

Other subsystem (PORT-LINK, not ported): `CurrencyHelper`/`UserDatabaseHelper`/`DatabaseHelper` (database), `AlertHelper`/`AssetHelper`/`EmojiHelper`/`TTShelper`/`GameHelper` (overlay/audio), `MusicHelper`, `GiveawayHelper`, `ChannelPointHelper` (channel points, 1356 lines: own slice), `CategoryLibraryHelper`, `SchedulerHelper`, `WorkerHelper`.

Deviations from TS (deliberate): gift bombs are correlated by `community_gift_id`, not timing; a gifted sub no longer stores months under the gifter's id (Twurple's `userId` quirk is kept in the event object); `twitch_poll`/`twitch_prediction` hold the event (TS stored `{}`); charity `amount`/`currentAmount`/`targetAmount` expose their values (TS macros saw `{}`); `${event.months}` of a gift is the gifted duration (EventSub has no recipient total); the current category for `channel.update` is tracked in `events/channel.rs` (TS: GameHelper); the `result` of moderation/chat-setting APIs is the Helix `data[0]` (TS serialised the Twurple object to `{}`); `twitch_eventsub_status` reports the single control-account socket (TS: one per authorised user); macro `twitch: poll` end always sends TERMINATED, exactly as TS effectively did (it passed text where Twurple wants a boolean); channel point `toggle` keeps TS's inverted `enable`/`disable` states (the panel is written against them); `channel_points/delete` answers with the result fields (TS forgot to await it and said only `okay`); the category library selectors (`channel_points`, `blocked_channel_points`) and point assets/alerts wait for their ports; macro user lookups skip the extra stream call for `gameName`; random-clip macro methods and clip caching wait for the overlay.

## Macro system status

Ported channels (`src/macros/`, `src/overlay/`, `src/system/power.rs`, `src/twitch/`): `macro`, `websocket`, `function` (random, random_color, dump_variables, sleep, strip_emojis, strip_urls, send_message, send_dm, reply, announce), `variable` (get, set, local_set with JS expression semantics), `format` (date, duration, case, truncate, replace, pad, number; Intl output built in for `en`/`de`, other locales format like `en`), `api_request`, `file`, `webhook`, `color_converter`, `effect`, `animation`, `overlay_variable`, `timer`, `system`, `twitch`, `channel_point`, `command`. Macro file APIs: `macro/{list,read,edit,delete,move,exists,create_folder,metadata,upload}`; the generic `config::managed::Folder` is meant for the other file based domains (auto macros, rotating scenes, overlay, assets).

Not ported yet: channels `audio`, `media`, `wled`, `music`, `yolobox`, `neopixel`, `alert`, `dummy_alert`, `css`, `keyboard`, `rotate_scene`, `auto_macro`, `theme`, `ollama`, `currency`; `function` methods `speak`, `song_request`, `song_request_toggle`, `toggle_auto_macro` (register them with `macros::tasks::register_function`); `macro/template_variables`, `macro/toggle_auto`; `rest` (TS never registered it).

Deviations: `format` for locales other than `de`/`en`; `JSON.stringify`-like number output (`js::number`); the `system` macro and `system/halt` never run in tests; `dump_variables` writes four-space JSON like TS.

## OBS (`src/obs/`)

Ported: all six APIs, the `obs` macro channel (any request, `reload_browser_sources`, `transition_source_filter`, screenshots, `set_media_path`), connections with 5 s reconnect, scene/audio data (canvas-aware, filters, groups), the `switching` marks, the `event_obs_*` macros and `notify_integrations_update` (`src/integrations.rs`, read-only view).
obs-websocket is spoken directly (`obs/protocol.rs`, tokio-tungstenite) instead of through `obws`, so requests/replies pass through like in `obs-websocket-js`.
Open: `updateSourceFilters()` and the rotating-scene stop on a program scene change wait for the sources and rotating-scene ports (PORT-LINK).

## Wire-surface inventory (TS `api/**` endpoints not yet in Rust)

53 of 213 TS API classes have their REST path and WS method as string literals in `src/` (approximate: a name matching an unrelated literal counts as done). Missing, grouped by TS `api/` folder:

- **Alert** (1): `alert/remove`
- **Assets** (11): `assets/delete`, `assets/edit`, `assets/exists`, `assets/list`, `assets/read`, `assets/media/compress`, `assets/media/create_folder`, `assets/media/delete`, `assets/media/delete-compressed`, `assets/media/list`, `assets/media/move`
- **AutoMacro** (6): `auto_macro/delete`, `auto_macro/edit`, `auto_macro/exists`, `auto_macro/list`, `auto_macro/move`, `auto_macro/read`
- **CategoryLibrary** (7): `category-library/activate`, `category-library/delete`, `category-library/get`, `category-library/import-website`, `category-library/list`, `category-library/refresh`, `category-library/save`
- **Cloud** (7): `cloud/reconnect`, `cloud/registration/claim`, `cloud/registration/start`, `cloud/registration/verify`, `cloud/remove`, `cloud/status`, `cloud/toggle`
- **Common** (11): `audio/presets/apply`, `audio/presets/delete`, `link_sink`, `audio/presets/save`, `set_link_volume`, `audio/output/mute`, `set_audio_output_volume`, `set_per_link_control`, `set_volume`, `config/update`, `web_request`
- **Currencies** (4): `currencies/delete`, `currencies/list`, `currencies/save`, `currencies/top`
- **Database** (1): `integrations/postgres/reconnect`
- **Effect** (1): `effect/get`
- **Events** (2): `events/list`, `events/simulate`
- **Games** (3): `games/all`, `games/current`, `games/set`
- **Giveaway** (3): `giveaway/remove_user`, `giveaway/start`, `giveaway/stop`
- **Macros** (2): `macro/template_variables`, `macro/toggle_auto`
- **Music** (19): `music/back`, `music/delete`, `music/loop`, `music/loop_file`, `music/next`, `music/pause`, `music/play`, `music/play_song`, `music/playlist/delete`, `music/playlist`, `music/show`, `music/shuffle`, `music/songrequest/toggle`, `music/status`, `music/toggle_pause`, `music/volume`, `music/volume_relative`, `music/song-requests/remove`, `music/song-requests`
- **Neopixel** (3): `neopixel/color`, `neopixel/add`, `neopixel/remove`
- **Ollama** (7): `ollama/changemodel`, `ollama/contextsize`, `ollama/direct`, `ollama/external`, `ollama/restart`, `ollama/toggle`, `ollama/vulkan/install`
- **Overlay** (21): `ads`, `overlay/custom-style/download-compiled`, `overlay/custom-style/download`, `theme/edit_color`, `overlay/fonts/download`, `overlay/fonts/delete`, `overlay/fonts`, `overlay/create_folder`, `overlay/custom-style/delete`, `overlay/custom-style/exists`, `overlay/custom-style`, `overlay/custom-style/list`, `overlay/custom-style/save`, `overlay/delete`, `overlay/edit`, `overlay/list`, `overlay/move`, `overlay/read`, `overlay/play_sound`, `toggle_element`, `overlay/test_mode`
- **Recovery** (2): `recovery/compress_assets`, `recovery/remove_event`
- **RotatingScene** (10): `rotating_scene/delete`, `rotating_scene/edit`, `rotating_scene/exists`, `rotating_scene/list`, `rotating_scene/move`, `rotating_scene/read`, `rotating_scene/runtime`, `rotating_scene/start`, `rotating_scene/status`, `rotating_scene/stop`
- **Settings** (3): `settings/get`, `settings/save`, `settings/touch_wallpaper`
- **Sources** (3): `sources/add`, `sources/refresh`, `sources/save`
- **Steam** (1): `integrations/steam/api-key`
- **System** (10): `settings/language`, `system/restore/apply`, `system/restore/cancel`, `system/restore/state`, `speedtest`, `system/storage`, `system/update/all`, `system/update`, `system/update/refresh`, `system/update/state`
- **Users** (6): `users/balance`, `users/delete`, `users/get`, `users/list`, `users/reset-greetings`, `users/update`
- **Webcam** (6): `webcam/camera/add`, `webcam/camera/remove`, `webcam/camera/update`, `webcam`, `webcam/blur/install`, `webcam/blur/remove`
- **Wled** (2): `wled/add`, `wled/remove`
- **Yolobox** (2): `yolobox/execute`, `yolobox/toggle`
