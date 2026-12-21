//! The compression of the media files (TS AssetTuneHelper): videos -> webm, images -> webp,
//! audio -> opus, written to `compressed_assets/` next to the originals' relative paths.
//! ffmpeg/ffprobe go through `Exec`, so the tests never start a real encoder.
use crate::{config::{file::config_root, settings}, internal::log, macros::js};
use regex::Regex;
use serde_json::{json, Value};
use std::{future::Future, path::{Path, PathBuf}, pin::Pin, sync::Arc};

pub type ExecFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
/// `(binary, args)` -> stdout; the error carries what the tool printed on stderr.
pub type Exec = Arc<dyn Fn(String, Vec<String>) -> ExecFuture + Send + Sync>;

pub fn process_exec() -> Exec {
    Arc::new(|program, args| Box::pin(async move {
        let output = tokio::process::Command::new(&program).args(&args).stdin(std::process::Stdio::null()).output().await.map_err(|error| error.to_string())?;
        if output.status.success() { Ok(String::from_utf8_lossy(&output.stdout).into_owned()) }
        else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            Err(if stderr.is_empty() { format!("{program} exited with {}", output.status) } else { stderr })
        }
    }))
}

// --- file kinds -------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind { Video, Image, Audio }

impl Kind {
    /// The extension of the compressed file.
    pub fn compressed_extension(self) -> &'static str { match self { Kind::Video => "webm", Kind::Image => "webp", Kind::Audio => "opus" } }
}

fn extension(path: &str) -> Option<String> { path.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()) }

/// TS `videoRegex` / `imageRegex` / `audioRegex`.
pub fn kind_of(path: &str) -> Option<Kind> {
    match extension(path)?.as_str() {
        "mp4" | "webm" => Some(Kind::Video),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "avif" | "svg" => Some(Kind::Image),
        "mp3" => Some(Kind::Audio),
        _ => None,
    }
}

/// `a/b.mp4` -> `a/b.webm` (TS `compressedRelativePath`).
pub fn compressed_relative(relative: &str) -> Option<String> {
    let kind = kind_of(relative)?;
    let (stem, _) = relative.rsplit_once('.')?;
    Some(format!("{stem}.{}", kind.compressed_extension()))
}

/// TS `getAssetFile`: the plain path for other files, else the original and its compressed version (if there is one).
pub fn asset_file_in(compressed_root: &Path, relative: &str) -> Value {
    if relative.is_empty() { return Value::Null; }
    let Some(compressed) = compressed_relative(relative) else { return json!(relative) };
    let exists = compressed_root.join(&compressed).exists();
    json!({"original": relative, "compressed": if exists { json!(format!("compressed/{compressed}")) } else { Value::Null }})
}

/// Every file below `dir` (TS `getAssetFiles`), in directory order.
pub fn files_below(dir: &Path, matches: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() { files.extend(files_below(&path, matches)); }
        else if kind.is_file() && matches(&entry.file_name().to_string_lossy()) { files.push(path); }
    }
    files
}

// --- encoder choice -----------------------------------------------------------------------------------------

/// What the machine offers (TS `initFfmpeg` probes it with `ffmpeg -encoders/-hwaccels`).
#[derive(Default, Clone)]
pub struct Capabilities {
    pub encoders: String,
    pub accels: String,
    pub intel_gpu: bool,
    pub nvidia_gpu: bool,
    pub vaapi_device: String,
    pub vaapi_device_ok: bool,
}

#[derive(Default, Clone, Copy)]
pub struct Disabled { pub nvenc: bool, pub amf: bool, pub qsv: bool, pub vaapi: bool }

fn has_word(text: &str, word: &str) -> bool { Regex::new(&format!(r"\b{}\b", regex::escape(word))).is_ok_and(|pattern| pattern.is_match(text)) }

fn strings(parts: &[&str]) -> Vec<String> { parts.iter().map(|part| (*part).to_owned()).collect() }

/// The `(input args, output args)` of the generic video encode (TS `initFfmpeg`).
pub fn choose_encoder(codec: &str, caps: &Capabilities, disabled: Disabled) -> (Vec<String>, Vec<String>) {
    let vp9 = || strings(&["-c:v", "libvpx-vp9", "-crf", "30", "-b:v", "0", "-c:a", "libopus", "-b:a", "128k"]);
    if codec != "av1" { return (Vec::new(), vp9()); }

    let has = |word: &str| has_word(&caps.encoders, word);
    let nvenc = !disabled.nvenc && has("av1_nvenc") && caps.nvidia_gpu;
    let amf = !disabled.amf && has("av1_amf");
    let qsv = !disabled.qsv && has("av1_qsv") && caps.intel_gpu && caps.vaapi_device_ok;
    let vaapi = !disabled.vaapi && has("av1_vaapi") && caps.vaapi_device_ok;
    let audio = ["-c:a", "libopus", "-b:a", "128k"];
    let with_audio = |mut head: Vec<String>| { head.extend(strings(&audio)); head };

    if nvenc {
        let input = if has_word(&caps.accels.to_lowercase(), "cuda") { strings(&["-hwaccel", "cuda"]) } else { Vec::new() };
        (input, with_audio(strings(&["-c:v", "av1_nvenc", "-preset", "p5", "-b:v", "5M", "-maxrate", "5M"])))
    } else if amf {
        (Vec::new(), with_audio(strings(&["-c:v", "av1_amf", "-quality", "balanced", "-b:v", "5M", "-maxrate", "5M"])))
    } else if qsv {
        let input = if has_word(&caps.accels.to_lowercase(), "qsv") { strings(&["-hwaccel", "qsv"]) } else { Vec::new() };
        (input, with_audio(strings(&["-c:v", "av1_qsv", "-preset", "medium", "-b:v", "5M", "-maxrate", "5M"])))
    } else if vaapi {
        (strings(&["-hwaccel", "vaapi", "-vaapi_device", &caps.vaapi_device]), with_audio(strings(&["-vf", "format=nv12,hwupload", "-c:v", "av1_vaapi", "-b:v", "5M", "-maxrate", "5M"])))
    } else if has("libsvtav1") {
        (Vec::new(), with_audio(strings(&["-c:v", "libsvtav1", "-preset", "6", "-crf", "30", "-b:v", "0"])))
    } else if has("libaom-av1") {
        (Vec::new(), with_audio(strings(&["-c:v", "libaom-av1", "-crf", "30", "-b:v", "0"])))
    } else {
        (Vec::new(), vp9())
    }
}

/// Vendors of the graphics cards from sysfs (`0x8086` Intel, `0x10de` NVIDIA); `(intel, nvidia)`.
pub fn gpu_vendors(drm: &Path) -> (bool, bool) {
    let (mut intel, mut nvidia) = (false, false);
    for entry in std::fs::read_dir(drm).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || name.contains('-') { continue; }
        match std::fs::read_to_string(entry.path().join("device/vendor")).unwrap_or_default().trim() { "0x8086" => intel = true, "0x10de" => nvidia = true, _ => {} }
    }
    (intel, nvidia)
}

struct Tools { ffmpeg: String, ffprobe: String, input_args: Vec<String>, output_args: Vec<String> }

fn setting_text(settings: &Value, key: &str) -> String { settings.get(key).filter(|v| js::truthy(v)).map(|v| js::to_string(v).trim().to_owned()).unwrap_or_default() }

fn first_non_empty(values: &[String], fallback: &str) -> String { values.iter().find(|value| !value.is_empty()).cloned().unwrap_or_else(|| fallback.to_owned()) }

async fn init_tools(exec: &Exec, tune: &Value) -> Tools {
    let env = |key: &str| std::env::var(key).unwrap_or_default().trim().to_owned();
    let ffmpeg = first_non_empty(&[setting_text(tune, "ffmpeg_bin"), env("FFMPEG_BIN")], "ffmpeg");
    let ffprobe = first_non_empty(&[setting_text(tune, "ffprobe_bin"), env("FFPROBE_BIN")], "ffprobe");
    let codec = first_non_empty(&[setting_text(tune, "codec"), env("VIDEO_PROCESSING_CODEC"), env("VIDEO_PROCCESSING_CODEC")], "vp9").to_lowercase();

    // A failing tool still prints its list on one of the streams; either is taken.
    let capture = |args: &[&str]| { let (exec, ffmpeg, args) = (exec.clone(), ffmpeg.clone(), strings(args)); async move { exec(ffmpeg, args).await.unwrap_or_else(|error| error) } };
    let (encoders, accels) = tokio::join!(capture(&["-hide_banner", "-v", "error", "-encoders"]), capture(&["-hide_banner", "-v", "error", "-hwaccels"]));
    let (intel_gpu, nvidia_gpu) = tokio::task::spawn_blocking(|| gpu_vendors(Path::new("/sys/class/drm")))
        .await.unwrap_or_default();
    let vaapi_device = first_non_empty(&[env("VAAPI_DEVICE")], "/dev/dri/renderD128");
    let vaapi_device_ok = tokio::fs::File::open(&vaapi_device).await.is_ok();
    let disabled = Disabled { nvenc: js::truthy(&tune["disable_nv"]), amf: js::truthy(&tune["disable_amf"]), qsv: js::truthy(&tune["disable_qsv"]), vaapi: js::truthy(&tune["disable_vaapi"]) };
    let (input_args, output_args) = choose_encoder(&codec, &Capabilities { encoders, accels, intel_gpu, nvidia_gpu, vaapi_device, vaapi_device_ok }, disabled);
    Tools { ffmpeg, ffprobe, input_args, output_args }
}

// --- video probing --------------------------------------------------------------------------------------------

#[derive(Default, Debug, PartialEq)]
pub struct VideoProbe { pub codec: Option<String>, pub has_alpha: bool }

fn is_alpha_pixel_format(format: &Option<String>) -> bool {
    let Some(format) = format else { return false };
    let format = format.to_lowercase();
    format.starts_with("yuva") || ["rgba", "bgra", "argb", "abgr", "gbrap", "ya"].iter().any(|part| format.contains(part))
}

/// `ffprobe -of json` of the first video stream.
pub fn parse_video_probe(output: &str) -> VideoProbe {
    let Ok(parsed) = serde_json::from_str::<Value>(output) else { return VideoProbe::default() };
    let stream = &parsed["streams"][0];
    let text = |value: &Value| value.as_str().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned);
    let (codec, pix_fmt, alpha_mode) = (text(&stream["codec_name"]), text(&stream["pix_fmt"]), text(&stream["tags"]["alpha_mode"]));
    VideoProbe { codec, has_alpha: alpha_mode.is_some_and(|mode| mode != "0") || is_alpha_pixel_format(&pix_fmt) }
}

async fn probe_video(exec: &Exec, ffprobe: &str, file: &Path) -> VideoProbe {
    let args = strings(&["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name,pix_fmt:stream_tags=alpha_mode", "-of", "json"]);
    match exec(ffprobe.to_owned(), [args, vec![file.to_string_lossy().into_owned()]].concat()).await { Ok(output) => parse_video_probe(&output), Err(_) => VideoProbe::default() }
}

/// TS `buildVideoTranscodeArgs`: alpha sources always take VP9 + yuva420p (WebM VP8/VP9 sources decode with libvpx).
fn video_args(input: &Path, output: &Path, tools: &Tools, probe: &VideoProbe) -> Vec<String> {
    let (input, output) = (input.to_string_lossy().into_owned(), output.to_string_lossy().into_owned());
    if probe.has_alpha {
        let is_webm = input.to_lowercase().ends_with(".webm");
        let decoder = match (is_webm, probe.codec.as_deref()) { (true, Some("vp8")) => strings(&["-c:v", "libvpx"]), (true, Some("vp9")) => strings(&["-c:v", "libvpx-vp9"]), _ => Vec::new() };
        return [decoder, strings(&["-i", &input, "-c:v", "libvpx-vp9", "-pix_fmt", "yuva420p", "-crf", "30", "-b:v", "0", "-c:a", "libopus", "-b:a", "128k", &output])].concat();
    }
    [tools.input_args.clone(), strings(&["-i", &input]), tools.output_args.clone(), vec![output]].concat()
}

// --- compression ------------------------------------------------------------------------------------------------

fn number_or(value: &Value, fallback: f64) -> String {
    let number = js::to_number(value);
    js::to_string(&js::number(if number.is_finite() { number } else { fallback }))
}

fn preview(arg: &str) -> String { if arg.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\')) { serde_json::to_string(arg).unwrap_or_default() } else { arg.to_owned() } }

/// TS `compressAssets`: `file` compresses just that one (always forced), else the whole library.
/// Returns whether the library changed (the caller announces it).
pub async fn compress_assets(force: bool, file: Option<&Path>) -> bool { compress_with(&process_exec(), &config_root(), &settings::section("asset_tune"), force, file).await }

pub async fn compress_with(exec: &Exec, root: &Path, tune: &Value, force: bool, file: Option<&Path>) -> bool {
    let (assets, compressed) = (root.join("assets"), root.join("compressed_assets"));
    let jobs: Vec<(Kind, PathBuf)> = if let Some(file) = file {
        if !tokio::fs::try_exists(file).await.unwrap_or(false) { log::warn(&format!("File not found: {}", file.display())); return false; }
        if !file.starts_with(&assets) { log::warn(&format!("File must be inside assets directory: {}", assets.display())); return false; }
        let Some(kind) = kind_of(&file.to_string_lossy()) else {
            log::warn(&format!("Unsupported file type: {}", file.display()));
            return false;
        };
        vec![(kind, file.to_path_buf())]
    } else {
        // A recovery request can walk a large library. Keep that work off the REST
        // event loop and visit the directory once for all three media kinds.
        let directory = assets.clone();
        match tokio::task::spawn_blocking(move || {
            files_below(&directory, &|name| kind_of(name).is_some()).into_iter()
                .filter_map(|path| kind_of(&path.to_string_lossy()).map(|kind| (kind, path)))
                .collect()
        }).await {
            Ok(jobs) => jobs,
            Err(error) => {
                log::warn(&format!("Could not scan assets for compression: {error}"));
                return false;
            }
        }
    };

    let tools = init_tools(exec, tune).await;
    let force = force || file.is_some();
    if force && file.is_none() { log::notice("Force compressing assets"); }
    let image_quality = number_or(&tune["image_compress_percent"], 75.0);
    let image_level = number_or(&tune["image_compress_level"], 4.0);
    let audio_bitrate = ["audio_bitrate", "audio_compress_bitrate"].iter().map(|key| setting_text(tune, key)).find(|text| !text.is_empty()).unwrap_or_else(|| "128k".to_owned());

    for kind in [Kind::Video, Kind::Image, Kind::Audio] {
        let count = jobs.iter().filter(|(job, _)| *job == kind).count();
        if count == 0 { continue; }
        log::regular(&format!("Compressing {count} {} asset(s)...", match kind { Kind::Video => "video", Kind::Image => "image", Kind::Audio => "audio" }));
        for (_, source) in jobs.iter().filter(|(job, _)| *job == kind) {
            let Ok(relative) = source.strip_prefix(&assets) else { continue };
            let Some(relative) = compressed_relative(&relative.to_string_lossy()) else { continue };
            let target = compressed.join(relative);
            if let Some(parent) = target.parent() { let _ = tokio::fs::create_dir_all(parent).await; }
            if tokio::fs::try_exists(&target).await.unwrap_or(false) {
                if !force { continue; }
                let _ = tokio::fs::remove_file(&target).await;
            }
            log::notice(&format!("Compressing {} to {}", source.display(), target.display()));

            let (input, output) = (source.to_string_lossy().into_owned(), target.to_string_lossy().into_owned());
            let args = match kind {
                Kind::Video => { let probe = probe_video(exec, &tools.ffprobe, source).await; video_args(source, &target, &tools, &probe) }
                Kind::Image => strings(&["-i", &input, "-c:v", "libwebp", "-q:v", &image_quality, "-compression_level", &image_level, &output]),
                Kind::Audio => strings(&["-i", &input, "-vn", "-c:a", "libopus", "-b:a", &audio_bitrate, &output]),
            };
            log::debug(&format!("{} {}", tools.ffmpeg, args.iter().map(|arg| preview(arg)).collect::<Vec<_>>().join(" ")));
            if let Err(error) = exec(tools.ffmpeg.clone(), args).await {
                log::error(&format!("Compressing {} failed:", source.display()));
                log::error(&error);
            }
            // A failed run can leave an empty file behind; it would count as "already compressed".
            if tokio::fs::metadata(&target).await.is_ok_and(|meta| meta.len() == 0) {
                let _ = tokio::fs::remove_file(&target).await;
                log::notice(&format!("Deleted empty compressed asset: {}", target.display()));
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn kinds_and_compressed_names_follow_the_extension() {
        assert_eq!((kind_of("a/B.MP4"), kind_of("x.mp3"), kind_of("x.PNG"), kind_of("x.txt"), kind_of("noext")), (Some(Kind::Video), Some(Kind::Audio), Some(Kind::Image), None, None));
        assert_eq!((compressed_relative("a/b.mp4").as_deref(), compressed_relative("a/b.c.png").as_deref(), compressed_relative("x.mp3").as_deref(), compressed_relative("x.txt")), (Some("a/b.webm"), Some("a/b.c.webp"), Some("x.opus"), None));
    }

    #[test]
    fn av1_picks_the_first_usable_encoder() {
        let caps = Capabilities { encoders: "av1_nvenc libsvtav1 libaom-av1".into(), accels: "cuda vaapi".into(), nvidia_gpu: true, ..Capabilities::default() };
        let (input, output) = choose_encoder("av1", &caps, Disabled::default());
        assert_eq!((input, output[1].as_str()), (strings(&["-hwaccel", "cuda"]), "av1_nvenc"));
        // Disabled or without the GPU, the software encoders follow; unknown codecs are VP9.
        assert_eq!(choose_encoder("av1", &caps, Disabled { nvenc: true, ..Disabled::default() }).1[1], "libsvtav1");
        assert_eq!(choose_encoder("av1", &Capabilities { encoders: "libaom-av1".into(), ..Capabilities::default() }, Disabled::default()).1[1], "libaom-av1");
        assert_eq!(choose_encoder("av1", &Capabilities::default(), Disabled::default()).1[1], "libvpx-vp9");
        assert_eq!(choose_encoder("vp9", &caps, Disabled::default()), (Vec::new(), strings(&["-c:v", "libvpx-vp9", "-crf", "30", "-b:v", "0", "-c:a", "libopus", "-b:a", "128k"])));
        let vaapi = Capabilities { encoders: "av1_vaapi".into(), vaapi_device: "/dev/dri/x".into(), vaapi_device_ok: true, ..Capabilities::default() };
        assert_eq!(choose_encoder("av1", &vaapi, Disabled::default()).0, strings(&["-hwaccel", "vaapi", "-vaapi_device", "/dev/dri/x"]));
    }

    #[test]
    fn the_probe_detects_alpha() {
        assert_eq!(parse_video_probe(r#"{"streams":[{"codec_name":"vp9","pix_fmt":"yuva420p"}]}"#), VideoProbe { codec: Some("vp9".into()), has_alpha: true });
        assert_eq!(parse_video_probe(r#"{"streams":[{"codec_name":"h264","pix_fmt":"yuv420p","tags":{"alpha_mode":"1"}}]}"#).has_alpha, true);
        assert_eq!(parse_video_probe(r#"{"streams":[{"codec_name":"h264","pix_fmt":"yuv420p","tags":{"alpha_mode":"0"}}]}"#).has_alpha, false);
        assert_eq!(parse_video_probe("garbage"), VideoProbe::default());
    }

    #[test]
    fn gpu_vendors_come_from_sysfs() {
        let drm = std::env::temp_dir().join(format!("streambot-drm-{}", uuid::Uuid::new_v4()));
        for (card, vendor) in [("card0", "0x8086"), ("card1", "0x10de"), ("card0-HDMI-A-1", "0x1002")] {
            std::fs::create_dir_all(drm.join(card).join("device")).unwrap();
            std::fs::write(drm.join(card).join("device/vendor"), format!("{vendor}\n")).unwrap();
        }
        assert_eq!(gpu_vendors(&drm), (true, true));
        std::fs::remove_dir_all(&drm).unwrap();
    }

    /// A fake ffmpeg that writes the output file (the last argument) or fails, and records every call.
    fn fake(calls: Arc<Mutex<Vec<String>>>, fail_on: &'static str) -> Exec {
        Arc::new(move |program, args| {
            let calls = calls.clone();
            Box::pin(async move {
                calls.lock().unwrap().push(format!("{program} {}", args.join(" ")));
                if args.iter().any(|arg| arg == "-encoders" || arg == "-hwaccels") { return Ok(String::new()); }
                if program == "ffprobe" { return Ok(r#"{"streams":[{"codec_name":"h264","pix_fmt":"yuv420p"}]}"#.into()); }
                let output = args.last().cloned().unwrap_or_default();
                if output.contains(fail_on) && !fail_on.is_empty() { std::fs::write(&output, b"").unwrap(); return Err("encoder exploded".into()); }
                std::fs::write(&output, b"data").unwrap();
                Ok(String::new())
            })
        })
    }

    #[tokio::test]
    async fn the_library_is_compressed_once_and_forced_on_request() {
        let root = std::env::temp_dir().join(format!("streambot-tune-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("assets/sub")).unwrap();
        for file in ["a.mp4", "sub/b.png", "c.mp3", "notes.txt", "bad.mp4"] { std::fs::write(root.join("assets").join(file), b"x").unwrap(); }
        let tune = json!({"ffmpeg_bin": "ffmpeg", "ffprobe_bin": "ffprobe", "codec": "vp9", "image_compress_percent": 80, "image_compress_level": 6, "audio_bitrate": "96k"});
        let calls = Arc::new(Mutex::new(Vec::new()));
        let exec = fake(calls.clone(), "bad.webm");

        assert!(compress_with(&exec, &root, &tune, false, None).await);
        let compressed = root.join("compressed_assets");
        assert!(compressed.join("a.webm").exists() && compressed.join("sub/b.webp").exists() && compressed.join("c.opus").exists());
        assert!(!compressed.join("bad.webm").exists(), "an empty result of a failed run is removed");
        assert!(!compressed.join("notes.txt").exists());
        let log = calls.lock().unwrap().clone();
        assert!(log.iter().any(|call| call == &format!("ffmpeg -i {0}/assets/sub/b.png -c:v libwebp -q:v 80 -compression_level 6 {0}/compressed_assets/sub/b.webp", root.display())));
        assert!(log.iter().any(|call| call.contains("-b:a 96k") && call.ends_with("c.opus")));
        assert!(log.iter().any(|call| call.contains("-i") && call.contains("a.mp4 -c:v libvpx-vp9 -crf 30")));

        // Existing results are skipped unless forced; a single file is always forced.
        calls.lock().unwrap().clear();
        compress_with(&exec, &root, &tune, false, None).await;
        assert!(!calls.lock().unwrap().iter().any(|call| call.contains("a.webm")), "already compressed");
        calls.lock().unwrap().clear();
        assert!(compress_with(&exec, &root, &tune, false, Some(&root.join("assets/c.mp3"))).await);
        assert!(calls.lock().unwrap().iter().any(|call| call.ends_with("c.opus")));
        // Files outside the library or of other types are refused.
        assert!(!compress_with(&exec, &root, &tune, false, Some(&root.join("assets/notes.txt"))).await);
        assert!(!compress_with(&exec, &root, &tune, false, Some(Path::new("/etc/hostname"))).await);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
