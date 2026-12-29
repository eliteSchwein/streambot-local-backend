//! Chat text filters (TS helper/EmojiHelper.ts and `stripEmotes` from helper/DataHelper.ts),
//! behind the `strip_emotes` / `strip_urls` options of commands and events.
//!
//! The `regex` crate has no look-around; the three look-around patterns are emulated by hand so
//! the results are the same as the JavaScript ones.
use regex::Regex;
use std::sync::OnceLock;

macro_rules! regex {
    ($pattern:expr) => {{
        static CELL: OnceLock<Regex> = OnceLock::new();
        CELL.get_or_init(|| Regex::new($pattern).expect("valid regex"))
    }};
}

/// Removes emoji: keycaps, flags, pictographic/emoji-presentation characters with their modifier,
/// variation selector and ZWJ sequences, tag characters and leftover sequence components.
pub fn strip_unicode_emojis(text: &str) -> String {
    if text.is_empty() { return String::new(); }
    let text = regex!(r"[#*0-9]\x{FE0F}?\x{20E3}").replace_all(text, "");
    let text = regex!(r"\p{Regional_Indicator}+").replace_all(&text, "");
    let sequence = regex!(r"(?:\p{Extended_Pictographic}|\p{Emoji_Presentation})[\x{FE0E}\x{FE0F}]?\p{Emoji_Modifier}?(?:\x{200D}(?:\p{Extended_Pictographic}|\p{Emoji_Presentation})[\x{FE0E}\x{FE0F}]?\p{Emoji_Modifier}?)*");
    let text = sequence.replace_all(&text, "");
    let text = regex!(r"[\x{E0020}-\x{E007F}]").replace_all(&text, "");
    regex!(r"[\p{Emoji_Modifier}\x{200D}\x{FE0E}\x{FE0F}]").replace_all(&text, "").into_owned()
}

/// Currency, legal/typographic and common mathematical symbols (not basic operators).
/// TS `stripUnicodeEmojisAndNormalizeWhitespace`: emoji, symbols and `<3` removed, runs of blanks collapsed.
pub fn strip_emojis_and_normalize_whitespace(text: &str) -> String {
    let cleaned = strip_special_symbols(&strip_text_emoticons(&strip_unicode_emojis(text)));
    regex!(r"[ \t]{2,}").replace_all(&cleaned, " ").trim().to_owned()
}

pub fn strip_special_symbols(text: &str) -> String {
    if text.is_empty() { return String::new(); }
    let text = regex!(r"\p{Sc}+").replace_all(text, "");
    let text = regex!(r"[©®™℠§¶°†‡•·…‰‱№℗℞]+").replace_all(&text, "");
    regex!(r"[√∛∜×÷±∞≈≠≤≥∑∏∫∂∆∇∴∵]+").replace_all(&text, "").into_owned()
}

/// The ASCII heart `<3` as a whole word: JS `/(^|\s)<3(?=\s|$)/g` -> `$1`.
pub fn strip_text_emoticons(text: &str) -> String {
    let pattern = regex!(r"(^|\s)<3");
    let mut result = String::with_capacity(text.len());
    let mut last = 0;
    let mut search = 0;
    while let Some(found) = pattern.captures_at(text, search) {
        let whole = found.get(0).unwrap();
        let after = &text[whole.end()..];
        if after.is_empty() || after.starts_with(char::is_whitespace) {
            result.push_str(&text[last..whole.start()]);
            result.push_str(&found[1]); // keep the leading whitespace
            last = whole.end();
            search = whole.end();
        } else {
            // No match here: a regex engine would try the next start position.
            search = whole.start() + text[whole.start()..].chars().next().map_or(1, char::len_utf8);
        }
    }
    result.push_str(&text[last..]);
    result
}

/// Well-known emotes of 7TV, BetterTTV, FrankerFaceZ and Twitch whose spelling alone does not tell them
/// from a word: `KEKW` looks like `NASA`. Compared with their exact case.
const KNOWN_EMOTES: &[&str] = &[
    // Capitals
    "LUL", "LULW", "KEKW", "KEKL", "KEK", "KEKWait", "OMEGALUL", "OMEGALULiguess", "ICANT", "POG", "POGGERS", "POGGIES", "POGU", "POGSLIDE", "WAYTOODANK",
    "PEPELAUGH", "PEPEGA", "PEPW", "HYPERS", "HYPERCLAP", "HYPERPOGGER", "EZ", "RIPBOZO", "BOOBA", "COPIUM", "HOPIUM", "SADGE", "GIGACHAD",
    "DESKCHAN", "NOWAY", "NOOOO", "PJSALT", "NOPERS", "NODDERS", "COGGERS", "LETHIMCOOK", "AINTNOWAY", "BRUHMM", "SNIFFA", "DIESOFCRINGE",
    // Capitalised or mixed
    "LuL", "PoG", "Kappa", "KappaPride", "KappaHD", "KappaClaus", "KappaRoss", "KappaCool", "Keepo", "Kreygasm", "BibleThump", "BabyRage", "ResidentSleeper", "NotLikeThis", "HeyGuys",
    "VoHiYo", "TriHard", "WutFace", "SwiftRage", "PJSalt", "DansGame", "FailFish", "BrokeBack", "CoolStoryBob", "SeemsGood", "MrDestructoid", "SMOrc", "ThunBeast", "GlitchCat",
    "CoolCat", "MingLee", "OhMyDog", "ItsBoshyTime", "KonCha", "TwitchUnity", "PowerUpL", "PowerUpR", "StinkyCheese", "BloodTrail", "SourPls", "RareParrot", "PartyParrot",
    "Sadge", "Madge", "Bedge", "Wokege", "Susge", "Hmmge", "Despairge", "Okayge", "Prayge", "Gladge", "Peepo", "Pepega", "Jebaited", "GuitarTime", "AlienPls", "ApuApustaja",
    "EZClap", "HYPERCLAPS", "VisLaud", "ZreknarF", "YetiZ", "ZULUL", "LilZ", "ArsonNoSexy", "CruW", "WideHardo", "RainTime", "ForeverAlone", "GivePLZ", "TakeNRG",
];

/// Names that start small and still are no emote.
const NOT_EMOTES: &[&str] = &["macOS", "watchOS", "javaScript"];

/// Twitch reports its own emotes by name, but not those of 7TV, BetterTTV and FrankerFaceZ. Only known names
/// and spellings no word has count: a missed emote is read out, a wrongly removed word breaks the message.
fn is_likely_third_party_emote(word: &str) -> bool {
    let cleaned: String = word.chars().filter(|c| !matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'')).collect();
    if KNOWN_EMOTES.contains(&cleaned.as_str()) { return true; }
    if NOT_EMOTES.contains(&cleaned.as_str()) || !cleaned.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') { return false; }
    // monkaS, widepeepoHappy, catJAM, sillyp3Shy, elites64Note: a capital after a small prefix (not iPhone, eBay).
    let prefix = cleaned.chars().take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect::<String>();
    if prefix.len() >= 3 && prefix.starts_with(|c: char| c.is_ascii_lowercase()) && cleaned[prefix.len()..].starts_with(|c: char| c.is_ascii_uppercase()) { return true; }
    // FeelsGoodMan, PepeHands, PogChamp, PogU: the families most emotes belong to.
    ["Feels", "Pepe", "Pepo", "Peepo", "Pog", "Monka"].iter().any(|family| cleaned.strip_prefix(family).is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_uppercase())))
}

/// Drops words that look like third party emotes, joining the rest with single spaces
/// (JS `text.split(/\s+/).filter(...).join(" ")`: leading whitespace leaves an empty first word).
pub fn strip_likely_third_party_emotes(text: &str) -> String {
    regex!(r"\s+").split(text).filter(|word| !is_likely_third_party_emote(word)).collect::<Vec<_>>().join(" ")
}

/// Replaces `(^|\s)NAME(?=\s|$)` by a single space, for every name (the Twitch emotes of the message).
fn strip_twitch_emotes_by_name(text: &str, emote_names: &[String]) -> String {
    let mut cleaned = text.to_owned();
    for name in emote_names.iter().filter(|name| !name.is_empty()) {
        let mut result = String::with_capacity(cleaned.len());
        let mut index = 0;
        while index < cleaned.len() {
            let ch = cleaned[index..].chars().next().unwrap();
            // `(^|\s)`: the empty alternative at the start first, then one whitespace character.
            let mut prefixes = Vec::new();
            if index == 0 { prefixes.push(0); }
            if ch.is_whitespace() { prefixes.push(ch.len_utf8()); }
            let matched = prefixes.into_iter().find_map(|prefix| {
                let rest = &cleaned[index + prefix..];
                let after = rest.strip_prefix(name.as_str())?;
                (after.is_empty() || after.starts_with(char::is_whitespace)).then_some(index + prefix + name.len())
            });
            match matched {
                Some(end) => { result.push(' '); index = end; }
                None => { result.push(ch); index += ch.len_utf8(); }
            }
        }
        cleaned = result;
    }
    cleaned
}

/// The names of the Twitch emotes in the `fragments` of a chat message.
pub fn emote_names(fragments: &serde_json::Value) -> Vec<String> {
    fragments.as_array().into_iter().flatten().filter(|part| part["type"] == "emote")
        .filter_map(|part| part["text"].as_str().map(str::trim).filter(|name| !name.is_empty())).map(str::to_owned).collect()
}

/// TS `stripEmotes`: Twitch emotes by name, emoji, symbols, `<3` and look-alike third party emotes,
/// then whitespace collapsed to single spaces.
pub fn strip_emotes(text: &str, twitch_emote_names: &[String]) -> String {
    let cleaned = strip_twitch_emotes_by_name(text, twitch_emote_names);
    let cleaned = strip_likely_third_party_emotes(&strip_special_symbols(&strip_text_emoticons(&strip_unicode_emojis(&cleaned))));
    regex!(r"\s+").replace_all(&cleaned, " ").trim().to_owned()
}

/// Removes URLs (with scheme, `www.`, or bare domains but not e-mail domains) and collapses
/// runs of spaces/tabs.
pub fn strip_urls_and_normalize_whitespace(text: &str) -> String {
    if text.is_empty() { return String::new(); }
    let text = regex!(r"(?i)\bhttps?://[^\s<]+").replace_all(text, "");
    let text = regex!(r"(?i)\bwww\.[^\s<]+").replace_all(&text, "");
    let text = remove_bare_domains(&text);
    regex!(r"[ \t]{2,}").replace_all(&text, " ").trim().to_owned()
}

/// JS `/(?<!@)\b(?:label\.)+tld(?:\/[^\s<]*)?/giu` replaced by "": a candidate right after `@` is
/// skipped and the search resumes one character later, exactly like a regex engine would.
fn remove_bare_domains(text: &str) -> String {
    let pattern = regex!(r"(?i)\b(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}(?:/[^\s<]*)?");
    let mut result = String::with_capacity(text.len());
    let (mut last, mut search) = (0, 0);
    while let Some(found) = pattern.find_at(text, search) {
        if text[..found.start()].ends_with('@') {
            search = found.start() + text[found.start()..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        result.push_str(&text[last..found.start()]);
        last = found.end();
        search = found.end().max(found.start() + 1);
    }
    result.push_str(&text[last..]);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_and_blanks_are_cleaned_up_for_ai_answers() {
        assert_eq!(strip_emojis_and_normalize_whitespace("  hello 😀   world <3  €5 "), "hello world 5");
    }

    #[test]
    fn emoji_are_removed_with_their_sequences() {
        assert_eq!(strip_unicode_emojis("hi 😀 there 👨‍👩‍👧 ok 🇩🇪 1️⃣ 👍🏽!"), "hi  there  ok   !");
        assert_eq!(strip_unicode_emojis("plain text, ß ä 123"), "plain text, ß ä 123");
    }

    #[test]
    fn symbols_and_hearts() {
        assert_eq!(strip_special_symbols("5€ ©2026 a+b=c ×3"), "5 2026 a+b=c 3");
        assert_eq!(strip_text_emoticons("<3 hi <3 x<3 <3"), " hi  x<3 ");
        assert_eq!(strip_text_emoticons("a <3b"), "a <3b");
    }

    #[test]
    fn third_party_emotes_by_shape() {
        for emote in ["LUL", "KEKW", "OMEGALUL", "LuL", "PoG", "monkaS", "sillyp3Shy", "elites64Note", "widepeepoHappy", "catJAM", "FeelsGoodMan", "PogChamp", "PogU", "KEKW!"] {
            assert!(is_likely_third_party_emote(emote), "{emote}");
        }
        for word in ["hello", "Hello", "Hi", "I", "a1", "PI", "OK", "OBS", "NASA", "NASA's", "HDMI", "USB3", "RTX4090", "GG", "100", "2026", "BASED", "YEP", "3D", "YouTube", "GitHub", "iPhone", "eBay", "macOS", "McDonald", "PoE", "DnD",
            "Pepe", "Feels", "Pogba", "HALLO", "Straßenbahn", "GEÖFFNET", ""] {
            assert!(!is_likely_third_party_emote(word), "{word}");
        }
        assert_eq!(strip_emotes("Der Raspberry PI kostet 100 Euro, OK? KEKW", &[]), "Der Raspberry PI kostet 100 Euro, OK?");
        assert_eq!(strip_likely_third_party_emotes("nice KEKW play monkaS"), "nice play");
        assert_eq!(strip_likely_third_party_emotes(" hi"), " hi", "leading whitespace keeps an empty first word, like split(/\\s+/)");
    }

    #[test]
    fn twitch_emotes_are_replaced_by_name_at_word_boundaries() {
        let names = ["Kappa".to_owned()];
        assert_eq!(strip_twitch_emotes_by_name("Kappa hi Kappa", &names), "  hi ", "each match also consumes its leading whitespace");
        assert_eq!(strip_twitch_emotes_by_name("Kappa Kappa", &names), "  ");
        assert_eq!(strip_twitch_emotes_by_name("xKappa Kappax Kappa.", &names), "xKappa Kappax Kappa.");
        assert_eq!(strip_emotes("Kappa hello  KEKW world 😀 <3", &names), "hello world");
    }

    #[test]
    fn urls_are_removed_but_emails_survive() {
        assert_eq!(strip_urls_and_normalize_whitespace("see https://example.com/a?b=1 now"), "see now");
        assert_eq!(strip_urls_and_normalize_whitespace("go to www.example.org or example.com/path ok"), "go to or ok");
        assert_eq!(strip_urls_and_normalize_whitespace("mail me: user@example.com"), "mail me: user@example.com");
        assert_eq!(strip_urls_and_normalize_whitespace("version 1.2 is out"), "version 1.2 is out");
        // The JS engine retries after the `@` candidate is rejected: the dotted tail is still a domain.
        assert_eq!(strip_urls_and_normalize_whitespace("a@b.example.com"), "a@b.");
        assert_eq!(strip_urls_and_normalize_whitespace(""), "");
    }
}
