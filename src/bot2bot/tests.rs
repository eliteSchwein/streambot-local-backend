use super::*;
use crate::{abstracts::macro_task::TaskFuture, config::integrations::{TEST_PATH, TEST_SERIAL as INTEGRATIONS_SERIAL}};
use std::time::Duration;

/// Collects the variables of the macros that ran.
static RUNS: Mutex<Vec<Value>> = Mutex::new(Vec::new());

struct RecordTask;
impl MacroTask for RecordTask {
    fn channel(&self) -> &'static str { "bot2bot_record" }
    fn handle<'a>(&'a self, _method: &'a str, _data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move { RUNS.lock().unwrap().push(variables.to_value()); Ok(()) })
    }
}

fn setup(rules: Value) {
    macros::register_task(RecordTask);
    RUNS.lock().unwrap().clear();
    state().received.clear();
    state().ids.clear();
    state().presence = Presence::default();
    set_peers(&json!([{"instance_id": "id-b", "name": "Bot B", "online": true}, {"instance_id": "id-c", "name": "Bot C", "online": false}, {"name": "no id"}]));
    state().rules = vec![("id-b".into(), Rules::from_value(&rules))];
}

fn cleanup() {
    set_peers(&Value::Null);
    let mut state = state();
    state.rules.clear();
    state.received.clear();
    state.ids.clear();
    state.lan.clear();
    state.presence = Presence::default();
}

fn add_macro(name: &str, extra: Value) {
    let mut config = json!({"tasks": [{"channel": "bot2bot_record", "method": "run"}]});
    config.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
    macros::store::insert(name.into(), config);
}

fn message(kind: &str, payload: Value) -> Value { json!({"type": "bot2bot_message", "id": uuid::Uuid::new_v4().to_string(), "from": {"instance_id": "id-b", "name": "Bot B"}, "kind": kind, "hops": 0, "payload": payload}) }

async fn runs(count: usize) -> Vec<Value> {
    for _ in 0..100 {
        if RUNS.lock().unwrap().len() >= count { break; }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    RUNS.lock().unwrap().clone()
}

#[tokio::test]
async fn an_allowed_macro_runs_and_cannot_be_given_variables_of_this_bot() {
    let _serial = TEST_SERIAL.lock().await;
    setup(json!({"allowed_macros": ["b2b_wave"]}));
    add_macro("b2b_wave", json!({}));
    add_macro("b2b_secret", json!({}));

    receive(&message("macro", json!({"macro": "b2b_wave", "variables": {"text": "hi", "command": "evil"}}))).await.unwrap();
    let ran = runs(1).await;
    assert_eq!(ran.len(), 1);
    assert_eq!((ran[0]["bot2bot"]["from"].clone(), ran[0]["bot2bot"]["variables"]["text"].clone()), (json!("Bot B"), json!("hi")));
    assert!(ran[0].get("command").is_none());

    assert!(receive(&message("macro", json!({"macro": "b2b_secret"}))).await.unwrap_err().contains("not allowed"));
    // Same request from a bot without rules, and from nobody.
    for from in [json!({"instance_id": "id-c", "name": "Bot B"}), json!({"name": "Bot B"})] {
        let mut other = message("macro", json!({"macro": "b2b_wave"}));
        other["from"] = from;
        assert!(receive(&other).await.is_err());
    }
    assert_eq!(runs(1).await.len(), 1);
    cleanup();
}

#[tokio::test]
async fn an_event_runs_with_its_fields_and_is_not_sent_back() {
    let _serial = TEST_SERIAL.lock().await;
    setup(json!({"allowed_events": ["event_music_b2b"], "forward_events": ["event_music_b2b"]}));
    add_macro("event_music_b2b", json!({"bypass_interaction_queue": true}));
    receive(&message("event", json!({"event": "event_music_b2b", "variables": {"title": "Song", "bot2bot": {"hops": 0, "from": "fake"}}}))).await.unwrap();
    let ran = runs(1).await;
    assert_eq!((ran[0]["title"].clone(), ran[0]["bot2bot"]["from"].clone()), (json!("Song"), json!("Bot B")));
    assert!(receive(&message("event", json!({"event": "event_music_other"}))).await.is_err());
    cleanup();
}

#[tokio::test]
async fn alerts_need_the_permission_and_some_content() {
    let _serial = TEST_SERIAL.lock().await;
    setup(json!({}));
    assert!(receive(&message("alert", json!({"message": "hi"}))).await.unwrap_err().contains("not allowed"));
    setup(json!({"allow_alerts": true}));
    assert!(receive(&message("alert", json!({}))).await.unwrap_err().contains("no asset and no message"));
    assert!(receive(&message("alert", json!({"asset": "b2b_no_such_asset"}))).await.unwrap_err().contains("does not exist"));
    // Macros and media are chosen by the assets of this bot only.
    let fields = alert_fields(&json!({"message": "hi", "duration": 5, "speak": null, "start_macros": ["x"], "video": "x.mp4"}));
    assert_eq!(Value::Object(fields), json!({"message": "hi", "duration": 5}));
    cleanup();
}

#[test]
fn bots_are_addressed_by_id_or_name() {
    let _serial = TEST_SERIAL.blocking_lock();
    setup(json!({}));
    for all in [Value::Null, json!("all"), json!(["all"])] { assert_eq!(target(&all), Ok(None), "{all}"); }
    assert_eq!(target(&json!("Bot B")), Ok(Some(vec!["id-b".into()])));
    assert_eq!(target(&json!(["id-b", "Bot C"])), Ok(Some(vec!["id-b".into(), "id-c".into()])));
    for wrong in [json!(""), json!(" "), json!([]), json!("${target}"), json!(["id-b", "nobody"])] { assert!(target(&wrong).is_err(), "{wrong}"); }
    cleanup();
}

#[test]
fn answers_count_their_hops_and_stop() {
    let _serial = TEST_SERIAL.blocking_lock();
    setup(json!({}));
    assert_eq!((next_hops(None), next_hops(Some(&json!({"hops": 0}))), next_hops(Some(&json!({"hops": u64::MAX})))), (0, 1, u64::MAX));
    assert!(send("macro", "a", json!({}), None, MAX_HOPS).unwrap_err().contains("trigger each other"));
}

/// The next song a remote macro starts is a new event without an origin: it still counts as an answer.
#[tokio::test]
async fn what_a_message_sets_off_counts_as_an_answer() {
    let _serial = TEST_SERIAL.lock().await;
    setup(json!({"allowed_macros": ["b2b_loop"]}));
    add_macro("b2b_loop", json!({}));
    let mut incoming = message("macro", json!({"macro": "b2b_loop"}));
    incoming["hops"] = json!(1);
    assert!(receive(&message("macro", json!({"macro": "not_allowed"}))).await.is_err());
    assert_eq!(next_hops(None), 0, "a refused message sets nothing off");
    receive(&incoming).await.unwrap();
    assert_eq!(next_hops(None), 2);
    assert_eq!(next_hops(Some(&json!({"hops": 0}))), 2);
    state().received = vec![(Instant::now().checked_sub(ANSWER_WINDOW).unwrap(), 2)];
    assert_eq!(next_hops(None), 0);
    cleanup();
}

#[test]
fn alerts_of_other_bots_are_made_safe() {
    for (duration, safe) in [(json!(1e300), json!(300)), (json!(-5), json!(1)), (json!("20"), json!(20)), (json!("tts"), json!("tts")), (json!("soon"), Value::Null)] {
        assert_eq!(safe_alert(&json!({"message": "hi", "duration": duration}))["duration"], safe, "{duration}");
    }
    assert_eq!(safe_alert(&json!({"message": "${secret}"}))["message"], "$ {secret}");
}

#[tokio::test]
async fn a_message_passed_on_too_often_is_ignored() {
    let _serial = TEST_SERIAL.lock().await;
    setup(json!({"allow_alerts": true}));
    let mut looped = message("alert", json!({"message": "hi"}));
    looped["hops"] = json!(MAX_HOPS);
    assert!(receive(&looped).await.unwrap_err().contains("too often"));
    cleanup();
}

#[test]
fn messages_are_checked_before_they_are_sent() {
    assert_eq!(build("macro", &json!({"macro": " wave ", "variables": {"a": 1}, "to": "x"})), Ok(("wave".into(), json!({"macro": "wave", "variables": {"a": 1}}))));
    let (name, payload) = build("event", &json!({"event": "event_music_start", "variables": {"eventUuid": "u", "interactionUuid": "i", "title": "t"}})).unwrap();
    assert_eq!((name.as_str(), payload), ("event_music_start", json!({"event": "event_music_start", "variables": {"title": "t"}})));
    for (kind, data) in [("macro", json!({})), ("alert", json!({"speak": true})), ("event", json!({"event": "event_kofi"})), ("event", json!({"event": "event_twitch_message"})), ("shell", json!({}))] {
        assert!(build(kind, &data).is_err(), "{kind} {data}");
    }
}

#[tokio::test]
async fn rules_are_saved_and_outlive_the_cloud_connection() {
    let _serial = TEST_SERIAL.lock().await;
    let _integrations = INTEGRATIONS_SERIAL.lock().await;
    let path = std::env::temp_dir().join(format!("streambot-bot2bot-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&path, json!({"cloud": {"enabled": false}}).to_string()).unwrap();
    *TEST_PATH.lock().unwrap() = Some(path.clone());
    setup(json!({}));

    let view = save_peer(&json!({"id": "id-b", "name": "spoofed", "allow_alerts": true, "allowed_macros": ["wave"]})).await.unwrap();
    assert_eq!((view["peers"][0]["name"].clone(), view["peers"][0]["allow_alerts"].clone()), (json!("Bot B"), json!(true)));
    assert!(save_peer(&json!({"id": "unknown", "allow_alerts": true})).await.is_err());

    // The sound has its own settings: neither request touches those of the other.
    save_audio(&json!({"id": "id-b", "refuse_audio": true})).await.unwrap();
    assert!(save_audio(&json!({"id": "id-b", "send_microphones": ["not-there"]})).await.is_err());
    let view = save_peer(&json!({"id": "id-b", "allow_alerts": true, "allowed_macros": ["wave"]})).await.unwrap();
    assert_eq!((view["peers"][0]["refuse_audio"].clone(), view["peers"][0]["allow_alerts"].clone()), (json!(true), json!(true)));

    set_peers(&Value::Null);
    state().rules.clear();
    init().await;
    let view = state().view();
    assert_eq!((view["peers"][0]["id"].clone(), view["peers"][0]["name"].clone(), view["peers"][0]["online"].clone(), view["peers"][0]["known"].clone()), (json!("id-b"), json!("Bot B"), json!(false), json!(false)));
    assert_eq!(state().rules("id-b").allowed_macros, ["wave"]);
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(stored["cloud"], json!({"enabled": false}));

    let view = store(|peers| { peers.remove("id-b"); }).await.unwrap();
    assert_eq!(view["peers"], json!([]));
    *TEST_PATH.lock().unwrap() = None;
    std::fs::remove_file(&path).unwrap();
    cleanup();
}

fn lan_peer(lan_id: &str, id: &str, online: bool) -> LanPeer { LanPeer { lan_id: lan_id.into(), id: id.into(), name: format!("Lan {lan_id}"), online, problem: String::new() } }

#[test]
fn the_local_network_comes_first_and_the_cloud_gets_the_rest() {
    let _serial = TEST_SERIAL.blocking_lock();
    setup(json!({}));
    let ways = |to: Target| { let (direct, cloud) = state().route(&to); (direct.into_iter().map(|peer| peer.lan_id).collect::<Vec<_>>(), cloud) };
    assert_eq!(ways(None), (vec![], Some(None)));

    // id-b is paired as well, l2 is not in the cloud, l3 is offline.
    state().lan = vec![lan_peer("l1", "id-b", true), lan_peer("l2", "l2", true), lan_peer("l3", "l3", false)];
    assert_eq!(ways(None), (vec!["l1".into(), "l2".into()], None));
    assert_eq!(ways(Some(vec!["id-b".into(), "id-c".into(), "l3".into()])), (vec!["l1".into(), "l3".into()], Some(Some(vec!["id-c".into()]))));
    // Paired but offline there: the cloud knows it.
    state().lan[0].online = false;
    assert_eq!(ways(Some(vec!["id-b".into()])), (vec![], Some(Some(vec!["id-b".into()]))));
    assert_eq!(ways(None), (vec!["l2".into()], Some(Some(vec!["id-b".into()]))));
    for (bot, id) in [("l1", "id-b"), ("Lan l2", "l2"), ("Bot B", "id-b")] { assert_eq!(target(&json!(bot)), Ok(Some(vec![id.into()])), "{bot}"); }

    let view = state().view();
    let listed: Vec<Value> = view["peers"].as_array().unwrap().iter().map(|peer| json!([peer["id"], peer["online"], peer["known"], peer["cloud"], peer["lan"]["online"]])).collect();
    assert_eq!(json!(listed), json!([["id-b", true, true, true, false], ["id-c", false, true, true, null], ["l2", true, true, false, true], ["l3", false, true, false, false]]));
    cleanup();
}

#[tokio::test]
async fn a_message_that_arrives_twice_runs_once() {
    let _serial = TEST_SERIAL.lock().await;
    setup(json!({"allowed_macros": ["b2b_twice"]}));
    add_macro("b2b_twice", json!({}));
    let first = message("macro", json!({"macro": "b2b_twice"}));
    receive(&first).await.unwrap();
    assert!(receive(&first).await.unwrap_err().contains("already"));
    receive(&message("macro", json!({"macro": "b2b_twice"}))).await.unwrap();
    runs(2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(RUNS.lock().unwrap().len(), 2);
    cleanup();
}

#[tokio::test]
async fn the_rules_follow_a_bot_into_the_cloud_and_keep_the_pairings() {
    let _serial = TEST_SERIAL.lock().await;
    let _integrations = INTEGRATIONS_SERIAL.lock().await;
    let path = std::env::temp_dir().join(format!("streambot-bot2bot-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&path, json!({"bot2bot": {"lan": {"id": "me", "bots": []}}}).to_string()).unwrap();
    *TEST_PATH.lock().unwrap() = Some(path.clone());
    setup(json!({}));
    set_lan(vec![lan_peer("l1", "l1", true)]);
    save_peer(&json!({"id": "l1", "allow_alerts": true})).await.unwrap();
    set_lan(vec![lan_peer("l1", "cloud-1", true)]);
    for _ in 0..100 {
        if state().rules("cloud-1").allow_alerts { break; }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(state().rules("cloud-1").allow_alerts && !state().rules("l1").allow_alerts);
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(stored["bot2bot"]["lan"]["id"], "me");
    assert!(stored["bot2bot"]["peers"].get("l1").is_none());
    *TEST_PATH.lock().unwrap() = None;
    std::fs::remove_file(&path).unwrap();
    cleanup();
}

#[tokio::test]
async fn an_unstable_stream_of_another_bot_needs_no_permission() {
    let _serial = TEST_SERIAL.lock().await;
    setup(json!({}));
    add_macro(watch::BITRATE_UNSTABLE, json!({"bypass_interaction_queue": true}));
    let variables = json!({"bitrateKbps": 900, "bot": "someone else", "remote": false});
    receive(&message("event", json!({"event": watch::BITRATE_UNSTABLE, "variables": variables}))).await.unwrap();
    let ran = runs(1).await;
    assert_eq!((ran[0]["bitrateKbps"].clone(), ran[0]["bot"].clone(), ran[0]["botId"].clone(), ran[0]["remote"].clone()), (json!(900), json!("Bot B"), json!("id-b"), json!(true)));
    // Whether a bot is connected is only what this one sees itself.
    assert!(receive(&message("event", json!({"event": watch::CONNECTED}))).await.unwrap_err().contains("not allowed"));
    cleanup();
}

#[test]
fn a_bot_is_connected_while_one_way_works() {
    let _serial = TEST_SERIAL.blocking_lock();
    setup(json!({}));
    let start = Instant::now();
    let changes = |after: u64| watch::changes(&mut state(), start + Duration::from_secs(after)).into_iter().map(|change| (change.id, change.connected, change.reason)).collect::<Vec<_>>();
    assert_eq!(changes(0), [("id-b".into(), true, String::new())]);
    state().lan = vec![lan_peer("l1", "id-b", true)];
    set_peers(&Value::Null);
    assert!(changes(1).is_empty() && changes(100).is_empty(), "still there on the local network");
    state().lan[0].online = false;
    state().lan[0].problem = "not reachable".into();
    assert!(changes(101).is_empty());
    assert_eq!(changes(120), [("id-b".into(), false, "not reachable".into())]);
    cleanup();
}
