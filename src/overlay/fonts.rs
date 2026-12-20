//! Overlay fonts (TS OverlayStyleManagementHelper font half, `FontListApi`, `FontDeleteApi`,
//! `FontCssDownloadApi`, `FontUploadApi`, `GET /fonts.css`). Fonts live in
//! `streambot-customization/fonts` and are served at `/fonts/...`; `/fonts.css` is generated from
//! them (one `@font-face` per file, a class per family, weight classes).
//!
//! Deviations: uploads are limited by the REST server (24 MB per file, 32 MB per request) instead
//! of 100 MB; `/fonts/...` is served without the one hour cache header.
use super::style::{ensure_directories, fonts_root, iso, locale_cmp};
use crate::{abstracts::api::{api_error, Api, ApiFuture, FnApi, UploadedFile}, config::managed::write_atomic_bytes, internal::log, macros::js, server::apis::register};
use anyhow::{anyhow, bail, Result};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use regex::Regex;
use serde_json::{json, Value};
use std::{io::Read, path::{Path, PathBuf}, sync::{LazyLock, Mutex}};
use unicode_normalization::UnicodeNormalization;

macro_rules! regex { ($pattern:expr) => {{ static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap()); &*RE }}; }

const EXTENSIONS: [&str; 5] = [".ttf", ".otf", ".woff", ".woff2", ".eot"];

/// `encodeURIComponent` leaves these alone.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'!').remove(b'~').remove(b'*').remove(b'\'').remove(b'(').remove(b')');

/// `path.extname`, lower case, with the dot (empty when there is none).
fn extension(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rfind('.') { Some(index) if index > 0 => base[index..].to_lowercase(), _ => String::new() }
}

fn is_font(name: &str) -> bool { EXTENSIONS.contains(&extension(name).as_str()) }

/// TS `sanitizeRelativePath`: no empty, `.` or `..` parts.
fn sanitize_relative(value: &str) -> String {
    value.replace('\\', "/").split('/').filter(|part| !part.is_empty() && *part != "." && *part != "..").collect::<Vec<_>>().join("/")
}

/// TS `resolveFontPath`: a path inside the fonts folder.
fn resolve(relative: &str) -> Result<PathBuf> {
    ensure_directories();
    let normalized = sanitize_relative(relative);
    if normalized.is_empty() { bail!("font path missing"); }
    let root = fonts_root();
    let resolved = root.join(&normalized);
    if !resolved.starts_with(&root) { bail!("font path must stay inside fonts directory"); }
    Ok(resolved)
}

// ---- reading font files ---------------------------------------------------------------------

fn slugify(value: &str) -> String {
    let ascii: String = value.nfkd().filter(|ch| !('\u{300}'..='\u{36f}').contains(ch)).collect();
    let slug = regex!(r"[^a-zA-Z0-9]+").replace_all(&ascii, "-").trim_matches('-').to_lowercase();
    if slug.is_empty() { "font".into() } else { slug }
}

fn humanize(value: &str) -> String {
    let spaced = regex!(r"[_-]+").replace_all(value, " ");
    let split = regex!(r"([a-z])([A-Z])").replace_all(&spaced, "$1 $2");
    regex!(r"\s+").replace_all(&split, " ").trim().to_owned()
}

/// The part of a name before its last extension (`path.basename(name, path.extname(name))`).
fn stem(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rfind('.') { Some(index) if index > 0 => base[..index].to_owned(), _ => base.to_owned() }
}

/// TS `inferFamily`: the folder, or the file name without weight and style words.
fn infer_family(relative: &str) -> String {
    let normalized = sanitize_relative(relative);
    let parts: Vec<&str> = normalized.split('/').filter(|part| !part.is_empty()).collect();
    if parts.len() > 1 { return humanize(parts[0]); }
    let base = stem(&normalized);
    let without_variable = regex!(r"(?i)[-_ ]?variablefont(?:[-_ ].*)?$").replace(&base, "").into_owned();
    let without_weight = regex!(r"(?i)[-_ ]?(thin|extralight|extra-light|ultralight|ultra-light|light|regular|normal|medium|semibold|semi-bold|demibold|demi-bold|bold|extrabold|extra-bold|ultrabold|ultra-bold|black|heavy|italic|oblique)+$")
        .replace(&without_variable, "").into_owned();
    humanize(if without_weight.is_empty() { &base } else { &without_weight })
}

fn infer_weight(file_name: &str) -> i64 {
    let name = file_name.to_lowercase();
    if name.contains("thin") { 100 }
    else if regex!(r"extra[-_ ]?light|ultra[-_ ]?light").is_match(&name) { 200 }
    else if regex!(r"(^|[-_ ])light").is_match(&name) { 300 }
    else if name.contains("medium") { 500 }
    else if regex!(r"semi[-_ ]?bold|demi[-_ ]?bold").is_match(&name) { 600 }
    else if regex!(r"extra[-_ ]?bold|ultra[-_ ]?bold").is_match(&name) { 800 }
    else if name.contains("black") || name.contains("heavy") { 900 }
    else if name.contains("bold") { 700 }
    else { 400 }
}

fn infer_style(file_name: &str) -> &'static str { if regex!(r"(?i)italic|oblique").is_match(file_name) { "italic" } else { "normal" } }

struct Axis { tag: String, min: f64, default: f64, max: f64 }

/// TS `readVariableFontAxes`: the `fvar` table of a raw TTF/OTF (WOFF would need decompressing).
fn read_axes(path: &Path) -> Vec<Axis> {
    let Ok(buffer) = std::fs::read(path) else { return Vec::new() };
    axes_of(&buffer).unwrap_or_default()
}

fn axes_of(buffer: &[u8]) -> Option<Vec<Axis>> {
    let u16_at = |offset: usize| buffer.get(offset..offset + 2).map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]) as usize);
    let u32_at = |offset: usize| buffer.get(offset..offset + 4).map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize);
    if buffer.len() < 12 { return None; }
    if !(u32_at(0)? == 0x0001_0000 || &buffer[0..4] == b"OTTO") { return None; }
    let (mut offset, mut length) = (None, 0);
    for index in 0..u16_at(4)? {
        let record = 12 + index * 16;
        if record + 16 > buffer.len() { break; }
        if &buffer[record..record + 4] == b"fvar" { offset = Some(u32_at(record + 8)?); length = u32_at(record + 12)?; break; }
    }
    let offset = offset?;
    if offset + 16 > buffer.len() || (length > 0 && offset + length > buffer.len()) { return None; }
    let (axes_offset, count, size) = (u16_at(offset + 4)?, u16_at(offset + 8)?, u16_at(offset + 10)?);
    if size < 20 { return None; }
    let fixed = |at: usize| u32_at(at).map(|value| value as u32 as i32 as f64 / 65536.0);
    let mut axes = Vec::new();
    for index in 0..count {
        let start = offset + axes_offset + index * size;
        if start + 20 > buffer.len() { break; }
        axes.push(Axis { tag: String::from_utf8_lossy(&buffer[start..start + 4]).into_owned(), min: fixed(start + 4)?, default: fixed(start + 8)?, max: fixed(start + 12)? });
    }
    Some(axes)
}

/// `Math.round`.
fn round(value: f64) -> i64 { (value + 0.5).floor() as i64 }

struct Font { name: String, path: String, url: String, family: String, class_name: String, weight: i64, weight_min: i64, weight_max: i64, style: &'static str, variable: bool, axes: Vec<Axis>, size: u64, modified: String }

impl Font {
    fn to_json(&self) -> Value {
        let axes: Vec<Value> = self.axes.iter().map(|axis| json!({"tag": axis.tag, "min": js::number(axis.min), "default": js::number(axis.default), "max": js::number(axis.max)})).collect();
        json!({"name": self.name, "path": self.path, "url": self.url, "family": self.family, "className": self.class_name, "weight": self.weight,
            "weightMin": self.weight_min, "weightMax": self.weight_max, "style": self.style, "variable": self.variable, "axes": axes, "size": self.size, "modified": self.modified})
    }
}

fn walk(directory: &Path, prefix: &str, result: &mut Vec<Font>) {
    let Ok(entries) = std::fs::read_dir(directory) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = sanitize_relative(&if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") });
        let full = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() { walk(&full, &relative, result); continue; }
        if !kind.is_file() || !is_font(&name) { continue; }
        let Ok(metadata) = std::fs::metadata(&full) else { continue };
        let family = infer_family(&relative);
        let axes = read_axes(&full);
        let fallback = infer_weight(&name);
        let (weight, weight_min, weight_max) = match axes.iter().find(|axis| axis.tag == "wght") {
            Some(axis) => (round(axis.default), round(axis.min), round(axis.max)),
            None => (fallback, fallback, fallback),
        };
        let url = format!("/fonts/{}", relative.split('/').map(|part| utf8_percent_encode(part, URI_COMPONENT).to_string()).collect::<Vec<_>>().join("/"));
        result.push(Font { name: name.clone(), path: relative, url, class_name: format!("font-{}", slugify(&family)), family, weight, weight_min, weight_max,
            style: infer_style(&name), variable: !axes.is_empty(), axes, size: metadata.len(), modified: iso(metadata.modified()) });
    }
}

fn fonts() -> Vec<Font> {
    ensure_directories();
    let mut result = Vec::new();
    walk(&fonts_root(), "", &mut result);
    result.sort_by(|a, b| locale_cmp(&a.family, &b.family).then(a.weight.cmp(&b.weight)).then_with(|| locale_cmp(&a.path, &b.path)));
    result
}

/// TS `listFontFiles`.
pub fn list() -> Vec<Value> { fonts().iter().map(Font::to_json).collect() }

// ---- the stylesheet -------------------------------------------------------------------------

fn css_format(extension: &str) -> Option<&'static str> {
    match extension { ".woff2" => Some("woff2"), ".woff" => Some("woff"), ".ttf" => Some("truetype"), ".otf" => Some("opentype"), ".eot" => Some("embedded-opentype"), _ => None }
}

fn generate(fonts: &[Font]) -> String {
    if fonts.is_empty() { return String::new(); }
    let quote = |family: &str| family.replace('"', "\\\"");
    let faces = fonts.iter().map(|font| {
        let source = match css_format(&extension(&font.name)) { Some(format) => format!("url(\"{}\") format(\"{format}\")", font.url), None => format!("url(\"{}\")", font.url) };
        let weight = if font.variable && font.weight_min != font.weight_max { format!("{} {}", font.weight_min, font.weight_max) } else { font.weight.to_string() };
        format!("@font-face {{\n    font-family: \"{}\";\n    src: {source};\n    font-weight: {weight};\n    font-style: {};\n    font-display: swap;\n}}", quote(&font.family), font.style)
    });
    let mut seen = std::collections::HashSet::new();
    let classes = fonts.iter().filter(|font| seen.insert(font.class_name.clone()))
        .map(|font| format!(".{} {{\n    font-family: \"{}\", sans-serif;\n}}", font.class_name, quote(&font.family)));
    let weights = [(100, "thin"), (200, "extra-light"), (300, "light"), (400, "normal"), (500, "medium"), (600, "semi-bold"), (700, "bold"), (800, "extra-bold"), (900, "black")]
        .map(|(weight, name)| format!(".font-{name} {{\n    font-weight: {weight};\n}}"));
    faces.chain(classes).chain(weights).collect::<Vec<_>>().join("\n\n")
}

struct Cache { signature: String, css: String }

static CACHE: Mutex<Cache> = Mutex::new(Cache { signature: String::new(), css: String::new() });

fn invalidate() { let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner()); cache.signature.clear(); cache.css.clear(); }

/// TS `getGeneratedFontCss`: cached until a font file changes.
pub fn generated_css() -> String {
    let fonts = fonts();
    let signature = fonts.iter().map(|font| format!("{}:{}:{}", font.path, font.size, font.modified)).collect::<Vec<_>>().join("|");
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.signature == signature { return cache.css.clone(); }
    cache.css = generate(&fonts);
    cache.signature = signature;
    cache.css.clone()
}

// ---- adding and removing --------------------------------------------------------------------

/// TS `addFontFile`: returns the path below the fonts folder.
fn add_file(file_name: &str, data: &[u8], folder: &str) -> Result<String> {
    ensure_directories();
    let ext = extension(file_name);
    if !EXTENSIONS.contains(&ext.as_str()) { bail!("unsupported font type: {}", if ext.is_empty() { "unknown" } else { &ext }); }
    let safe = file_name.rsplit('/').next().unwrap_or(file_name);
    let relative = sanitize_relative(&format!("{folder}/{safe}"));
    write_atomic_bytes(&resolve(&relative)?, data)?;
    invalidate();
    Ok(relative)
}

/// One uncompressed entry of an archive is never larger than this.
const MAX_ENTRY_BYTES: u64 = 100 * 1024 * 1024;

/// TS `addFontUpload`: a font file, or every font of a ZIP.
fn add_upload(file_name: &str, data: &[u8], folder: &str) -> Result<Vec<String>> {
    let ext = extension(file_name);
    if EXTENSIONS.contains(&ext.as_str()) { return Ok(vec![add_file(file_name, data, folder)?]); }
    if ext != ".zip" { bail!("only TTF, OTF, WOFF, WOFF2, EOT and ZIP files are supported"); }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(data)).map_err(|error| anyhow!("could not read the ZIP: {error}"))?;
    let base = stem(file_name);
    let base = regex!(r"[^a-zA-Z0-9._ -]+").replace_all(&base, "-");
    let base = regex!(r"^\.+|\.+$").replace_all(&base, "").trim().to_owned();
    let base = if base.is_empty() { "font-pack".to_owned() } else { base };

    let mut entries: Vec<(usize, String)> = Vec::new();
    for index in 0..archive.len() {
        let Ok(entry) = archive.by_index(index) else { continue };
        if entry.is_dir() { continue; }
        let Ok(name) = entry.name() else { continue };
        let path = sanitize_relative(&name);
        if !path.is_empty() && is_font(&path) { entries.push((index, path)); }
    }
    let top_levels: std::collections::HashSet<&str> = entries.iter().filter(|(_, path)| path.contains('/')).filter_map(|(_, path)| path.split('/').next()).collect();
    // A meaningful archive root (Orbitron/...) is kept; flat archives go below the ZIP name so the family can be derived.
    let preserve_root = entries.iter().all(|(_, path)| path.contains('/')) && top_levels.len() == 1;

    let mut added = Vec::new();
    for (index, path) in &entries {
        let stored = if preserve_root { path.clone() } else { format!("{base}/{path}") };
        let relative = sanitize_relative(&format!("{folder}/{stored}"));
        let target = resolve(&relative)?;
        let mut bytes = Vec::new();
        archive.by_index(*index)?.take(MAX_ENTRY_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_ENTRY_BYTES { bail!("{path} in the ZIP is too large"); }
        write_atomic_bytes(&target, &bytes)?;
        added.push(relative);
    }
    if added.is_empty() { bail!("ZIP did not contain any supported font files"); }
    invalidate();
    Ok(added)
}

/// TS `deleteFont`: a font or a folder; folders left empty are removed up to the fonts folder.
fn delete(relative: &str) -> Result<()> {
    let target = resolve(relative)?;
    if !target.exists() { bail!("font not found"); }
    if target.is_dir() { std::fs::remove_dir_all(&target)?; } else { std::fs::remove_file(&target)?; }
    let root = fonts_root();
    let mut current = target.parent().map(Path::to_path_buf);
    while let Some(directory) = current.filter(|directory| directory.starts_with(&root) && *directory != root) {
        match std::fs::read_dir(&directory).map(|mut entries| entries.next().is_none()) {
            Ok(true) => { if let Err(error) = std::fs::remove_dir(&directory) { log::warn(&format!("failed to clean empty font directory: {error}")); break; } }
            Ok(false) => break,
            Err(error) => { log::warn(&format!("failed to clean empty font directory: {error}")); break; }
        }
        current = directory.parent().map(Path::to_path_buf);
    }
    invalidate();
    Ok(())
}

// ---- APIs -----------------------------------------------------------------------------------

/// `overlay/fonts/upload`: multipart; the answer is the bare object (TS called `res.json` itself).
struct UploadApi;

impl Api for UploadApi {
    fn rest_endpoint(&self) -> Option<&str> { Some("overlay/fonts/upload") }
    fn rest_post(&self) -> bool { true }
    fn raw_response(&self) -> bool { true }
    fn handle(&self, _data: Value) -> ApiFuture<'_> { Box::pin(async { api_error("expected multipart/form-data") }) }
    fn handle_upload(&self, data: Value, files: Vec<UploadedFile>) -> ApiFuture<'_> {
        Box::pin(async move {
            let folder = ["path", "target_path", "targetPath"].iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).map(js::to_string).unwrap_or_default();
            let result = tokio::task::spawn_blocking(move || -> Result<Value> {
                if files.is_empty() { bail!("no font files uploaded"); }
                let mut added = Vec::new();
                for file in files { added.extend(add_upload(&file.file_name.unwrap_or_default(), &file.data, &folder)?); }
                Ok(json!({"status": "okay", "added": added, "files": list(), "generated_css": generated_css()}))
            }).await.unwrap_or_else(|error| Err(anyhow!("font upload failed: {error}")));
            result.unwrap_or_else(|error| json!({"error": true, "message": error.to_string()}))
        })
    }
}

pub fn register_apis() -> std::result::Result<(), String> {
    register(FnApi::get("overlay/fonts", "overlay_fonts_list", |_| async move {
        tokio::task::spawn_blocking(|| json!({"files": list(), "generated_css": generated_css()})).await.unwrap_or_else(api_error)
    }))?;
    register(FnApi::get("overlay/fonts/delete", "overlay_fonts_delete", |data| async move {
        let path = data.get("path").filter(|value| !value.is_null()).map(js::to_string).unwrap_or_default();
        tokio::task::spawn_blocking(move || match delete(&path) {
            Ok(()) => json!({"status": "okay", "files": list(), "generated_css": generated_css()}),
            Err(error) => api_error(error),
        }).await.unwrap_or_else(api_error)
    }))?;
    register(FnApi::get("overlay/fonts/download", "overlay_fonts_download", |_| async move {
        tokio::task::spawn_blocking(|| json!({"filename": "fonts.css", "type": "text/css", "content": generated_css()})).await.unwrap_or_else(api_error)
    }))?;
    register(UploadApi)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    use super::super::style::TEST_SERIAL as SERIAL;

    fn reset() { let _ = std::fs::remove_dir_all(super::super::style::customization_root()); invalidate(); }

    /// A raw TrueType font with an `fvar` table of the given axes (tag, min, default, max).
    fn variable_font(axes: &[(&str, f64, f64, f64)]) -> Vec<u8> {
        let mut table = Vec::new();
        table.extend([0, 1, 0, 0]);
        table.extend(16u16.to_be_bytes());
        table.extend(2u16.to_be_bytes());
        table.extend((axes.len() as u16).to_be_bytes());
        table.extend(20u16.to_be_bytes());
        table.extend(0u16.to_be_bytes());
        table.extend(0u16.to_be_bytes());
        for (tag, min, default, max) in axes {
            table.extend(tag.as_bytes());
            for value in [min, default, max] { table.extend(((value * 65536.0) as i32).to_be_bytes()); }
            table.extend([0, 0, 0, 0]);
        }
        let mut font = Vec::new();
        font.extend([0, 1, 0, 0]);
        font.extend(1u16.to_be_bytes());
        font.extend([0; 6]);
        font.extend(b"fvar");
        font.extend(0u32.to_be_bytes());
        font.extend(28u32.to_be_bytes());
        font.extend((table.len() as u32).to_be_bytes());
        font.extend(table);
        font
    }

    #[test]
    fn the_tests_never_use_the_real_config() {
        assert!(fonts_root().starts_with(std::env::temp_dir()));
    }

    #[test]
    fn families_weights_and_styles_come_from_the_names() {
        for (path, family) in [("Montserrat-BlackItalic.ttf", "Montserrat"), ("Tomorrow-ExtraLight.ttf", "Tomorrow"), ("Doto-VariableFont_ROND,wght.ttf", "Doto"),
            ("Orbitron/Orbitron-Bold.ttf", "Orbitron"), ("My_Font.woff2", "My Font"), ("Regular.ttf", "Regular"), ("OpenSans-SemiBold.otf", "Open Sans")] {
            assert_eq!(infer_family(path), family, "{path}");
        }
        assert_eq!((infer_weight("Montserrat-Thin.ttf"), infer_weight("X-ExtraLight.ttf"), infer_weight("X-Light.ttf"), infer_weight("X-Medium.ttf"), infer_weight("X-SemiBold.ttf"),
            infer_weight("X-ExtraBold.ttf"), infer_weight("X-Black.ttf"), infer_weight("X-Bold.ttf"), infer_weight("X-Regular.ttf")), (100, 200, 300, 500, 600, 800, 900, 700, 400));
        assert_eq!((infer_style("a-BoldItalic.ttf"), infer_style("a.ttf")), ("italic", "normal"));
        assert_eq!((slugify("Open Sans"), slugify("Äpfel & Öl"), slugify("***")), ("open-sans".into(), "apfel-ol".into(), "font".into()));
    }

    #[test]
    fn variable_axes_are_read_from_the_fvar_table() {
        let axes = axes_of(&variable_font(&[("ROND", 0.0, 0.0, 100.0), ("wght", 100.0, 400.0, 900.0)])).unwrap();
        assert_eq!(axes.iter().map(|axis| (axis.tag.as_str(), axis.min, axis.default, axis.max)).collect::<Vec<_>>(), [("ROND", 0.0, 0.0, 100.0), ("wght", 100.0, 400.0, 900.0)]);
        assert!(axes_of(b"not a font at all").is_none());
        assert!(axes_of(&[0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none());
    }

    #[tokio::test]
    async fn fonts_are_listed_with_urls_and_a_stylesheet() {
        let _guard = SERIAL.lock().await;
        reset();
        add_file("Doto-VariableFont_ROND,wght.ttf", &variable_font(&[("ROND", 0.0, 0.0, 100.0), ("wght", 100.0, 400.0, 900.0)]), "").unwrap();
        add_file("Montserrat-BoldItalic.ttf", b"x", "").unwrap();
        add_file("Montserrat-Regular.ttf", b"x", "").unwrap();
        let fonts = list();
        assert_eq!(fonts.iter().map(|font| font["name"].as_str().unwrap()).collect::<Vec<_>>(), ["Doto-VariableFont_ROND,wght.ttf", "Montserrat-Regular.ttf", "Montserrat-BoldItalic.ttf"]);
        let doto = &fonts[0];
        assert_eq!((doto["url"].clone(), doto["family"].clone(), doto["className"].clone(), doto["variable"].clone()), (json!("/fonts/Doto-VariableFont_ROND%2Cwght.ttf"), json!("Doto"), json!("font-doto"), json!(true)));
        assert_eq!((doto["weight"].clone(), doto["weightMin"].clone(), doto["weightMax"].clone()), (json!(400), json!(100), json!(900)));
        assert_eq!(doto["axes"][0], json!({"tag": "ROND", "min": 0, "default": 0, "max": 100}));
        assert_eq!(fonts[2]["style"], "italic");
        let css = generated_css();
        assert!(css.starts_with("@font-face {\n    font-family: \"Doto\";\n    src: url(\"/fonts/Doto-VariableFont_ROND%2Cwght.ttf\") format(\"truetype\");\n    font-weight: 100 900;\n    font-style: normal;\n    font-display: swap;\n}"), "{css}");
        assert_eq!(css.matches(".font-montserrat {").count(), 1);
        assert!(css.ends_with(".font-black {\n    font-weight: 900;\n}"));
        reset();
        assert_eq!(generated_css(), "");
    }

    #[tokio::test]
    async fn uploads_zips_and_deletes_stay_inside_the_fonts_folder() {
        let _guard = SERIAL.lock().await;
        reset();
        assert_eq!(add_file("x.exe", b"x", "").unwrap_err().to_string(), "unsupported font type: .exe");
        assert_eq!(add_file("noext", b"x", "").unwrap_err().to_string(), "unsupported font type: unknown");
        assert_eq!(add_file("../evil.ttf", b"x", "../..").unwrap(), "evil.ttf");
        assert_eq!(add_upload("notes.txt", b"x", "").unwrap_err().to_string(), "only TTF, OTF, WOFF, WOFF2, EOT and ZIP files are supported");

        let zip_of = |names: &[&str]| {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            for name in names { writer.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap(); writer.write_all(b"font").unwrap(); }
            writer.finish().unwrap().into_inner()
        };
        // a folder inside the archive is kept, a flat archive goes below the archive name
        assert_eq!(add_upload("pack.zip", &zip_of(&["Orbitron/Orbitron-Bold.ttf", "Orbitron/readme.txt"]), "").unwrap(), ["Orbitron/Orbitron-Bold.ttf"]);
        assert_eq!(add_upload("My Pack!.zip", &zip_of(&["A-Regular.otf", "B-Bold.otf"]), "").unwrap(), ["My Pack-/A-Regular.otf", "My Pack-/B-Bold.otf"]);
        assert_eq!(add_upload("slip.zip", &zip_of(&["../../escape.ttf"]), "").unwrap(), ["slip/escape.ttf"]);
        assert_eq!(add_upload("none.zip", &zip_of(&["readme.txt"]), "").unwrap_err().to_string(), "ZIP did not contain any supported font files");
        assert!(add_upload("broken.zip", b"nope", "").is_err());
        assert!(fonts_root().join("evil.ttf").exists() && fonts_root().join("slip/escape.ttf").exists());

        delete("Orbitron/Orbitron-Bold.ttf").unwrap();
        assert!(!fonts_root().join("Orbitron").exists(), "the empty folder is removed");
        assert!(fonts_root().exists(), "but never the fonts folder");
        delete("My Pack-").unwrap();
        assert_eq!(delete("missing.ttf").unwrap_err().to_string(), "font not found");
        assert_eq!(delete("").unwrap_err().to_string(), "font path missing");
        assert_eq!(delete("../..").unwrap_err().to_string(), "font path missing");
        reset();
    }
}
