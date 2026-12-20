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

Ported: interaction queue and APIs (`interactions/`), EventSub WebSocket transport (`twitch/eventsub.rs`: welcome, subscribe, keepalive timeout, reconnect with drain, dedupe, backoff), event runtime with limits/cooldown (`twitch/events.rs`), events **follow, stream online/offline, ban/unban, moderator/vip add/remove, ad break, cheer** (data-driven table `EVENTS` in `twitch/events.rs`: Twitch field → Twurple property mapping, checked against the Twurple getters). Verified with a mock EventSub server; **not verified against live Twitch** (stored tokens are expired).

Open `PORT-LINK`s (grep for them): `overlay` (alerts, strip_emotes/urls, shield mode, slot held until the alert finished, asset-only events), `database` (`${user}`/`${gifter}` objects, `awardEventRewards`, moderator/VIP permission updates, stream/category data refresh).
Not ported: the other event_sub/* handlers (channel update, user update, shield, chat message/announcement/delete, channel points, polls, predictions, hype train, goals, charity, shared chat), sub/sub gift/community sub/raid, chat/command handling, simulation fields (EventHelper), `registerEvents` affiliate gating.
Known gap: the registry keeps one snapshot per method; TS keys `notify_obs_scene_update_named` / `notify_obs_audio_update_named` per connection.

## Twitch migration checklist

Twitch-scope (port): `Auth.ts` refresh · `PermissionHelper` (clients/twitch/helper) · `TwitchDataHelper` · `TwitchUserInfoHelper` / `TwitchUserVariableHelper` (`${user}`) · `ShieldHelper` (+ shield_mode events/API) · affiliate gating (`isAffiliateOrPartner`) · `TwitchSubscriptionDurationHelper` · `TwitchAccessRequirementHelper` · `MessageEventLinkHelper` · `CommunitySubGiftHelper` · `TwitchUserListHelper` · `CommandHelper` · chat ingress (`Client.registerBotEvents`, MessageEvent, sub/gift/community sub/raid) · `BaseCommand` · `TwitchCommands.ts` · `api/Command/*` · `CommandMacroTask` · remaining event_sub rows · `api/Twitch/*`.

Other subsystem (PORT-LINK, not ported): `CurrencyHelper`/`UserDatabaseHelper`/`DatabaseHelper` (database), `AlertHelper`/`AssetHelper`/`EmojiHelper`/`TTShelper`/`GameHelper` (overlay/audio), `MusicHelper`, `GiveawayHelper`, `ChannelPointHelper` (channel points, 1356 lines: own slice), `CategoryLibraryHelper`, `SchedulerHelper`, `WorkerHelper`.
