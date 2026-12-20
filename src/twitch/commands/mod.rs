//! Chat commands (TS clients/twitch/TwitchCommands.ts + commands/* + the matching that
//! `@twurple/easy-bot` did over IRC).
//!
//! Commands arrive as EventSub `channel.chat.message` events. A command is `!name` (or an alias,
//! case-sensitive) at the start of the message, optionally after the `@user` a reply starts with.
//! The rest of the words are its parameters. Matching and cooldowns follow easy-bot: cooldowns
//! start when a command matches, before any permission check.
use super::client;
use crate::internal::{log, runtime};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::{collections::HashMap, sync::{Arc, Mutex, RwLock}, time::{Duration, Instant}};

pub mod api;
pub mod builtin;
pub mod config;
pub mod files;
pub mod params;
pub mod state;

const PREFIX: &str = "!";

/// What a command handler knows about the message (TS `BotCommandContext`).
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub broadcaster_id: String,
    pub broadcaster_name: String,
    pub user_id: String,
    pub user_name: String,
    pub user_display_name: String,
    pub message_id: String,
    pub text: String,
    /// `subscriber` / `founder` badge info: the cumulative months (TS `userInfo.badgeInfo`).
    pub badge_info: HashMap<String, String>,
    /// Names of the Twitch emotes in the text (what TS derived from the IRC emote offsets).
    pub emote_names: Vec<String>,
    /// Login of the user a reply answers, if it is a reply.
    pub reply_to_login: Option<String>,
}

impl Context {
    /// From the `event` of an EventSub `channel.chat.message` notification.
    pub fn from_payload(payload: &Value) -> Self {
        let text = |key: &str| payload[key].as_str().unwrap_or_default().to_owned();
        let badge_info = payload["badges"].as_array().into_iter().flatten()
            .filter_map(|badge| Some((badge["set_id"].as_str()?.to_owned(), badge["info"].as_str().filter(|info| !info.is_empty())?.to_owned()))).collect();
        let emote_names = payload["message"]["fragments"].as_array().into_iter().flatten()
            .filter(|fragment| fragment["type"] == "emote").filter_map(|fragment| fragment["text"].as_str().map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned)).collect();
        Self {
            broadcaster_id: text("broadcaster_user_id"), broadcaster_name: text("broadcaster_user_login"),
            user_id: text("chatter_user_id"), user_name: text("chatter_user_login"), user_display_name: text("chatter_user_name"),
            message_id: text("message_id"), text: payload["message"]["text"].as_str().unwrap_or_default().to_owned(),
            badge_info, emote_names,
            reply_to_login: payload["reply"]["parent_user_login"].as_str().map(str::to_owned),
        }
    }

    /// Answers the message (TS `reply`): a Twitch reply to it, in the channel it was sent in.
    pub async fn reply(&self, message: &str) -> bool {
        match client() {
            Some(client) => client.reply(message, &self.message_id, Some(&self.broadcaster_id)).await,
            None => { log::warn("twitch reply skipped: twitch is not connected"); false }
        }
    }

    pub fn is_broadcaster(&self) -> bool { self.broadcaster_id == self.user_id }
}

pub type Run = Arc<dyn Fn(Vec<String>, Context) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct Command {
    pub name: String,
    pub aliases: Vec<String>,
    /// Seconds; 0 means no cooldown (TS: falsy).
    user_cooldown: f64,
    global_cooldown: f64,
    global_until: Mutex<HashMap<String, Instant>>,
    user_until: Mutex<HashMap<String, Instant>>,
    run: Run,
}

impl Command {
    pub fn new(name: &str, aliases: Vec<String>, user_cooldown: f64, global_cooldown: f64, run: Run) -> Self {
        Self { name: name.to_owned(), aliases, user_cooldown, global_cooldown, global_until: Default::default(), user_until: Default::default(), run }
    }

    /// easy-bot `BotCommand.match`: the first word is `!name`; returns the remaining words.
    fn matches(&self, line: &str) -> Option<Vec<String>> {
        let mut words = line.split(' ');
        let first = words.next()?.strip_prefix(PREFIX)?;
        (first == self.name || self.aliases.iter().any(|alias| alias == first)).then(|| words.map(str::to_owned).collect())
    }

    fn can_execute(&self, channel_id: &str, user_id: &str, now: Instant) -> bool {
        let blocked = |map: &Mutex<HashMap<String, Instant>>, key: &str| map.lock().unwrap_or_else(|e| e.into_inner()).get(key).is_some_and(|until| now < *until);
        !(self.global_cooldown > 0.0 && blocked(&self.global_until, channel_id))
            && !(self.user_cooldown > 0.0 && blocked(&self.user_until, &format!("{channel_id}:{user_id}")))
    }

    fn start_cooldowns(&self, channel_id: &str, user_id: &str, now: Instant) {
        let duration = |seconds: f64| Duration::from_secs_f64(seconds.clamp(0.0, 1.0e9));
        if self.global_cooldown > 0.0 {
            self.global_until.lock().unwrap_or_else(|e| e.into_inner()).insert(channel_id.to_owned(), now + duration(self.global_cooldown));
        }
        if self.user_cooldown > 0.0 {
            self.user_until.lock().unwrap_or_else(|e| e.into_inner()).insert(format!("{channel_id}:{user_id}"), now + duration(self.user_cooldown));
        }
    }
}

/// easy-bot `_findMatch`: whitespace runs of 2+ spaces collapse, a reply's leading `@user` is
/// dropped, then the first command in registration order that matches wins.
fn find_match(commands: &[Arc<Command>], text: &str, reply_to_login: Option<&str>) -> Option<(Arc<Command>, Vec<String>)> {
    let mut line = collapse_spaces(text.trim());
    if let Some(parent) = reply_to_login {
        let (tag, rest) = line.split_once(' ').unwrap_or((&line, ""));
        if tag.to_lowercase() == format!("@{parent}") { line = rest.to_owned(); }
    }
    commands.iter().find_map(|command| command.matches(&line).map(|params| (command.clone(), params)))
}

/// JS `replace(/  +/g, " ")`.
fn collapse_spaces(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut spaces = 0;
    for ch in text.chars() {
        if ch == ' ' { spaces += 1; continue; }
        if spaces > 0 { result.push(' '); spaces = 0; }
        result.push(ch);
    }
    if spaces > 0 { result.push(' '); }
    result
}

static COMMANDS: RwLock<Vec<Arc<Command>>> = RwLock::new(Vec::new());

fn commands() -> Vec<Arc<Command>> { COMMANDS.read().unwrap_or_else(|e| e.into_inner()).clone() }

/// Names of the registered commands, in registration order.
pub fn command_names() -> Vec<String> { commands().iter().map(|command| command.name.clone()).collect() }

/// Loads the command files and builds every command (TS `buildCommands`).
pub async fn init() {
    config::load_from_files().await;
    rebuild();
}

/// TS `reloadCommands`: new command objects, so cooldowns start fresh.
pub fn rebuild() {
    let mut commands = builtin::commands();
    // PORT-LINK(music): MusicCommand; PORT-LINK(giveaway): GiveawayEnterCommand (its trigger is reserved).
    commands.extend(config::build_commands());
    // PORT-LINK(database): currency commands (CurrencyCommand, one per enabled money system).
    // The overview lists every command, itself included (TS builds it over the same array).
    let mut names: Vec<String> = commands.iter().map(|command| command.name.clone()).collect();
    names.push(builtin::OVERVIEW.to_owned());
    commands.push(builtin::overview(names));
    *COMMANDS.write().unwrap_or_else(|e| e.into_inner()) = commands.into_iter().map(Arc::new).collect();
}

/// A chat message arrived: run the command it contains, if any.
pub fn on_chat_message(payload: &Value) {
    let context = Context::from_payload(payload);
    let Some((command, params)) = find_match(&commands(), &context.text, context.reply_to_login.as_deref()) else { return };
    let now = Instant::now();
    if !command.can_execute(&context.broadcaster_id, &context.user_id, now) { return; }
    command.start_cooldowns(&context.broadcaster_id, &context.user_id, now);
    runtime::spawn((command.run)(params, context));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn command(name: &str, aliases: &[&str], user: f64, global: f64) -> Arc<Command> {
        Arc::new(Command::new(name, aliases.iter().map(|a| (*a).to_owned()).collect(), user, global, Arc::new(|_, _| Box::pin(async {}))))
    }

    #[test]
    fn matching_follows_easy_bot() {
        let commands = [command("hug", &["knuddel"], 0.0, 0.0), command("so", &[], 0.0, 0.0)];
        let found = |text: &str, reply: Option<&str>| find_match(&commands, text, reply).map(|(c, p)| (c.name.clone(), p));
        assert_eq!(found("!hug  Bob   now", None), Some(("hug".into(), vec!["Bob".into(), "now".into()])));
        assert_eq!(found("  !knuddel Bob ", None), Some(("hug".into(), vec!["Bob".into()])));
        assert_eq!(found("!so", None), Some(("so".into(), vec![])));
        assert_eq!(found("!HUG Bob", None), None, "names are case-sensitive");
        assert_eq!(found("hello !hug", None), None, "only at the start");
        assert_eq!(found("!hugs", None), None);
        assert_eq!(found("@Viewer !hug Bob", Some("viewer")), Some(("hug".into(), vec!["Bob".into()])), "a reply's @mention is dropped");
        assert_eq!(found("@other !hug Bob", Some("viewer")), None);
    }

    #[test]
    fn first_registered_command_wins() {
        let commands = [command("a", &["x"], 0.0, 0.0), command("b", &["x"], 0.0, 0.0)];
        assert_eq!(find_match(&commands, "!x", None).unwrap().0.name, "a");
    }

    #[test]
    fn cooldowns_are_per_channel_and_per_user() {
        let cmd = command("c", &[], 10.0, 5.0);
        let start = Instant::now();
        assert!(cmd.can_execute("chan", "u1", start));
        cmd.start_cooldowns("chan", "u1", start);
        assert!(!cmd.can_execute("chan", "u2", start + Duration::from_secs(1)), "global cooldown blocks everybody in the channel");
        assert!(cmd.can_execute("other", "u2", start + Duration::from_secs(1)), "another channel is independent");
        assert!(!cmd.can_execute("chan", "u1", start + Duration::from_secs(6)), "user cooldown outlasts the global one");
        assert!(cmd.can_execute("chan", "u2", start + Duration::from_secs(6)));
        assert!(cmd.can_execute("chan", "u1", start + Duration::from_secs(11)));
        let free = command("f", &[], 0.0, 0.0);
        free.start_cooldowns("chan", "u1", start);
        assert!(free.can_execute("chan", "u1", start), "0 means no cooldown");
    }

    #[test]
    fn context_reads_the_chat_payload() {
        let context = Context::from_payload(&json!({
            "broadcaster_user_id": "1", "broadcaster_user_login": "streamer", "chatter_user_id": "2", "chatter_user_login": "viewer", "chatter_user_name": "Viewer",
            "message_id": "m", "message": {"text": "!x Kappa", "fragments": [{"type": "text", "text": "!x "}, {"type": "emote", "text": "Kappa"}]},
            "badges": [{"set_id": "subscriber", "id": "3", "info": "14"}, {"set_id": "vip", "id": "1", "info": ""}], "reply": {"parent_user_login": "other"},
        }));
        assert_eq!((context.user_id.as_str(), context.user_display_name.as_str(), context.text.as_str()), ("2", "Viewer", "!x Kappa"));
        assert_eq!(context.emote_names, ["Kappa"]);
        assert_eq!(context.badge_info, HashMap::from([("subscriber".to_owned(), "14".to_owned())]));
        assert_eq!(context.reply_to_login.as_deref(), Some("other"));
        assert!(!context.is_broadcaster());
    }

    #[test]
    fn space_runs_collapse() {
        assert_eq!(collapse_spaces("a  b   c d"), "a b c d");
        assert_eq!(collapse_spaces("a\t\tb"), "a\t\tb", "only spaces collapse");
    }
}
