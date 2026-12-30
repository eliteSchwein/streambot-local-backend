mod internal;
mod cache;
pub mod abstracts;
pub mod config;
mod server;
mod mcp;
mod twitch;
mod system;
mod locale;
mod text;
mod macros;
mod overlay;
mod category;
mod events;
mod sources;
mod connection;
mod bot2bot;
mod cloud;
mod audio;
mod cava;
mod media;
mod music;
mod giveaway;
mod tts;
mod led;
mod ollama;
mod rotating_scene;
mod dashboard_cards;
mod update;
mod webcam;
mod yolobox;
mod database;
mod website;
mod interactions;
mod variables;
mod reload;
mod obs;
mod integrations;

use crate::{config::Config, internal::{log, state}};
use std::time::Duration;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const STARTUP_CONNECTION_TIMEOUT: Duration = Duration::from_secs(8);

// Used by the existing REST and WebSocket status endpoints.
pub fn status() -> serde_json::Value { state::status() }

fn main() -> crate::abstracts::cache::CacheResult<()> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    if mode.as_ref().is_some_and(|arg| arg == "--webcam-xdna-test") {
        let options: Vec<String> = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
        return webcam::test_xdna(&options).map_err(|error| std::io::Error::other(format!("{error:#}")).into());
    }
    if mode.is_some_and(|arg| arg == "--webcam-blur-worker") {
        let config = args.next().ok_or_else(|| std::io::Error::other("missing blur worker configuration"))?;
        if let Err(error) = webcam::run_blur_worker(&config) {
            let message = format!("{error:#}");
            eprintln!("STATUS {}", serde_json::json!({"state": "error", "error": message}));
            return Err(std::io::Error::other(message).into());
        }
        return Ok(());
    }
    internal::runtime::main_pool()?.block_on(run())
}

async fn run() -> crate::abstracts::cache::CacheResult<()> {
    log::success(&format!("Starting Streamding Backend V{}...", VERSION));
    crate::internal::runtime::init();
    let config = Config::load()?;
    config::set_global(config.clone());
    initialize(&config).await
}

/// Waits for a component loading in the background; a panic inside it marks the component as failed.
async fn join_boot_task<T>(id: &'static str, task: tokio::task::JoinHandle<T>) {
    if let Err(error) = task.await {
        state::failed(id);
        log::warn(&format!("{id} boot task failed: {error}"));
    }
}

async fn finish_connection_startup(id: &'static str) {
    if connection::wait_ready(id, STARTUP_CONNECTION_TIMEOUT).await {
        state::loaded(id);
    } else {
        state::failed(id);
        log::warn(&format!("{id} did not connect during startup"));
    }
}

async fn initialize(config: &Config) -> crate::abstracts::cache::CacheResult<()> {
    state::reset();
    // The servers come up before the slow parts so `/api/status` answers while booting; the
    // cache and the settings are what their handlers need first.
    cache::init(config).await?;
    // Keep the watcher alive until all services have stopped.
    let _configuration = config::init().await?;
    config::settings::load();
    cava::init();
    giveaway::init().await;
    reload::init();
    config::api::emit_update();
    server::registry::notify("notify_settings_update", config::settings::get());

    bot2bot::init().await;
    let cloud = cloud::init()?;
    let mut servers = server::init(config)?;
    let mcp = mcp::start(config.server.mcpport);

    obs::init();
    integrations::emit_update().await;

    // Audio sinks can take several seconds to settle. The music player needs audio initialized.
    log::regular("load audio outputs");
    let audio_init = internal::runtime::spawn(state::track("audio", async {
        // The cable sinks must exist before the audio routing is restored.
        audio::cable_runtime::init().await;
        if let Err(error) = bot2bot::audio::sync_devices().await { log::warn(&format!("audio outputs of other bots not ready: {error}")); }
        audio::init().await;
        bot2bot::audio::start();
    }));

    // Never blocks the boot: retries in the background until Postgres is up.
    database::currencies::init();
    internal::runtime::spawn(database::connect());
    reload::register("cloud", || Box::pin(async { if let Err(error) = cloud::connect(true).await { log::warn(&format!("cloud integration reload failed: {error:#}")); } }));
    reload::register("bot2bot", || Box::pin(bot2bot::init()));
    reload::register("ollama", || Box::pin(ollama::init()));
    reload::register("postgres", || Box::pin(async { internal::runtime::spawn(database::connect()); }));

    connection::init();
    let cloud_connection = internal::runtime::spawn(async {
        state::loading("cloud");
        match cloud::connect(true).await {
            Ok(_) if connection::all()["cloud"]["enabled"] == true => finish_connection_startup("cloud").await,
            Ok(_) => state::loaded("cloud"),
            Err(error) => {
                state::failed("cloud");
                log::warn(&format!("cloud integration failed: {error:#}"));
            }
        }
    });

    state::track("variables", variables::init()).await;

    state::track("macros", macros::init()).await;
    overlay::register_tasks();
    system::power::register_task();
    obs::register_task();
    macros::register_task(media::macro_task::MediaMacroTask);
    macros::register_task(music::macro_task::MusicMacroTask);
    macros::register_task(ollama::macro_task::OllamaMacroTask);
    rotating_scene::register_task();
    bot2bot::register_task();
    bot2bot::start_watching();
    led::wled::register_task();
    led::neopixel::register_task();
    yolobox::macro_task::register_task();
    music::init();
    dashboard_cards::load();
    reload::register("macros", || Box::pin(macros::store::load()));
    reload::register("dashboard cards", || Box::pin(async { dashboard_cards::load(); }));
    reload::register("game info", || Box::pin(async { overlay::theme::fetch().await; overlay::theme::push(); }));
    reload::register("obs", || Box::pin(obs::connect()));
    reload::register("obs browsers", || Box::pin(obs::reload_default_browsers()));

    state::set_dashboard_ready(true);
    state::track("ollama", ollama::init()).await;

    state::loading("system");
    let system_updater = system::init().await.inspect_err(|_| state::failed("system"))?;
    state::loaded("system");

    state::loading("twitch");
    let mut twitch = match twitch::init(config) {
        Ok(handle) => handle,
        Err(error) => {
            state::failed("twitch");
            servers.shutdown().await?;
            return Err(error.into());
        }
    };
    // Twitch continues retrying after startup if its first connection takes too long.
    let twitch_connection = internal::runtime::spawn(finish_connection_startup("twitch"));

    // OBS retries failed connections in the background. Its first attempt can run alongside startup.
    let obs_connection = internal::runtime::spawn(state::track("obs", obs::connect()));

    log::regular("connect yolobox");
    state::loading("yolobox");
    yolobox::init();
    yolobox::connect().await;
    state::loaded("yolobox");
    reload::register("yolobox", || Box::pin(yolobox::connect()));

    state::loading("game_info");
    overlay::theme::fetch().await;
    overlay::theme::push();
    category::register_replay();
    category::emit_update();
    // TS `initialSend("notify_service_reload", {})`: a new panel starts without a pending reload.
    server::registry::register_replay("notify_service_reload", || vec![serde_json::json!({})]);
    overlay::theme::register_context();
    state::loaded("game_info");

    state::loading("schedulers");
    overlay::init();
    interactions::init();
    twitch::commands::init().await;
    twitch::clips::start_scheduler();
    reload::register("streamer clips", || Box::pin(twitch::clips::init()));
    giveaway::start_scheduler();
    let neopixel_heartbeat = led::neopixel::start_heartbeat();
    yolobox::start_heartbeat();
    state::loaded("schedulers");

    log::regular("activate configured wled lamps");
    state::track("wled", led::wled::set_led_color(&serde_json::json!({}))).await;

    update::init();
    internal::runtime::spawn(webcam::init());

    state::loading("assets");
    overlay::assets::load().await;
    overlay::assets::emit_update().await;
    media::init_watcher();
    reload::register("assets", || Box::pin(overlay::assets::load()));
    system::storage::emit_update();
    state::loaded("assets");
    // Needs the macros and assets: rebuilt next to the remaining components and joined before "ready".
    let event_index = internal::runtime::spawn(state::track("event_index", events::update_configured_index()));

    state::loading("neopixel");
    led::neopixel::init().await;
    reload::register("neopixel", || Box::pin(led::neopixel::init()));
    state::loaded("neopixel");

    let tts_voices = internal::runtime::spawn(state::track("tts", async {
        tts::init();
        tts::fetch_voices().await;
    }));

    join_boot_task("obs", obs_connection).await;
    state::track("obs_filters", sources::update()).await;

    state::loading("auto_macros");
    macros::auto::init();
    macros::auto::start();
    reload::register("auto macros", || Box::pin(async { macros::auto::init(); }));
    rotating_scene::init();
    system::speedtest::init();
    state::loaded("auto_macros");

    join_boot_task("audio", audio_init).await;

    state::loading("music_player");
    music::load_config();
    music::start_player(true).await;
    state::loaded("music_player");

    join_boot_task("tts", tts_voices).await;
    join_boot_task("event_index", event_index).await;
    join_boot_task("cloud", cloud_connection).await;
    join_boot_task("twitch", twitch_connection).await;
    reload::register("event index", || Box::pin(async { events::update_configured_index().await; }));

    log::success("backend is ready");
    server::registry::notify("notify_reload_update", serde_json::json!({"finished": true}));
    state::set_ready(true);
    // The cloud connected early during boot; send the now complete state.
    cloud::sync_moderators();
    cloud::send_snapshot();
    obs::reload_default_browsers().await;
    reload::lifecycle("event_system_poweron").await;

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        signal = tokio::signal::ctrl_c() => {
            signal?;
            log::notice("Shutdown requested");
        }
        _ = terminate.recv() => {
            log::notice("Shutdown requested (SIGTERM)");
        }
        exited = servers.wait_for_exit() => {
            match exited {
                Some((name, Ok(()))) => log::warn(&format!("{name} server stopped unexpectedly")),
                Some((name, Err(error))) => log::error(&format!("{name} server failed: {error}")),
                None => log::warn("Server threads stopped"),
            }
        }
        exited = twitch.wait_for_exit() => {
            log::warn(&format!("Twitch worker stopped unexpectedly: {exited:?}"));
        }
    }

    state::set_dashboard_ready(false);
    state::set_ready(false);
    reload::lifecycle("event_system_poweroff").await;
    // Stop workers before dropping config/cache resources.
    system_updater.abort();
    neopixel_heartbeat.abort();
    led::neopixel::shutdown().await;
    // The camera pipelines own child processes: stop them before the runtime goes away.
    webcam::shutdown().await;
    cloud.shutdown().await?;
    ollama::shutdown().await;
    twitch.shutdown().await?;
    if let Some(mcp) = mcp { mcp.shutdown().await; }
    servers.shutdown().await?;
    Ok(())
}
