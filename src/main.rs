mod internal;
mod cache;
pub mod abstracts;
pub mod config;
mod server;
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

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// Used by the existing REST and WebSocket status endpoints.
pub fn status() -> serde_json::Value { state::status() }

fn main() -> crate::abstracts::cache::CacheResult<()> {
    internal::runtime::main_pool()?.block_on(run())
}

async fn run() -> crate::abstracts::cache::CacheResult<()> {
    log::success(&format!("Starting Streamding Backend V{}...", VERSION));
    crate::internal::runtime::init();
    let config = Config::load()?;
    config::set_global(config.clone());
    initialize(&config).await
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

    state::set_stage("loading_web_components");
    let cloud = cloud::init()?;
    let mut servers = server::init(config)?;

    state::set_stage("loading_integrations");
    obs::init();
    integrations::emit_update().await;

    // Never blocks the boot: retries in the background until Postgres is up.
    database::currencies::init();
    internal::runtime::spawn(database::connect());
    reload::register("cloud", || Box::pin(async { if let Err(error) = cloud::connect(true).await { log::warn(&format!("cloud integration reload failed: {error:#}")); } }));
    reload::register("ollama", || Box::pin(ollama::init()));
    reload::register("postgres", || Box::pin(async { internal::runtime::spawn(database::connect()); }));

    state::set_stage("connecting_cloud");
    connection::init();
    if let Err(error) = cloud::connect(true).await { log::warn(&format!("cloud integration failed: {error:#}")); }

    state::set_stage("loading_variables");
    variables::init().await;

    state::set_stage("initializing_macros");
    macros::init().await;
    overlay::register_tasks();
    system::power::register_task();
    obs::register_task();
    macros::register_task(media::macro_task::MediaMacroTask);
    macros::register_task(music::macro_task::MusicMacroTask);
    macros::register_task(ollama::macro_task::OllamaMacroTask);
    rotating_scene::register_task();
    led::wled::register_task();
    led::neopixel::register_task();
    yolobox::macro_task::register_task();
    music::init();
    reload::register("macros", || Box::pin(macros::store::load()));
    reload::register("game info", || Box::pin(async { overlay::theme::fetch().await; overlay::theme::push(); }));
    reload::register("obs", || Box::pin(obs::connect()));
    reload::register("obs browsers", || Box::pin(obs::reload_default_browsers()));

    state::set_stage("starting_ollama");
    ollama::init().await;

    state::set_stage("loading_system_components");
    let system_updater = system::init().await?;

    state::set_stage("starting_twitch_bot");
    let mut twitch = match twitch::init(config) {
        Ok(handle) => handle,
        Err(error) => {
            servers.shutdown().await?;
            return Err(error.into());
        }
    };

    // OBS is optional: failing to connect only means it is retried every 5 seconds.
    state::set_stage("connecting_obs");
    obs::connect().await;

    state::set_stage("connecting_yolobox");
    log::regular("connect yolobox");
    yolobox::init();
    yolobox::connect().await;
    reload::register("yolobox", || Box::pin(yolobox::connect()));

    state::set_stage("fetching_game_info");
    overlay::theme::fetch().await;
    overlay::theme::push();
    category::register_replay();
    category::emit_update();
    // TS `initialSend("notify_service_reload", {})`: a new panel starts without a pending reload.
    server::registry::register_replay("notify_service_reload", || vec![serde_json::json!({})]);
    overlay::theme::register_context();

    state::set_stage("starting_schedulers");
    overlay::init();
    interactions::init();
    twitch::commands::init().await;
    twitch::clips::start_scheduler();
    reload::register("streamer clips", || Box::pin(twitch::clips::init()));
    giveaway::start_scheduler();
    let neopixel_heartbeat = led::neopixel::start_heartbeat();
    yolobox::start_heartbeat();

    state::set_stage("sending_default_wled_colors");
    log::regular("activate configured wled lamps");
    led::wled::set_led_color(&serde_json::json!({})).await;

    state::set_stage("starting_audio");
    log::regular("load audio outputs");
    // The cable sinks must exist before the audio routing is restored.
    audio::cable_runtime::init().await;
    audio::init().await;

    update::init();
    internal::runtime::spawn(webcam::init());

    state::set_stage("reading_assets_folder");
    overlay::assets::load().await;
    overlay::assets::emit_update().await;
    state::set_stage("starting_watchers");
    media::init_watcher();
    reload::register("assets", || Box::pin(overlay::assets::load()));

    system::storage::emit_update();

    state::set_stage("starting_neopixel");
    led::neopixel::init().await;
    reload::register("neopixel", || Box::pin(led::neopixel::init()));

    state::set_stage("loading_tts_voices");
    tts::init();
    tts::fetch_voices().await;

    state::set_stage("updating_obs_filters");
    sources::update().await;

    state::set_stage("starting_auto_macros");
    macros::auto::init();
    macros::auto::start();
    reload::register("auto macros", || Box::pin(async { macros::auto::init(); }));

    state::set_stage("loading_scene_rotations");
    rotating_scene::init();
    system::speedtest::init();

    state::set_stage("starting_music_player");
    music::load_config();
    music::start_player(true).await;

    state::set_stage("updating_event_index");
    events::update_configured_index().await;
    reload::register("event index", || Box::pin(async { events::update_configured_index().await; }));

    log::success("backend is ready");
    server::registry::notify("notify_reload_update", serde_json::json!({"finished": true}));
    state::set_ready(true);
    state::set_stage("finished");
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

    state::set_ready(false);
    state::set_stage("stopping");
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
    servers.shutdown().await?;
    state::set_stage("stopped");
    Ok(())
}
