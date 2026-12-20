//! `channel: format` (TS FormatMacroTask): format a value into `variables[key]`.
//!
//! TS used `Intl`. The two UI languages of the bot (`en`, `de`) are built in; any other
//! locale formats like `en`. Time zones come from the IANA database (`chrono-tz`).
use super::js;
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log};
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use regex::{Captures, Regex, RegexBuilder};
use serde_json::Value;
use std::sync::LazyLock;

const UNITS: [&str; 6] = ["year", "month", "day", "hour", "minute", "second"];
const UNIT_SECONDS: [f64; 6] = [31_536_000.0, 2_592_000.0, 86_400.0, 3_600.0, 60.0, 1.0];

static DATE_TOKENS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\]]*)]|YYYY|YY|MMMM|MMM|MM|M|dddd|ddd|DD|D|HH|H|hh|h|mm|m|ss|s|A").unwrap());
static TITLE_START: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|[\s\-_/(])(\S)").unwrap());

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, PartialEq)]
enum Lang { En, De }

fn language(data: &Value) -> Lang {
    let locale = match data.get("locale") {
        Some(value) if !value.is_null() => js::to_string(value).trim().to_owned(),
        _ => String::new(),
    };
    let locale = if locale.is_empty() { crate::config::settings::language() } else { locale };
    if locale.to_ascii_lowercase().starts_with("de") { Lang::De } else { Lang::En }
}

/// `String(data[key] ?? "")`.
fn text(data: &Value, key: &str) -> String {
    match data.get(key) { None | Some(Value::Null) => String::new(), Some(value) => js::to_string(value) }
}

/// TS `toNumber`: missing/empty/non-finite values give the fallback.
fn number(data: &Value, key: &str, fallback: f64) -> f64 {
    match data.get(key) {
        None | Some(Value::Null) => fallback,
        Some(Value::String(text)) if text.is_empty() => fallback,
        Some(value) => Some(js::to_number(value)).filter(|n| n.is_finite()).unwrap_or(fallback),
    }
}

fn flag(data: &Value, key: &str) -> bool {
    matches!(data.get(key), Some(Value::Bool(true))) || data.get(key).and_then(Value::as_str) == Some("true")
}

fn unquote(text: &str) -> &str {
    text.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).unwrap_or(text)
}

fn json(data: &Value, key: &str) -> String { data.get(key).map_or("undefined".into(), Value::to_string) }

// ---------------------------------------------------------------- dates

/// TS `parseDate`: ISO text, unix seconds/milliseconds, `now` or empty.
pub fn parse_date(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let raw = match value { None | Some(Value::Null) => String::new(), Some(value) => js::to_string(value) };
    let text = unquote(raw.trim());
    if text.is_empty() || text.eq_ignore_ascii_case("now") { return Some(Utc::now()); }
    let numeric = text.strip_prefix('-').unwrap_or(text);
    let (whole, fraction) = numeric.split_once('.').map_or((numeric, Some("0")), |(a, b)| (a, Some(b)));
    if !whole.is_empty() && whole.bytes().all(|b| b.is_ascii_digit()) && fraction.is_some_and(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit())) {
        let number: f64 = text.parse().ok()?;
        let millis = if number.abs() < 1e11 { number * 1000.0 } else { number };
        return DateTime::from_timestamp_millis(millis.trunc() as i64);
    }
    parse_date_text(text)
}

/// The formats `new Date(text)` accepts that matter here. Zone-less date-times are local time,
/// date-only text is UTC (as in JS).
fn parse_date_text(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(date) = DateTime::parse_from_rfc3339(text) { return Some(date.with_timezone(&Utc)); }
    if let Ok(date) = DateTime::parse_from_rfc2822(text) { return Some(date.with_timezone(&Utc)); }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") { return Some(date.and_hms_opt(0, 0, 0)?.and_utc()); }
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M"].iter()
        .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
        .and_then(|naive| Local.from_local_datetime(&naive).earliest())
        .map(|date| date.with_timezone(&Utc))
}

/// Wall-clock fields of `date` in the requested zone (system zone when none).
fn wall_clock(date: DateTime<Utc>, zone: &str) -> Result<NaiveDateTime> {
    if zone.is_empty() { return Ok(date.with_timezone(&Local).naive_local()); }
    let zone: chrono_tz::Tz = zone.parse().map_err(|_| format!("Invalid time zone specified: {zone}"))?;
    Ok(date.with_timezone(&zone).naive_local())
}

const MONTHS_EN: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const MONTHS_DE: [&str; 12] = ["Januar", "Februar", "März", "April", "Mai", "Juni", "Juli", "August", "September", "Oktober", "November", "Dezember"];
const MONTHS_SHORT_EN: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const MONTHS_SHORT_DE: [&str; 12] = ["Jan", "Feb", "Mär", "Apr", "Mai", "Jun", "Jul", "Aug", "Sep", "Okt", "Nov", "Dez"];
const DAYS_EN: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const DAYS_DE: [&str; 7] = ["Sonntag", "Montag", "Dienstag", "Mittwoch", "Donnerstag", "Freitag", "Samstag"];
const DAYS_SHORT_EN: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const DAYS_SHORT_DE: [&str; 7] = ["So", "Mo", "Di", "Mi", "Do", "Fr", "Sa"];

fn names<'a>(lang: Lang, en: &'a [&'a str], de: &'a [&'a str]) -> &'a [&'a str] { if lang == Lang::De { de } else { en } }

/// `dateStyle` / `timeStyle` presets (`Intl.DateTimeFormat` for en-US and de-DE).
fn preset(lang: Lang, format: &str, at: NaiveDateTime) -> Option<String> {
    let (date_style, time_style) = match format {
        "date" => (Some("medium"), None), "date_short" => (Some("short"), None), "date_long" => (Some("long"), None),
        "time" => (None, Some("short")), "time_seconds" => (None, Some("medium")),
        "datetime" => (Some("medium"), Some("short")), "datetime_long" => (Some("long"), Some("short")),
        _ => return None,
    };
    let (year, month, day) = (at.year(), at.month() as usize, at.day());
    let date = date_style.map(|style| match (lang, style) {
        (Lang::En, "short") => format!("{month}/{day}/{:02}", year % 100),
        (Lang::En, "long") => format!("{} {day}, {year}", MONTHS_EN[month - 1]),
        (Lang::En, _) => format!("{} {day}, {year}", MONTHS_SHORT_EN[month - 1]),
        (Lang::De, "short") => format!("{day:02}.{month:02}.{:02}", year % 100),
        (Lang::De, "long") => format!("{day}. {} {year}", MONTHS_DE[month - 1]),
        (Lang::De, _) => format!("{day:02}.{month:02}.{year}"),
    });
    let time = time_style.map(|style| {
        let seconds = style == "medium";
        match lang {
            Lang::En => {
                let hour = if at.hour() % 12 == 0 { 12 } else { at.hour() % 12 };
                let clock = if seconds { format!("{hour}:{:02}:{:02}", at.minute(), at.second()) } else { format!("{hour}:{:02}", at.minute()) };
                // Current ICU separates the day period with a narrow no-break space.
                format!("{clock}\u{202F}{}", if at.hour() < 12 { "AM" } else { "PM" })
            }
            Lang::De => if seconds { format!("{:02}:{:02}:{:02}", at.hour(), at.minute(), at.second()) } else { format!("{:02}:{:02}", at.hour(), at.minute()) },
        }
    });
    Some(match (date, time) {
        (Some(date), Some(time)) => {
            let joiner = match (lang, date_style) { (Lang::En, Some("long")) => " at ", (Lang::De, Some("long")) => " um ", _ => ", " };
            format!("{date}{joiner}{time}")
        }
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => return None,
    })
}

fn date_pattern(lang: Lang, pattern: &str, at: NaiveDateTime) -> String {
    let hour12 = if at.hour() % 12 == 0 { 12 } else { at.hour() % 12 };
    let (month, weekday) = (at.month() as usize - 1, at.weekday().num_days_from_sunday() as usize);
    DATE_TOKENS.replace_all(pattern, |captures: &Captures| {
        if let Some(literal) = captures.get(1) { return literal.as_str().to_owned(); }
        match &captures[0] {
            "YYYY" => format!("{:04}", at.year()),
            "YY" => format!("{:02}", at.year() % 100),
            "MMMM" => names(lang, &MONTHS_EN, &MONTHS_DE)[month].to_owned(),
            "MMM" => names(lang, &MONTHS_SHORT_EN, &MONTHS_SHORT_DE)[month].to_owned(),
            "MM" => format!("{:02}", at.month()),
            "M" => at.month().to_string(),
            "dddd" => names(lang, &DAYS_EN, &DAYS_DE)[weekday].to_owned(),
            "ddd" => names(lang, &DAYS_SHORT_EN, &DAYS_SHORT_DE)[weekday].to_owned(),
            "DD" => format!("{:02}", at.day()),
            "D" => at.day().to_string(),
            "HH" => format!("{:02}", at.hour()),
            "H" => at.hour().to_string(),
            "hh" => format!("{hour12:02}"),
            "h" => hour12.to_string(),
            "mm" => format!("{:02}", at.minute()),
            "m" => at.minute().to_string(),
            "ss" => format!("{:02}", at.second()),
            "s" => at.second().to_string(),
            _ => (if at.hour() < 12 { "AM" } else { "PM" }).to_owned(),
        }
    }).into_owned()
}

/// JS `Math.round`: halves go up.
fn round(value: f64) -> f64 { (value + 0.5).floor() }

/// `Intl.RelativeTimeFormat(locale, {numeric: "auto"}).format(value, unit)`.
fn relative_text(lang: Lang, value: f64, unit: usize) -> String {
    let n = value.abs();
    let name = UNITS[unit];
    let special = match (lang, name, value as i64) {
        (Lang::En, "year", 0) => "this year", (Lang::En, "year", 1) => "next year", (Lang::En, "year", -1) => "last year",
        (Lang::En, "month", 0) => "this month", (Lang::En, "month", 1) => "next month", (Lang::En, "month", -1) => "last month",
        (Lang::En, "day", 0) => "today", (Lang::En, "day", 1) => "tomorrow", (Lang::En, "day", -1) => "yesterday",
        (Lang::En, "hour", 0) => "this hour", (Lang::En, "minute", 0) => "this minute", (Lang::En, "second", 0) => "now",
        (Lang::De, "year", 0) => "dieses Jahr", (Lang::De, "year", 1) => "nächstes Jahr", (Lang::De, "year", -1) => "letztes Jahr",
        (Lang::De, "month", 0) => "diesen Monat", (Lang::De, "month", 1) => "nächsten Monat", (Lang::De, "month", -1) => "letzten Monat",
        (Lang::De, "day", 0) => "heute", (Lang::De, "day", 1) => "morgen", (Lang::De, "day", -1) => "gestern",
        (Lang::De, "day", 2) => "übermorgen", (Lang::De, "day", -2) => "vorgestern",
        (Lang::De, "hour", 0) => "in dieser Stunde", (Lang::De, "minute", 0) => "in dieser Minute", (Lang::De, "second", 0) => "jetzt",
        _ => "",
    };
    if !special.is_empty() { return special.to_owned(); }
    let count = format_decimal(lang, n, 3, 0);
    let one = n == 1.0;
    match lang {
        Lang::En => {
            let word = if one { name.to_owned() } else { format!("{name}s") };
            if value < 0.0 { format!("{count} {word} ago") } else { format!("in {count} {word}") }
        }
        Lang::De => {
            let dative = match name {
                "year" => if one { "Jahr" } else { "Jahren" },
                "month" => if one { "Monat" } else { "Monaten" },
                "day" => if one { "Tag" } else { "Tagen" },
                "hour" => if one { "Stunde" } else { "Stunden" },
                "minute" => if one { "Minute" } else { "Minuten" },
                _ => if one { "Sekunde" } else { "Sekunden" },
            };
            if value < 0.0 { format!("vor {count} {dative}") } else { format!("in {count} {dative}") }
        }
    }
}

fn format_date(data: &Value) -> Result<String> {
    let date = parse_date(data.get("value")).ok_or_else(|| format!("invalid date: {}", json(data, "value")))?;
    let lang = language(data);
    let zone = text(data, "timezone").trim().to_owned();
    let format = Some(text(data, "format").trim().to_owned()).filter(|f| !f.is_empty()).unwrap_or_else(|| "datetime".into());
    match format.as_str() {
        "relative" => {
            let seconds = (date.timestamp_millis() - Utc::now().timestamp_millis()) as f64 / 1000.0;
            let unit = UNIT_SECONDS.iter().position(|unit| seconds.abs() >= *unit).unwrap_or(5);
            return Ok(relative_text(lang, round(seconds / UNIT_SECONDS[unit]), unit));
        }
        "iso" => return Ok(date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        "unix" => return Ok(date.timestamp_millis().div_euclid(1000).to_string()),
        _ => {}
    }
    let at = wall_clock(date, &zone)?;
    Ok(preset(lang, &format, at).unwrap_or_else(|| date_pattern(lang, &format, at)))
}

// ------------------------------------------------------------- durations

fn add_months(date: NaiveDateTime, months: i32) -> NaiveDateTime {
    let index = date.year() * 12 + date.month0() as i32 + months;
    let (year, month) = (index.div_euclid(12), index.rem_euclid(12) as u32 + 1);
    let last = NaiveDate::from_ymd_opt(year + i32::from(month == 12), month % 12 + 1, 1).and_then(|next| next.pred_opt()).map_or(28, |d| d.day());
    NaiveDate::from_ymd_opt(year, month, date.day().min(last)).map_or(date, |day| day.and_time(date.time()))
}

fn split_seconds(total: f64, parts: &mut [f64; 6]) {
    let mut rest = total.floor();
    for index in 2..6 {
        parts[index] = (rest / UNIT_SECONDS[index]).floor();
        rest -= parts[index] * UNIT_SECONDS[index];
    }
}

fn calendar_duration(from: NaiveDateTime, to: NaiveDateTime) -> [f64; 6] {
    let (from, to) = if from > to { (to, from) } else { (from, to) };
    let mut months = (to.year() - from.year()) * 12 + to.month() as i32 - from.month() as i32;
    let mut anchor = add_months(from, months);
    if anchor > to { months -= 1; anchor = add_months(from, months); }
    let mut parts = [f64::from(months.div_euclid(12)), f64::from(months.rem_euclid(12)), 0.0, 0.0, 0.0, 0.0];
    split_seconds((to - anchor).num_milliseconds() as f64 / 1000.0, &mut parts);
    parts
}

fn duration_parts(data: &Value) -> Result<([f64; 6], f64)> {
    let unit = Some(text(data, "unit").trim().to_owned()).filter(|u| !u.is_empty() || data.get("unit").is_some_and(|v| !v.is_null())).unwrap_or_else(|| "seconds".into());
    if unit == "since" || unit == "until" {
        let date = parse_date(data.get("value")).ok_or_else(|| format!("invalid date: {}", json(data, "value")))?;
        let now = Utc::now();
        let local = |date: DateTime<Utc>| date.with_timezone(&Local).naive_local();
        return Ok((calendar_duration(local(date), local(now)), (now.timestamp_millis() - date.timestamp_millis()).abs() as f64 / 1000.0));
    }
    let value = js::to_number(&Value::String(unquote(text(data, "value").trim()).to_owned()));
    if !value.is_finite() { return Err(format!("invalid number: {}", json(data, "value"))); }
    let factor = match unit.as_str() { "milliseconds" => 0.001, "minutes" => 60.0, "hours" => 3600.0, _ => 1.0 };
    let total = (value * factor).abs();
    let mut parts = [0.0; 6];
    split_seconds(total, &mut parts);
    Ok((parts, total))
}

/// `Intl.NumberFormat(locale, {style: "unit", unit, unitDisplay})`.
fn unit_text(lang: Lang, unit: usize, value: f64, short: bool) -> String {
    let count = format_decimal(lang, value, 3, 0);
    let one = value == 1.0;
    let word = match (lang, short, unit) {
        (Lang::En, false, _) => format!("{}{}", UNITS[unit], if one { "" } else { "s" }),
        (Lang::En, true, 0) => (if one { "yr" } else { "yrs" }).into(),
        (Lang::En, true, 1) => (if one { "mth" } else { "mths" }).into(),
        (Lang::En, true, 2) => (if one { "day" } else { "days" }).into(),
        (Lang::En, true, 3) => "hr".into(),
        (Lang::En, true, 4) => "min".into(),
        (Lang::En, true, _) => "sec".into(),
        (Lang::De, false, 0) => (if one { "Jahr" } else { "Jahre" }).into(),
        (Lang::De, false, 1) => (if one { "Monat" } else { "Monate" }).into(),
        (Lang::De, false, 2) => (if one { "Tag" } else { "Tage" }).into(),
        (Lang::De, false, 3) => (if one { "Stunde" } else { "Stunden" }).into(),
        (Lang::De, false, 4) => (if one { "Minute" } else { "Minuten" }).into(),
        (Lang::De, false, _) => (if one { "Sekunde" } else { "Sekunden" }).into(),
        (Lang::De, true, 0) => "J".into(),
        (Lang::De, true, 1) => (if one { "Monat" } else { "Monate" }).into(),
        (Lang::De, true, 2) => "Tg.".into(),
        (Lang::De, true, 3) => "Std.".into(),
        (Lang::De, true, 4) => "Min.".into(),
        (Lang::De, true, _) => "Sek.".into(),
    };
    format!("{count} {word}")
}

fn format_duration(data: &Value) -> Result<String> {
    let (parts, total) = duration_parts(data)?;
    let style = Some(text(data, "style").trim().to_owned()).filter(|s| data.get("style").is_some_and(|v| !v.is_null())).unwrap_or_else(|| "long".into());
    if style == "clock" {
        let total = total.floor();
        let (hours, minutes, seconds) = ((total / 3600.0).floor(), ((total % 3600.0) / 60.0).floor(), total % 60.0);
        return Ok(if hours > 0.0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") });
    }
    let lang = language(data);
    let smallest = data.get("smallest_unit").and_then(Value::as_str).and_then(|unit| UNITS.iter().position(|u| *u == unit)).unwrap_or(5);
    let max_units = number(data, "max_units", 3.0).floor().max(0.0) as usize;
    let mut used: Vec<(usize, f64)> = (0..=smallest).filter(|&unit| parts[unit] > 0.0).map(|unit| (unit, parts[unit])).collect();
    if max_units > 0 { used.truncate(max_units); }
    if used.is_empty() { used.push((smallest, 0.0)); }
    let short = style == "short";
    let formatted: Vec<String> = used.iter().map(|&(unit, value)| unit_text(lang, unit, value, short)).collect();
    Ok(if short { formatted.join(" ") } else { conjunction(lang, &formatted) })
}

/// `Intl.ListFormat(locale, {style: "long", type: "conjunction"})`.
fn conjunction(lang: Lang, items: &[String]) -> String {
    let and = if lang == Lang::De { "und" } else { "and" };
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} {and} {second}"),
        [init @ .., last] => format!("{}{} {and} {last}", init.join(", "), if lang == Lang::En { "," } else { "" }),
    }
}

// ------------------------------------------------------- text and numbers

fn format_case(data: &Value) -> String {
    let value = text(data, "value");
    let mode = if data.get("mode").is_none_or(Value::is_null) { "upper".to_owned() } else { text(data, "mode") };
    match mode.as_str() {
        "lower" => value.to_lowercase(),
        "capitalize" => {
            let mut chars = value.chars();
            chars.next().map(|first| first.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
        }
        "title" => TITLE_START.replace_all(&value.to_lowercase(), |c: &Captures| format!("{}{}", &c[1], c[2].to_uppercase())).into_owned(),
        _ => value.to_uppercase(),
    }
}

fn truncate(data: &Value) -> String {
    let value = text(data, "value");
    let length = number(data, "length", 100.0).floor().max(0.0) as usize;
    let suffix = match data.get("suffix") { None | Some(Value::Null) => "…".to_owned(), Some(suffix) => js::to_string(suffix) };
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= length { return value; }
    let mut cut: String = chars.iter().take(length.saturating_sub(suffix.chars().count())).collect();
    if flag(data, "words") {
        if let Some(space) = cut.rfind(char::is_whitespace).filter(|&index| index > 0) { cut.truncate(space); }
    }
    format!("{}{suffix}", cut.trim_end())
}

/// JS `String.prototype.replace` replacement patterns (`$1`, `$&`, `` $` ``, `$'`, `$$`, `$<name>`).
fn expand_replacement(replacement: &str, captures: &Captures, haystack: &str, regex: &Regex) -> String {
    let whole = captures.get(0).map_or(0..0, |m| m.range());
    let groups = captures.len() - 1;
    let named = regex.capture_names().flatten().next().is_some();
    let chars: Vec<char> = replacement.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '$' || index + 1 >= chars.len() { out.push(chars[index]); index += 1; continue; }
        let next = chars[index + 1];
        match next {
            '$' => { out.push('$'); index += 2; }
            '&' => { out.push_str(&haystack[whole.clone()]); index += 2; }
            '`' => { out.push_str(&haystack[..whole.start]); index += 2; }
            '\'' => { out.push_str(&haystack[whole.end..]); index += 2; }
            '<' if named => match chars[index + 2..].iter().position(|c| *c == '>') {
                Some(end) => {
                    let name: String = chars[index + 2..index + 2 + end].iter().collect();
                    if let Some(group) = captures.name(&name) { out.push_str(group.as_str()); }
                    index += end + 3;
                }
                None => { out.push('$'); index += 1; }
            },
            digit if digit.is_ascii_digit() => {
                let one = digit.to_digit(10).unwrap_or(0) as usize;
                let two = chars.get(index + 2).and_then(|c| c.to_digit(10)).map(|d| one * 10 + d as usize);
                match two.filter(|n| (1..=groups).contains(n)) {
                    Some(n) => { out.push_str(captures.get(n).map_or("", |m| m.as_str())); index += 3; }
                    None if (1..=groups).contains(&one) => { out.push_str(captures.get(one).map_or("", |m| m.as_str())); index += 2; }
                    None => { out.push('$'); index += 1; }
                }
            }
            _ => { out.push('$'); index += 1; }
        }
    }
    out
}

fn replace(data: &Value) -> Result<String> {
    let value = text(data, "value");
    let search = text(data, "search");
    let replacement = text(data, "replacement");
    if search.is_empty() { return Ok(value); }
    let pattern = if flag(data, "regex") { search } else { regex::escape(&search) };
    let regex = RegexBuilder::new(&pattern).case_insensitive(flag(data, "ignore_case")).build()
        .map_err(|error| format!("Invalid regular expression: {error}"))?;
    if flag(data, "regex") {
        return Ok(regex.replace_all(&value, |captures: &Captures| expand_replacement(&replacement, captures, &value, &regex)).into_owned());
    }
    // plain search: the replacement is literal, `$` has no special meaning
    Ok(regex.replace_all(&value, regex::NoExpand(&replacement)).into_owned())
}

fn pad(data: &Value) -> String {
    let value = text(data, "value");
    let length = number(data, "length", 0.0).floor().max(0.0) as usize;
    let fill_with: Vec<char> = Some(text(data, "char")).filter(|c| !c.is_empty()).unwrap_or_else(|| " ".into()).chars().collect();
    let missing = length.saturating_sub(value.chars().count());
    if missing == 0 { return value; }
    let fill = |count: usize| (0..count).map(|index| fill_with[index % fill_with.len()]).collect::<String>();
    match text(data, "side").as_str() {
        "end" => value + &fill(missing),
        "both" => format!("{}{value}{}", fill(missing / 2), fill(missing - missing / 2)),
        _ => fill(missing) + &value,
    }
}

/// Rounds the shortest decimal form of `value` half away from zero (what ICU does), `max`
/// fraction digits at most, `min` at least. Returns `(integer digits, fraction digits)`.
fn round_digits(value: f64, max: usize, min: usize) -> (String, String) {
    let shown = value.abs().to_string();
    let (whole, fraction) = shown.split_once('.').unwrap_or((&shown, ""));
    let mut digits: Vec<u8> = whole.bytes().chain(fraction.bytes()).map(|b| b - b'0').collect();
    let keep = whole.len() + max;
    if digits.len() > keep {
        let round_up = digits[keep] >= 5;
        digits.truncate(keep);
        if round_up {
            let mut index = keep;
            loop {
                if index == 0 { digits.insert(0, 1); break; }
                index -= 1;
                if digits[index] == 9 { digits[index] = 0 } else { digits[index] += 1; break; }
            }
        }
    }
    let integer_len = digits.len() - fraction.len().min(max);
    let (integer, fraction) = digits.split_at(integer_len);
    let integer: String = integer.iter().map(|d| char::from(b'0' + d)).collect();
    let mut fraction: String = fraction.iter().map(|d| char::from(b'0' + d)).collect();
    while fraction.len() > min && fraction.ends_with('0') { fraction.pop(); }
    while fraction.len() < min { fraction.push('0'); }
    (if integer.is_empty() { "0".into() } else { integer }, fraction)
}

fn group(lang: Lang, integer: &str) -> String {
    let separator = if lang == Lang::De { '.' } else { ',' };
    let mut out = String::new();
    for (index, digit) in integer.chars().enumerate() {
        if index > 0 && (integer.len() - index) % 3 == 0 { out.push(separator); }
        out.push(digit);
    }
    out
}

/// A decimal number with grouping: `Intl.NumberFormat` with the given fraction digit limits.
fn format_decimal(lang: Lang, value: f64, max: usize, min: usize) -> String {
    let (integer, fraction) = round_digits(value, max, min);
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let decimal = if lang == Lang::De { ',' } else { '.' };
    let fraction = if fraction.is_empty() { String::new() } else { format!("{decimal}{fraction}") };
    format!("{sign}{}{fraction}", group(lang, &integer))
}

fn format_compact(lang: Lang, value: f64, fixed: Option<usize>) -> String {
    const EN: [(&str, f64); 4] = [("T", 1e12), ("B", 1e9), ("M", 1e6), ("K", 1e3)];
    const DE: [(&str, f64); 3] = [("\u{A0}Bio.", 1e12), ("\u{A0}Mrd.", 1e9), ("\u{A0}Mio.", 1e6)];
    let table: &[(&str, f64)] = if lang == Lang::De { &DE } else { &EN };
    let magnitude = value.abs();
    // two significant digits, but never fewer than the integer digits
    let digits = |scaled: f64| fixed.unwrap_or_else(|| if scaled > 0.0 { (1 - scaled.log10().floor() as i64).max(0) as usize } else { 0 });
    let mut index = table.iter().position(|(_, size)| magnitude >= *size);
    loop {
        let (suffix, size) = index.map_or(("", 1.0), |i| table[i]);
        let scaled = magnitude / size;
        let (integer, fraction) = round_digits(scaled, digits(scaled), fixed.unwrap_or(0));
        if integer.len() > 3 && index.is_some_and(|i| i > 0) {
            index = index.map(|i| i - 1);
            continue;
        }
        let sign = if value.is_sign_negative() { "-" } else { "" };
        let decimal = if lang == Lang::De { ',' } else { '.' };
        let fraction = if fraction.is_empty() { String::new() } else { format!("{decimal}{fraction}") };
        // german has no abbreviation for thousands; four digits stay ungrouped
        let integer = if lang == Lang::De && index.is_none() && integer.len() < 5 { integer } else { group(lang, &integer) };
        return format!("{sign}{integer}{fraction}{suffix}");
    }
}

fn format_number(data: &Value) -> Result<String> {
    let value = js::to_number(&Value::String(unquote(text(data, "value").trim()).to_owned()));
    if !value.is_finite() { return Err(format!("invalid number: {}", json(data, "value"))); }
    let lang = language(data);
    let style = if data.get("style").is_none_or(Value::is_null) { "decimal".to_owned() } else { text(data, "style") };
    let decimals = match data.get("decimals") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(_) => Some(number(data, "decimals", 0.0).floor().clamp(0.0, 20.0) as usize),
    };
    Ok(match style.as_str() {
        "percent" => {
            let formatted = format_decimal(lang, value * 100.0, decimals.unwrap_or(0), decimals.unwrap_or(0));
            if lang == Lang::De { format!("{formatted}\u{A0}%") } else { format!("{formatted}%") }
        }
        "compact" => format_compact(lang, value, decimals),
        _ => format_decimal(lang, value, decimals.unwrap_or(3), decimals.unwrap_or(0)),
    })
}

pub struct FormatMacroTask;
impl MacroTask for FormatMacroTask {
    fn channel(&self) -> &'static str { "format" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            if !["date", "duration", "case", "truncate", "replace", "pad", "number"].contains(&method) {
                log::warn(&format!("invalid format method: {method}"));
                return Ok(());
            }
            let key = text(&data, "key").trim().to_owned();
            if key.is_empty() { log::warn(&format!("format {method} requires key")); return Ok(()); }
            let result = match method {
                "date" => format_date(&data),
                "duration" => format_duration(&data),
                "case" => Ok(format_case(&data)),
                "truncate" => Ok(truncate(&data)),
                "replace" => replace(&data),
                "pad" => Ok(pad(&data)),
                _ => format_number(&data),
            };
            match result {
                Ok(result) => {
                    log::regular(&format!("format {method}: {key}={}", Value::String(result.clone())));
                    variables.set(key, Value::String(result));
                }
                Err(error) => log::warn(&format!("format {method} failed: {error}")),
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(text: &str) -> NaiveDateTime { NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap() }

    #[test]
    fn date_patterns() {
        let moment = at("2026-12-05 14:07:09");
        assert_eq!(date_pattern(Lang::En, "YYYY-MM-DD HH:mm:ss", moment), "2026-12-05 14:07:09");
        assert_eq!(date_pattern(Lang::En, "D.M.YY h:mm A [at] dddd", moment), "5.12.26 2:07 PM at Saturday");
        assert_eq!(date_pattern(Lang::De, "dddd, D. MMMM", moment), "Samstag, 5. Dezember");
    }

    #[test]
    fn date_presets() {
        let moment = at("2026-12-20 14:01:14");
        assert_eq!(preset(Lang::En, "date", moment).unwrap(), "Dec 20, 2026");
        assert_eq!(preset(Lang::En, "datetime", moment).unwrap(), "Dec 20, 2026, 2:01\u{202F}PM");
        assert_eq!(preset(Lang::En, "datetime_long", moment).unwrap(), "December 20, 2026 at 2:01\u{202F}PM");
        assert_eq!(preset(Lang::De, "datetime", moment).unwrap(), "20.12.2026, 14:01");
        assert_eq!(preset(Lang::De, "date_long", moment).unwrap(), "20. Dezember 2026");
        assert_eq!(preset(Lang::De, "time_seconds", moment).unwrap(), "14:01:14");
        assert_eq!(preset(Lang::En, "YYYY", moment), None);
    }

    #[test]
    fn dates_parse_like_the_ts_helper() {
        let parsed = |value: Value| parse_date(Some(&value)).map(|d| d.timestamp_millis());
        assert_eq!(parsed(json!("1700000000")), Some(1_700_000_000_000));
        assert_eq!(parsed(json!(1_700_000_000_000_i64)), Some(1_700_000_000_000));
        assert_eq!(parsed(json!("\"2026-01-01T00:00:00Z\"")), Some(1_767_225_600_000));
        assert_eq!(parsed(json!("2026-01-01")), Some(1_767_225_600_000));
        assert_eq!(parsed(json!("nonsense")), None);
        assert!(parsed(json!("NOW")).is_some());
        assert!(parsed(json!("")).is_some());
    }

    #[test]
    fn timezones() {
        let date = DateTime::from_timestamp(1_767_225_600, 0).unwrap();
        assert_eq!(wall_clock(date, "Asia/Tokyo").unwrap().hour(), 9);
        assert_eq!(wall_clock(date, "Nope/Zone").unwrap_err(), "Invalid time zone specified: Nope/Zone");
    }

    #[test]
    fn relative_times() {
        assert_eq!(relative_text(Lang::En, -3.0, 4), "3 minutes ago");
        assert_eq!(relative_text(Lang::En, 1.0, 2), "tomorrow");
        assert_eq!(relative_text(Lang::En, 1.0, 3), "in 1 hour");
        assert_eq!(relative_text(Lang::De, -2.0, 2), "vorgestern");
        assert_eq!(relative_text(Lang::De, 5.0, 1), "in 5 Monaten");
        assert_eq!(relative_text(Lang::De, -1.0, 5), "vor 1 Sekunde");
    }

    #[test]
    fn durations() {
        let run = |value: Value| format_duration(&value).unwrap();
        assert_eq!(run(json!({"value": 3725, "style": "clock"})), "1:02:05");
        assert_eq!(run(json!({"value": 65, "style": "clock"})), "1:05");
        assert_eq!(run(json!({"value": 93784, "locale": "en"})), "1 day, 2 hours, and 3 minutes");
        assert_eq!(run(json!({"value": 93784, "locale": "en", "max_units": 4})), "1 day, 2 hours, 3 minutes, and 4 seconds");
        assert_eq!(run(json!({"value": 93784, "style": "short", "locale": "en"})), "1 day 2 hr 3 min");
        assert_eq!(run(json!({"value": 90, "unit": "minutes", "locale": "de"})), "1 Stunde und 30 Minuten");
        assert_eq!(run(json!({"value": 0, "locale": "en"})), "0 seconds");
        assert_eq!(run(json!({"value": 3700, "smallest_unit": "hour", "locale": "en"})), "1 hour");
        assert!(format_duration(&json!({"value": "abc"})).is_err());
    }

    #[test]
    fn calendar_differences() {
        let parts = calendar_duration(at("2024-01-31 00:00:00"), at("2026-03-02 01:02:03"));
        assert_eq!(parts, [2.0, 1.0, 2.0, 1.0, 2.0, 3.0]);
        assert_eq!(add_months(at("2026-01-31 10:00:00"), 1), at("2026-02-28 10:00:00"));
    }

    #[test]
    fn case_modes() {
        assert_eq!(format_case(&json!({"value": "hello wORLD"})), "HELLO WORLD");
        assert_eq!(format_case(&json!({"value": "hello wORLD", "mode": "capitalize"})), "Hello wORLD");
        assert_eq!(format_case(&json!({"value": "hello-wORLD (x)", "mode": "title"})), "Hello-World (x)");
        assert_eq!(format_case(&json!({"value": "Straße", "mode": "upper"})), "STRASSE");
    }

    #[test]
    fn truncating() {
        assert_eq!(truncate(&json!({"value": "hello world", "length": 8})), "hello w…");
        assert_eq!(truncate(&json!({"value": "hello world", "length": 8, "words": true})), "hello…");
        assert_eq!(truncate(&json!({"value": "short", "length": 8})), "short");
        assert_eq!(truncate(&json!({"value": "hello world", "length": 5, "suffix": ""})), "hello");
    }

    #[test]
    fn replacing() {
        assert_eq!(replace(&json!({"value": "a.b.c", "search": ".", "replacement": "$&-"})).unwrap(), "a$&-b$&-c");
        assert_eq!(replace(&json!({"value": "Foo foo", "search": "foo", "replacement": "x", "ignore_case": true})).unwrap(), "x x");
        assert_eq!(replace(&json!({"value": "john smith", "search": "(\\w+) (\\w+)", "replacement": "$2, $1", "regex": true})).unwrap(), "smith, john");
        assert_eq!(replace(&json!({"value": "abc", "search": "b", "replacement": "[$`|$']", "regex": true})).unwrap(), "a[a|c]c");
        assert_eq!(replace(&json!({"value": "abc", "search": "(", "regex": true, "replacement": ""})).is_err(), true);
        assert_eq!(replace(&json!({"value": "abc", "search": "", "replacement": "x"})).unwrap(), "abc");
    }

    #[test]
    fn padding() {
        assert_eq!(pad(&json!({"value": 5, "length": 3, "char": "0"})), "005");
        assert_eq!(pad(&json!({"value": "ab", "length": 7, "char": "xy", "side": "both"})), "xyabxyx");
        assert_eq!(pad(&json!({"value": "ab", "length": 4, "side": "end"})), "ab  ");
        assert_eq!(pad(&json!({"value": "abcd", "length": 2})), "abcd");
    }

    #[test]
    fn numbers() {
        let run = |value: Value| format_number(&value).unwrap();
        assert_eq!(run(json!({"value": 1234567.891, "locale": "en"})), "1,234,567.891");
        assert_eq!(run(json!({"value": 1234567.891, "locale": "de"})), "1.234.567,891");
        assert_eq!(run(json!({"value": 1.005, "decimals": 2, "locale": "en"})), "1.01");
        assert_eq!(run(json!({"value": 2, "decimals": 2, "locale": "en"})), "2.00");
        assert_eq!(run(json!({"value": 0.5, "decimals": 0, "locale": "en"})), "1");
        assert_eq!(run(json!({"value": 999.9996, "locale": "en"})), "1,000");
        assert_eq!(run(json!({"value": -0.256, "style": "percent", "locale": "en"})), "-26%");
        assert_eq!(run(json!({"value": 0.25, "style": "percent", "locale": "de"})), "25\u{A0}%");
        assert_eq!(run(json!({"value": 1234, "style": "compact", "locale": "en"})), "1.2K");
        assert_eq!(run(json!({"value": 12345, "style": "compact", "locale": "en"})), "12K");
        assert_eq!(run(json!({"value": 999999, "style": "compact", "locale": "en"})), "1M");
        assert_eq!(run(json!({"value": 1500000, "style": "compact", "locale": "de"})), "1,5\u{A0}Mio.");
        assert_eq!(run(json!({"value": 950, "style": "compact", "locale": "en"})), "950");
        assert_eq!(run(json!({"value": "\"42\"", "locale": "en"})), "42");
        assert!(format_number(&json!({"value": "x"})).is_err());
    }
}
