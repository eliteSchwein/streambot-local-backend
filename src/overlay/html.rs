//! Overlay HTML pages (TS WebServer.ts `transparentHtmlStatic`): `<template path="...">`
//! includes, the head tags every page needs, a transparent background and the body controllers.
//! Pages are rendered on every request (TS cached the result in Redis and re-rendered when
//! overlay files changed), so edits show up on the next load.
use regex::Regex;
use std::{fs, path::{Path, PathBuf}, sync::LazyLock};

macro_rules! regex { ($pattern:expr) => {{ static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap()); &*RE }}; }

/// Controllers every overlay page gets on its `<body>`.
const BODY_CONTROLLERS: [&str; 1] = ["css"];

/// TS `ensureRequiredHeadTags`.
fn ensure_required_head_tags(html: &str) -> String {
    let mut tags: Vec<&str> = Vec::new();
    if !regex!(r#"(?i)<meta\b[^>]*\bname=["']viewport["'][^>]*>"#).is_match(html) { tags.push(r#"<meta name="viewport" content="width=device-width, initial-scale=1.0">"#); }
    if !regex!(r#"(?i)<script\b[^>]*\bsrc=["']/dist/app\.js["'][^>]*>"#).is_match(html) { tags.push(r#"<script type="module" src="/dist/app.js"></script>"#); }
    if !regex!(r#"(?i)<link\b[^>]*\bhref=["']/dist/app\.css["'][^>]*>"#).is_match(html) { tags.push(r#"<link rel="stylesheet" href="/dist/app.css">"#); }
    if !regex!(r#"(?i)<link\b[^>]*\bhref=["']/fonts\.css["'][^>]*>"#).is_match(html) { tags.push(r#"<link rel="stylesheet" href="/fonts.css">"#); }
    if !regex!(r#"(?i)<link\b[^>]*\bhref=["']/custom\.css["'][^>]*>"#).is_match(html) { tags.push(r#"<link rel="stylesheet" href="/custom.css">"#); }
    if !regex!(r#"(?i)<meta\b[^>]*\bcharset=["']?UTF-8["']?[^>]*>"#).is_match(html) { tags.push(r#"<meta charset="UTF-8">"#); }
    if tags.is_empty() { return html.to_owned(); }
    let tags = tags.join("\n    ");
    if let Some(head) = regex!(r"(?i)<head\b([^>]*)>").captures(html) {
        let whole = head.get(0).unwrap();
        return format!("{}<head{}>\n    {tags}{}", &html[..whole.start()], &head[1], &html[whole.end()..]);
    }
    if let Some(open) = regex!(r"(?i)<html\b([^>]*)>").captures(html) {
        let whole = open.get(0).unwrap();
        return format!("{}<html{}>\n<head>\n    {tags}\n</head>{}", &html[..whole.start()], &open[1], &html[whole.end()..]);
    }
    format!("<head>\n    {tags}\n</head>\n{html}")
}

/// TS `stripHeadFromHtml`: what an included page contributes is its body content only.
fn strip_head(html: &str) -> String {
    let html = regex!(r"(?i)<head\b[^>]*>[\s\S]*?</head>").replace_all(html, "");
    let html = regex!(r"(?i)<!doctype\s+html[^>]*>").replace_all(&html, "");
    let html = regex!(r"(?i)</?html\b[^>]*>").replace_all(&html, "");
    let html = regex!(r"(?i)<body\b[^>]*>").replace_all(&html, "");
    regex!(r"(?i)</body>").replace_all(&html, "").into_owned()
}

fn inside(root: &Path, path: &Path) -> bool { path.starts_with(root) }

/// `a/./b/../c` without touching the file system (JS `path.resolve`).
fn resolve(base: &Path, relative: &str) -> PathBuf {
    let mut result = if relative.starts_with('/') { PathBuf::new() } else { base.to_path_buf() };
    for part in relative.split('/') {
        match part { "" | "." => {} ".." => { result.pop(); } other => result.push(other) }
    }
    result
}

/// TS `renderHtmlFile`: the file with required head tags and its `<template path>` includes.
pub fn render_file(file: &Path, root: &Path, stack: &[PathBuf]) -> Result<String, String> {
    if !inside(root, file) { return Err(format!("template path is outside allowed root: {}", file.display())); }
    if stack.iter().any(|entry| entry == file) {
        let chain: Vec<String> = stack.iter().chain(std::iter::once(&file.to_path_buf())).map(|p| p.strip_prefix(root).unwrap_or(p).display().to_string()).collect();
        return Err(format!("circular template include detected: {}", chain.join(" -> ")));
    }
    let html = fs::read_to_string(file).map_err(|error| error.to_string())?;
    let html = ensure_required_head_tags(&html);
    let mut stack = stack.to_vec();
    stack.push(file.to_path_buf());
    let directory = file.parent().unwrap_or(root);
    let include = regex!(r#"(?i)<template\b[^>]*\bpath=(?:"(.*?)"|'(.*?)')[^>]*/?>\s*(?:</template>)?"#);
    let mut result = String::new();
    let mut last = 0;
    for found in include.captures_iter(&html) {
        let whole = found.get(0).unwrap();
        result.push_str(&html[last..whole.start()]);
        last = whole.end();
        let given = found.get(1).or(found.get(2)).map_or("", |m| m.as_str()).trim();
        if given.is_empty() { result.push_str(whole.as_str()); continue; }
        let target = if given.starts_with('/') { resolve(root, &format!(".{given}")) } else { resolve(directory, given) };
        result.push_str(&strip_head(&render_file(&target, root, &stack)?));
    }
    result.push_str(&html[last..]);
    Ok(result)
}

/// TS `injectTransparentBackgroundCss`.
fn inject_transparent_background(html: &str) -> String {
    let style = "\n<style id=\"transparent-page-background-style\">\n    html, body {\n        background: transparent !important;\n    }\n</style>";
    if html.contains("id=\"transparent-page-background-style\"") { return html.to_owned(); }
    if let Some(close) = regex!(r"(?i)</head>").find(html) { return format!("{}{style}\n{}", &html[..close.start()], &html[close.start()..]); }
    if let Some(body) = regex!(r"(?i)<body([^>]*)>").find(html) { return format!("{}{style}{}", &html[..body.end()], &html[body.end()..]); }
    format!("{style}\n{html}")
}

/// TS `injectBodyControllers`.
fn inject_body_controllers(html: &str) -> String {
    let controllers = BODY_CONTROLLERS.join(" ");
    let Some(body) = regex!(r"(?i)<body\b[^>]*>").find(html) else {
        let tag = format!("<body data-controller=\"{controllers}\">");
        return match regex!(r"(?i)</head>").find(html) {
            Some(close) => format!("{}</head>\n{tag}{}", &html[..close.start()], &html[close.end()..]),
            None => format!("{html}\n{tag}"),
        };
    };
    let tag = body.as_str();
    let new_tag = match regex!(r#"(?i)\sdata-controller\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).captures(tag) {
        Some(existing) => {
            let current = existing.get(1).or(existing.get(2)).or(existing.get(3)).map_or("", |m| m.as_str());
            let mut all: Vec<&str> = Vec::new();
            for name in current.split_whitespace().chain(BODY_CONTROLLERS) { if !all.contains(&name) { all.push(name); } }
            tag.replacen(&existing[0], &format!(" data-controller=\"{}\"", all.join(" ")), 1)
        }
        None => regex!(r"(?i)^<body").replace(tag, format!("<body data-controller=\"{controllers}\"")).into_owned(),
    };
    html.replacen(tag, &new_tag, 1)
}

/// The files a request path may refer to, in order (`/` -> `index.html`, `/x` -> `x/index.html`,
/// `x.html`); `None` for anything with another extension (served as a plain file).
pub fn candidates(request_path: &str) -> Option<Vec<String>> {
    let relative = request_path.trim_start_matches('/');
    let extension = Path::new(relative).extension().map(|e| format!(".{}", e.to_string_lossy()));
    match extension.as_deref() {
        _ if relative.is_empty() => Some(vec!["index.html".into()]),
        Some(".html") => Some(vec![relative.to_owned()]),
        None => Some(vec![format!("{relative}/index.html"), format!("{relative}.html")]),
        Some(_) => None,
    }
}

/// The page for a request path below `root`, fully processed; `None` when no HTML file matches.
pub fn page(root: &Path, request_path: &str) -> Option<Result<String, String>> {
    for candidate in candidates(request_path)? {
        let file = resolve(root, &candidate);
        if !inside(root, &file) || !file.is_file() { continue; }
        return Some(render_file(&file, root, &[]).map(|html| inject_body_controllers(&inject_transparent_background(&html))));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_tags_are_added_where_a_head_exists_or_not() {
        let full = ensure_required_head_tags("<html><head><title>t</title></head><body></body></html>");
        assert!(full.starts_with("<html><head>\n    <meta name=\"viewport\""));
        assert!(full.contains("<script type=\"module\" src=\"/dist/app.js\"></script>") && full.contains("<meta charset=\"UTF-8\">"));
        assert!(full.ends_with("<title>t</title></head><body></body></html>"));
        assert!(ensure_required_head_tags("<html><body></body></html>").starts_with("<html>\n<head>\n    <meta name=\"viewport\""));
        assert!(ensure_required_head_tags("<div></div>").starts_with("<head>\n    <meta"));
        let complete = ensure_required_head_tags("<head></head>");
        assert_eq!(ensure_required_head_tags(&complete), complete, "nothing is added twice");
    }

    #[test]
    fn included_pages_lose_their_head() {
        assert_eq!(strip_head("<!DOCTYPE html><html lang=x><head><title>x</title></head><body class=a><p>hi</p></body></html>"), "<p>hi</p>");
    }

    #[test]
    fn transparent_background_is_injected_once() {
        let once = inject_transparent_background("<head></head><body></body>");
        assert!(once.contains("transparent-page-background-style") && once.find("<style").unwrap() < once.find("</head>").unwrap());
        assert_eq!(inject_transparent_background(&once), once);
        assert!(inject_transparent_background("<body class=a>x</body>").starts_with("<body class=a>\n<style"));
        assert!(inject_transparent_background("<p>x</p>").ends_with("\n<p>x</p>"));
    }

    #[test]
    fn body_controllers_merge_with_existing_ones() {
        assert_eq!(inject_body_controllers("<body class=a><p/></body>"), "<body data-controller=\"css\" class=a><p/></body>");
        assert_eq!(inject_body_controllers("<body data-controller=\"alert css\">"), "<body data-controller=\"alert css\">");
        assert_eq!(inject_body_controllers("<body data-controller='alert'>"), "<body data-controller=\"alert css\">");
        assert_eq!(inject_body_controllers("<head></head><p>x</p>"), "<head></head>\n<body data-controller=\"css\"><p>x</p>");
        assert_eq!(inject_body_controllers("<p>x</p>"), "<p>x</p>\n<body data-controller=\"css\">");
    }

    #[test]
    fn request_paths_map_to_files() {
        assert_eq!(candidates("/").unwrap(), ["index.html"]);
        assert_eq!(candidates("/alerts").unwrap(), ["alerts/index.html", "alerts.html"]);
        assert_eq!(candidates("/a/b.html").unwrap(), ["a/b.html"]);
        assert!(candidates("/a.png").is_none());
    }

    #[test]
    fn pages_expand_includes_and_detect_loops() {
        let root = std::env::temp_dir().join(format!("streambot-html-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("parts")).unwrap();
        fs::write(root.join("main.html"), "<html><head></head><body><template path=\"parts/box.html\"></template>|<template path='/parts/box.html'/></body></html>").unwrap();
        fs::write(root.join("parts/box.html"), "<html><head></head><body><b>box</b></body></html>").unwrap();
        fs::write(root.join("loop.html"), "<template path=\"loop2.html\">").unwrap();
        fs::write(root.join("loop2.html"), "<template path=\"loop.html\">").unwrap();
        fs::write(root.join("escape.html"), "<template path=\"../secret.html\">").unwrap();
        let rendered = page(&root, "/main").unwrap().unwrap();
        assert!(rendered.contains("<b>box</b>|<b>box</b>"), "{rendered}");
        assert!(rendered.contains("data-controller=\"css\"") && rendered.contains("transparent-page-background-style"));
        assert!(page(&root, "/loop").unwrap().unwrap_err().starts_with("circular template include detected: loop.html -> loop2.html -> loop.html"));
        assert!(page(&root, "/escape").unwrap().unwrap_err().starts_with("template path is outside allowed root"));
        assert!(page(&root, "/missing").is_none());
        fs::remove_dir_all(&root).unwrap();
    }
}
