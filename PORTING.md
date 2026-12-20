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
Known gap: the registry keeps one snapshot per method; TS keys `notify_obs_scene_update_named` / `notify_obs_audio_update_named` per connection.

## Twitch migration checklist

Remaining Twitch-scope: other `channel.chat.notification` notices (gift upgrades, pay it forward, bits badge) · `RandomClipsMediaApi` (overlay) · event index/simulation (EventHelper).

Other subsystem (PORT-LINK, not ported): `CurrencyHelper`/`UserDatabaseHelper`/`DatabaseHelper` (database), `AlertHelper`/`AssetHelper`/`EmojiHelper`/`TTShelper`/`GameHelper` (overlay/audio), `MusicHelper`, `GiveawayHelper`, `ChannelPointHelper` (channel points, 1356 lines: own slice), `CategoryLibraryHelper`, `SchedulerHelper`, `WorkerHelper`.

Deviations from TS (deliberate): gift bombs are correlated by `community_gift_id`, not timing; a gifted sub no longer stores months under the gifter's id (Twurple's `userId` quirk is kept in the event object); `twitch_poll`/`twitch_prediction` hold the event (TS stored `{}`); charity `amount`/`currentAmount`/`targetAmount` expose their values (TS macros saw `{}`); `${event.months}` of a gift is the gifted duration (EventSub has no recipient total); the current category for `channel.update` is tracked in `events/channel.rs` (TS: GameHelper); the `result` of moderation/chat-setting APIs is the Helix `data[0]` (TS serialised the Twurple object to `{}`); `twitch_eventsub_status` reports the single control-account socket (TS: one per authorised user); macro `twitch: poll` end always sends TERMINATED, exactly as TS effectively did (it passed text where Twurple wants a boolean); channel point `toggle` keeps TS's inverted `enable`/`disable` states (the panel is written against them); `channel_points/delete` answers with the result fields (TS forgot to await it and said only `okay`); the category library selectors (`channel_points`, `blocked_channel_points`) and point assets/alerts wait for their ports; macro user lookups skip the extra stream call for `gameName`; random-clip macro methods and clip caching wait for the overlay.
