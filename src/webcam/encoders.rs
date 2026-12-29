//! Video encoders (TS WebcamEncoders): which ones really work on this machine, and the ffmpeg
//! arguments for each. The same builder serves the probe and the real stream, so a failing
//! probe also catches options this ffmpeg build does not know.
use super::tools;
use crate::internal::log;
use serde::Serialize;
use std::{collections::BTreeMap, fs, path::Path, time::Duration};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec { H264, H265, Av1 }

impl Codec {
    pub const ALL: [Codec; 3] = [Codec::H264, Codec::H265, Codec::Av1];
    pub fn parse(value: &str) -> Option<Self> { match value { "h264" => Some(Self::H264), "h265" => Some(Self::H265), "av1" => Some(Self::Av1), _ => None } }
    pub fn name(self) -> &'static str { match self { Self::H264 => "h264", Self::H265 => "h265", Self::Av1 => "av1" } }
    pub fn label(self) -> &'static str { match self { Self::H264 => "H.264", Self::H265 => "H.265", Self::Av1 => "AV1" } }
}

/// The encoder family; together with the codec it selects the ffmpeg encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind { Nvenc, Vaapi, Rkmpp, V4l2m2m, Software }

impl Kind {
    pub fn parse(value: &str) -> Option<Self> {
        match value { "nvenc" => Some(Self::Nvenc), "vaapi" => Some(Self::Vaapi), "rkmpp" => Some(Self::Rkmpp), "v4l2m2m" => Some(Self::V4l2m2m), "software" => Some(Self::Software), _ => None }
    }
    pub fn name(self) -> &'static str { match self { Self::Nvenc => "nvenc", Self::Vaapi => "vaapi", Self::Rkmpp => "rkmpp", Self::V4l2m2m => "v4l2m2m", Self::Software => "software" } }

    fn ffmpeg_encoder(self, codec: Codec) -> Option<&'static str> {
        Some(match (self, codec) {
            (Self::Nvenc, Codec::H264) => "h264_nvenc", (Self::Nvenc, Codec::H265) => "hevc_nvenc", (Self::Nvenc, Codec::Av1) => "av1_nvenc",
            (Self::Vaapi, Codec::H264) => "h264_vaapi", (Self::Vaapi, Codec::H265) => "hevc_vaapi", (Self::Vaapi, Codec::Av1) => "av1_vaapi",
            (Self::Rkmpp, Codec::H264) => "h264_rkmpp", (Self::Rkmpp, Codec::H265) => "hevc_rkmpp",
            (Self::V4l2m2m, Codec::H264) => "h264_v4l2m2m", (Self::V4l2m2m, Codec::H265) => "hevc_v4l2m2m",
            // No software AV1: far too slow for live encoding on the target devices.
            (Self::Software, Codec::H264) => "libx264", (Self::Software, Codec::H265) => "libx265",
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Encoder {
    pub kind: Kind,
    pub codec: Codec,
    /// e.g. `/dev/dri/renderD128` for vaapi.
    pub device: Option<String>,
    /// Extra environment for ffmpeg (`LIBVA_DRIVER_NAME` for vaapi).
    pub env: BTreeMap<String, String>,
    pub label: String,
}

#[derive(Debug, Clone, Copy)]
pub struct Settings { pub width: u64, pub height: u64, pub fps: u64, pub bitrate_kbps: u64 }

/// `global` goes before the inputs, `filter` is the video filter chain (pixel format / hw upload),
/// `codec` the output options.
#[derive(Debug, PartialEq)]
pub struct Args { pub global: Vec<String>, pub filter: String, pub codec: Vec<String> }

fn strings(parts: &[&str]) -> Vec<String> { parts.iter().map(|part| (*part).to_owned()).collect() }

/// No encoder produces B-frames (WebRTC playback does not support them); H.264 uses constrained
/// baseline where the encoder has profiles, which every WebRTC browser can decode.
pub fn build_encoder_args(encoder: &Encoder, settings: &Settings) -> Result<Args, String> {
    let bitrate = format!("{}k", settings.bitrate_kbps);
    let gop = settings.fps.saturating_mul(2).max(1).to_string();
    let Some(codec) = encoder.kind.ffmpeg_encoder(encoder.codec) else { return Err(format!("{} cannot encode {}", encoder.kind.name(), encoder.codec.name())) };
    let (h264, h265) = (encoder.codec == Codec::H264, encoder.codec == Codec::H265);
    let mut out: Vec<String> = Vec::new();
    let mut push = |parts: &[&str]| out.extend(strings(parts));
    let (global, filter) = match encoder.kind {
        Kind::Nvenc => {
            push(&["-c:v", codec, "-preset", "p4", "-tune", "ll"]);
            if h264 { push(&["-profile:v", "baseline"]); }
            if h265 { push(&["-profile:v", "main"]); }
            push(&["-rc", "cbr", "-b:v", &bitrate, "-maxrate", &bitrate, "-bufsize", &bitrate, "-g", &gop, "-bf", "0"]);
            (Vec::new(), "format=yuv420p")
        }
        Kind::Vaapi => {
            push(&["-c:v", codec]);
            if h264 { push(&["-profile:v", "constrained_baseline"]); }
            if h265 { push(&["-profile:v", "main"]); }
            push(&["-rc_mode", "CBR", "-b:v", &bitrate, "-maxrate", &bitrate, "-g", &gop, "-bf", "0"]);
            (strings(&["-vaapi_device", encoder.device.as_deref().unwrap_or("/dev/dri/renderD128")]), "format=nv12,hwupload")
        }
        Kind::Rkmpp => { push(&["-c:v", codec, "-rc_mode", "CBR", "-b:v", &bitrate, "-g", &gop]); (Vec::new(), "format=nv12") }
        Kind::V4l2m2m => { push(&["-c:v", codec, "-b:v", &bitrate, "-g", &gop]); (Vec::new(), "format=yuv420p") }
        Kind::Software => {
            push(&["-c:v", codec, "-preset", "veryfast", "-tune", "zerolatency"]);
            if h264 { push(&["-profile:v", "baseline"]); } else { push(&["-x265-params", "bframes=0:log-level=error"]); }
            push(&["-b:v", &bitrate, "-maxrate", &bitrate, "-bufsize", &format!("{}k", settings.bitrate_kbps * 2), "-g", &gop]);
            (Vec::new(), "format=yuv420p")
        }
    };
    Ok(Args { global, filter: filter.to_owned(), codec: out })
}

/// Kernel DRM driver -> VA-API driver with encode support.
fn va_driver(kernel_driver: &str) -> Option<&'static str> { match kernel_driver { "i915" | "xe" => Some("iHD"), "amdgpu" => Some("radeonsi"), _ => None } }

fn kernel_driver(drm: &Path, node: &str) -> String {
    fs::canonicalize(drm.join(node).join("device/driver")).ok().and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned())).unwrap_or_default()
}

struct Family { kind: Kind, device: Option<String>, env: BTreeMap<String, String>, label: String }

/// Every VA-API render node is tried (multi-GPU); the VA driver is chosen per node, because a global
/// `LIBVA_DRIVER_NAME` (e.g. `nvidia`) would break encoding on the Intel/AMD node.
fn families(dev: &Path, drm: &Path) -> Vec<Family> {
    let mut list = vec![Family { kind: Kind::Nvenc, device: None, env: BTreeMap::new(), label: "NVIDIA NVENC".into() }];
    if let Ok(entries) = fs::read_dir(dev.join("dri")) {
        let mut nodes: Vec<String> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.starts_with("renderD")).collect();
        nodes.sort();
        for node in nodes {
            let Some(driver) = va_driver(&kernel_driver(drm, &node)) else { continue };
            list.push(Family { kind: Kind::Vaapi, device: Some(format!("/dev/dri/{node}")), env: BTreeMap::from([("LIBVA_DRIVER_NAME".to_owned(), driver.to_owned())]), label: format!("VA-API ({node}, {driver})") });
        }
    }
    list.push(Family { kind: Kind::Rkmpp, device: None, env: BTreeMap::new(), label: "Rockchip MPP".into() });
    // Raspberry Pi 4 (the Pi 5 has no hardware encoder).
    list.push(Family { kind: Kind::V4l2m2m, device: None, env: BTreeMap::new(), label: "V4L2 M2M (Raspberry Pi)".into() });
    list.push(Family { kind: Kind::Software, device: None, env: BTreeMap::new(), label: "Software".into() });
    list
}

fn candidates(dev: &Path, drm: &Path) -> Vec<Encoder> {
    let mut list = Vec::new();
    for codec in Codec::ALL {
        for family in families(dev, drm) {
            if family.kind.ffmpeg_encoder(codec).is_none() { continue; }
            let name = if family.kind == Kind::Software { if codec == Codec::H264 { "x264".to_owned() } else { "x265".to_owned() } } else { family.label.clone() };
            list.push(Encoder { kind: family.kind, codec, device: family.device, env: family.env, label: format!("{} · {name}", codec.label()) });
        }
    }
    list
}

/// Encodes ten test frames; AV1 goes through the RTP packetizer too, because it is published over RTSP
/// and older ffmpeg builds have none.
async fn probe(ffmpeg: &str, encoder: &Encoder) -> bool {
    let settings = Settings { width: 1280, height: 720, fps: 30, bitrate_kbps: 2500 };
    let Ok(args) = build_encoder_args(encoder, &settings) else { return false };
    let mut input: Vec<String> = strings(&["-hide_banner", "-loglevel", "error"]);
    input.extend(args.global.clone());
    input.extend(strings(&["-f", "lavfi", "-i", &format!("testsrc2=size={}x{}:rate={}", settings.width, settings.height, settings.fps), "-frames:v", "10", "-vf", &args.filter]));
    input.extend(args.codec.clone());
    let env: Vec<(&str, &str)> = encoder.env.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect();
    let run = |extra: Vec<String>| {
        let mut all = input.clone();
        all.extend(extra);
        let env = env.clone();
        async move { let borrowed: Vec<&str> = all.iter().map(String::as_str).collect(); tools::run_with(ffmpeg, &borrowed, &env, Some(Duration::from_secs(20))).await }
    };
    if encoder.codec == Codec::Av1 {
        let Ok(sink) = tokio::net::UdpSocket::bind("127.0.0.1:0").await else { return false };
        let Ok(address) = sink.local_addr() else { return false };
        run(strings(&["-strict", "experimental", "-f", "rtp", &format!("rtp://127.0.0.1:{}", address.port())])).await.is_ok()
    } else {
        run(strings(&["-f", "null", "-"])).await.is_ok()
    }
}

/// Encoders that actually work here, per codec, best first (software last).
pub async fn available(ffmpeg: &str) -> Vec<Encoder> {
    let mut working = Vec::new();
    for encoder in candidates(Path::new("/dev"), Path::new("/sys/class/drm")) {
        if probe(ffmpeg, &encoder).await {
            log::regular(&format!("webcam encoder available: {}", encoder.label));
            working.push(encoder);
        }
    }
    if !working.iter().any(|encoder| encoder.codec == Codec::H264) { log::notice("no working H.264 encoder found in ffmpeg"); }
    working
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoder(kind: Kind, codec: Codec) -> Encoder { Encoder { kind, codec, device: Some("/dev/dri/renderD129".into()), env: BTreeMap::new(), label: String::new() } }
    const SETTINGS: Settings = Settings { width: 1280, height: 720, fps: 30, bitrate_kbps: 2500 };

    #[test]
    fn encoder_arguments_follow_the_ts_builder() {
        let software = build_encoder_args(&encoder(Kind::Software, Codec::H264), &SETTINGS).unwrap();
        assert_eq!(software.filter, "format=yuv420p");
        assert_eq!(software.codec.join(" "), "-c:v libx264 -preset veryfast -tune zerolatency -profile:v baseline -b:v 2500k -maxrate 2500k -bufsize 5000k -g 60");
        let x265 = build_encoder_args(&encoder(Kind::Software, Codec::H265), &SETTINGS).unwrap();
        assert!(x265.codec.join(" ").contains("-x265-params bframes=0:log-level=error") && !x265.codec.contains(&"-profile:v".to_owned()));
        let vaapi = build_encoder_args(&encoder(Kind::Vaapi, Codec::H264), &SETTINGS).unwrap();
        assert_eq!((vaapi.global.join(" "), vaapi.filter.as_str()), ("-vaapi_device /dev/dri/renderD129".to_owned(), "format=nv12,hwupload"));
        assert_eq!(vaapi.codec.join(" "), "-c:v h264_vaapi -profile:v constrained_baseline -rc_mode CBR -b:v 2500k -maxrate 2500k -g 60 -bf 0");
        let nvenc = build_encoder_args(&encoder(Kind::Nvenc, Codec::Av1), &SETTINGS).unwrap();
        assert_eq!(nvenc.codec.join(" "), "-c:v av1_nvenc -preset p4 -tune ll -rc cbr -b:v 2500k -maxrate 2500k -bufsize 2500k -g 60 -bf 0");
        assert_eq!(build_encoder_args(&encoder(Kind::Rkmpp, Codec::H265), &SETTINGS).unwrap().codec.join(" "), "-c:v hevc_rkmpp -rc_mode CBR -b:v 2500k -g 60");
        assert_eq!(build_encoder_args(&encoder(Kind::V4l2m2m, Codec::H264), &SETTINGS).unwrap().codec.join(" "), "-c:v h264_v4l2m2m -b:v 2500k -g 60");
        assert_eq!(build_encoder_args(&encoder(Kind::Software, Codec::Av1), &SETTINGS).unwrap_err(), "software cannot encode av1");
    }

    #[test]
    fn candidates_cover_every_codec_and_family_in_order() {
        let root = std::env::temp_dir().join(format!("streambot-enc-{}", uuid::Uuid::new_v4()));
        let (dev, drm) = (root.join("dev"), root.join("drm"));
        fs::create_dir_all(dev.join("dri")).unwrap();
        for node in ["renderD128", "renderD129", "card0"] { fs::write(dev.join("dri").join(node), "").unwrap(); }
        for (node, driver) in [("renderD128", "nouveau"), ("renderD129", "i915")] {
            let target = root.join("drivers").join(driver);
            fs::create_dir_all(&target).unwrap();
            fs::create_dir_all(drm.join(node).join("device")).unwrap();
            std::os::unix::fs::symlink(&target, drm.join(node).join("device/driver")).unwrap();
        }
        let labels: Vec<String> = candidates(&dev, &drm).iter().map(|encoder| format!("{}/{}:{}", encoder.codec.name(), encoder.kind.name(), encoder.label)).collect();
        assert_eq!(labels[..5], ["h264/nvenc:H.264 · NVIDIA NVENC", "h264/vaapi:H.264 · VA-API (renderD129, iHD)", "h264/rkmpp:H.264 · Rockchip MPP", "h264/v4l2m2m:H.264 · V4L2 M2M (Raspberry Pi)", "h264/software:H.264 · x264"]);
        assert_eq!(labels.len(), 5 + 5 + 2, "AV1 has only nvenc and vaapi");
        assert!(labels.contains(&"h265/software:H.265 · x265".to_owned()) && labels.last().unwrap().starts_with("av1/vaapi"));
        let vaapi = candidates(&dev, &drm).into_iter().find(|encoder| encoder.kind == Kind::Vaapi).unwrap();
        assert_eq!((vaapi.device.as_deref(), vaapi.env.get("LIBVA_DRIVER_NAME").map(String::as_str)), (Some("/dev/dri/renderD129"), Some("iHD")));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn the_probe_keeps_only_encoders_whose_ffmpeg_run_succeeds() {
        let _serial = tools::SERIAL.lock().await;
        use std::sync::{Arc, Mutex};
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tools::set_runner(Some(Arc::new(move |_, args, env| {
            let log = log.clone();
            Box::pin(async move {
                // The runner is global, so other tests' tool calls can land here: only the probes count.
                if args.iter().any(|arg| arg.starts_with("testsrc2")) { log.lock().unwrap().push((args.join(" "), env)); }
                if args.iter().any(|arg| arg == "libx264") { Ok(String::new()) } else { Err("unsupported".into()) }
            })
        })));
        assert!(probe("ffmpeg", &encoder(Kind::Software, Codec::H264)).await);
        assert!(!probe("ffmpeg", &encoder(Kind::Software, Codec::H265)).await);
        assert!(!probe("ffmpeg", &encoder(Kind::Nvenc, Codec::Av1)).await);
        let calls = seen.lock().unwrap().clone();
        assert!(calls[0].0.starts_with("-hide_banner -loglevel error -f lavfi -i testsrc2=size=1280x720:rate=30 -frames:v 10 -vf format=yuv420p -c:v libx264") && calls[0].0.ends_with("-f null -"));
        assert!(calls[2].0.contains("-strict experimental -f rtp rtp://127.0.0.1:"), "AV1 also probes the RTP packetizer");
        tools::set_runner(None);
    }
}
