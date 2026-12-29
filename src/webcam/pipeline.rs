//! The ffmpeg command lines of a camera stream (TS WebcamPipeline and the capture/encoder choice of
//! WebcamStreamHelper): camera -> encoder -> cloud SRT/RTSP + local RTSP, optionally through the blur worker.
use super::{control::TAKE_COMMANDS_OFTEN, devices::Device, encoders::{build_encoder_args, Codec, Encoder, Settings}};
use regex::Regex;
use std::{path::PathBuf, sync::LazyLock};

#[derive(Debug, Clone)]
pub struct AudioInput {
    /// PulseAudio source.
    pub source: String,
    /// The filters with their values at the start; `Control` changes them later.
    pub chain: String,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub ffmpeg: String,
    /// ffmpeg input arguments for the camera (v4l2).
    pub camera_input: Vec<String>,
    pub width: u64,
    pub height: u64,
    pub fps: u64,
    pub bitrate_kbps: u64,
    /// The microphones, mixed into one track.
    pub microphones: Vec<AudioInput>,
    /// The FIFO of `Control`, when there are microphones.
    pub control: Option<PathBuf>,
    pub encoder: Encoder,
    /// Cloud SRT publish URL (MPEG-TS), used for H.264/H.265; empty = no cloud output.
    pub publish_url: String,
    /// Cloud RTSP publish URL, used for AV1 (MediaMTX cannot take AV1 in MPEG-TS); empty = no cloud output.
    pub publish_rtsp_url: String,
    /// RTSP publish URL of the local MediaMTX; empty = no local output.
    pub local_rtsp_url: String,
}

impl Options {
    fn settings(&self) -> Settings { Settings { width: self.width, height: self.height, fps: self.fps, bitrate_kbps: self.bitrate_kbps } }
}

fn strings(parts: &[&str]) -> Vec<String> { parts.iter().map(|part| (*part).to_owned()).collect() }

/// No `-thread_queue_size`: ffmpeg 9 rejects it on v4l2 and pulse inputs ("cannot be applied to input url").
pub fn build_camera_input(device_path: &str, input_format: &str, size: &str, fps: u64) -> Vec<String> {
    strings(&["-f", "v4l2", "-input_format", input_format, "-video_size", size, "-framerate", &fps.to_string(), "-i", device_path])
}

struct Audio { input: Vec<String>, output: Vec<String> }

/// Input 0 is the video.
fn audio_args(microphones: &[AudioInput]) -> Audio {
    if microphones.is_empty() { return Audio { input: Vec::new(), output: Vec::new() }; }
    let input = microphones.iter().flat_map(|microphone| strings(&["-f", "pulse", "-i", &microphone.source])).collect();
    let mut filter: String = microphones.iter().enumerate().map(|(index, microphone)| format!("[{}:a:0]aresample=async=1,{}[mic{index}];", index + 1, microphone.chain)).collect();
    for index in 0..microphones.len() { filter.push_str(&format!("[mic{index}]")); }
    // Without `normalize` a second microphone does not make the first one quieter; the limiter keeps the sum from clipping.
    filter.push_str(&format!("amix=inputs={}:duration=longest:normalize=0,alimiter=limit=0.95:level=disabled[audio]", microphones.len()));
    Audio { input, output: strings(&["-filter_complex", &filter, "-map", "[audio]", "-c:a", "libopus", "-b:a", "96k", "-ac", "2", "-ar", "48000"]) }
}

/// ffmpeg with the FIFO as its stdin. `exec` keeps it the same process, so signals reach it.
fn controlled(command: Vec<String>, control: Option<&PathBuf>, script: &str) -> Vec<String> {
    let Some(control) = control else { return command };
    let mut wrapped = strings(&["sh", "-c", script, &control.to_string_lossy()]);
    wrapped.extend(command);
    wrapped
}

/// Escapes a URL for the tee muxer's slave list (split on `|`, backslash escapes).
pub fn tee_escape(url: &str) -> String {
    url.chars().fold(String::new(), |mut out, c| { if matches!(c, '\\' | '\'' | '|') { out.push('\\'); } out.push(c); out })
}

/// Microseconds. Without a limit ffmpeg waits minutes for a server that does not answer, and nothing is streamed until
/// then, not even locally.
const RTSP_TIMEOUT: u32 = 10_000_000;

/// The outputs of one pipeline: the cloud relay and/or the local MediaMTX.
pub fn build_outputs(encoder: &Encoder, publish_url: &str, publish_rtsp_url: &str, local_rtsp_url: &str) -> Vec<String> {
    let av1 = encoder.codec == Codec::Av1;
    // ffmpeg's AV1 RTP packetizer is still flagged experimental.
    let rtsp = format!("f=rtsp:rtsp_transport=tcp{}", if av1 { ":strict=experimental" } else { "" });
    let mut slaves = Vec::new();
    let cloud = if av1 { publish_rtsp_url } else { publish_url };
    if !cloud.is_empty() {
        // MPEG-TS over SRT; headers are repeated so late readers can start. A failing cloud output ends the
        // process (restart = reconnect).
        slaves.push(format!("[{}]{}", if av1 { format!("{rtsp}:timeout={RTSP_TIMEOUT}") } else { "f=mpegts:mpegts_flags=+resend_headers".to_owned() }, tee_escape(cloud)));
    }
    // A local MediaMTX that is not running must not take the cloud stream down.
    if !local_rtsp_url.is_empty() { slaves.push(format!("[{rtsp}:onfail=ignore]{}", tee_escape(local_rtsp_url))); }
    slaves
}

fn output_args(options: &Options) -> Result<Vec<String>, String> {
    let slaves = build_outputs(&options.encoder, &options.publish_url, &options.publish_rtsp_url, &options.local_rtsp_url);
    if slaves.is_empty() { return Err("webcam pipeline has no output".into()); }
    // One encode, fanned out by the tee muxer.
    // Every camera frame once: the default repeats frames up to the nominal rate, which doubles the work of the encoder
    // in low light and makes it encode a burst of copies after a pause.
    let mut args = strings(&["-fps_mode", "vfr"]);
    if options.encoder.codec == Codec::Av1 { args.extend(strings(&["-strict", "experimental"])); }
    args.extend(strings(&["-f", "tee", &slaves.join("|")]));
    Ok(args)
}

/// One ffmpeg process: camera -> encoder -> outputs.
pub fn build_direct_command(options: &Options) -> Result<Vec<String>, String> {
    let encoder = build_encoder_args(&options.encoder, &options.settings())?;
    let audio = audio_args(&options.microphones);
    let mut command = vec![options.ffmpeg.clone()];
    command.extend(strings(&["-hide_banner", "-loglevel", "warning"]));
    if options.control.is_some() { command.extend(strings(&TAKE_COMMANDS_OFTEN)); }
    command.extend(encoder.global);
    command.extend(options.camera_input.clone());
    command.extend(audio.input);
    command.extend(strings(&["-map", "0:v:0", "-vf", &format!("scale={}:{},{}", options.width, options.height, encoder.filter)]));
    command.extend(encoder.codec);
    command.extend(audio.output);
    command.extend(output_args(options)?);
    Ok(controlled(command, options.control.as_ref(), r#"exec 0<>"$0"; exec "$@""#))
}

/// The frames when stdin is taken by the FIFO. Not `pipe:3`: ffmpeg reads no commands once an input is a `pipe:`.
const FRAMES_BESIDE_CONTROL: &str = "/dev/fd/3";

pub struct BlurCommands { pub capture: Vec<String>, pub encode: Vec<String> }

/// Two ffmpeg processes for the blur worker: camera -> raw BGR frames, and raw BGR frames (stdin) -> encoder -> outputs.
pub fn build_blur_commands(options: &Options) -> Result<BlurCommands, String> {
    let encoder = build_encoder_args(&options.encoder, &options.settings())?;
    let audio = audio_args(&options.microphones);
    let mut capture = vec![options.ffmpeg.clone()];
    capture.extend(strings(&["-hide_banner", "-loglevel", "warning"]));
    capture.extend(options.camera_input.clone());
    // Hand frames on as the camera delivers them. Cameras drop below their nominal rate in low light; constant-rate
    // output would duplicate frames that the detector and encoder then process. Microseconds, because frames that come
    // less than 1/fps apart would otherwise get the same timestamp, and ffmpeg warns about each of them.
    capture.extend(strings(&["-vf", &format!("scale={}:{}", options.width, options.height), "-fps_mode", "passthrough", "-enc_time_base", "1:1000000", "-f", "rawvideo", "-pix_fmt", "bgr24", "-"]));
    let mut encode = vec![options.ffmpeg.clone()];
    encode.extend(strings(&["-hide_banner", "-loglevel", "warning"]));
    if options.control.is_some() { encode.extend(strings(&TAKE_COMMANDS_OFTEN)); }
    encode.extend(encoder.global);
    encode.extend(strings(&["-use_wallclock_as_timestamps", "1", "-f", "rawvideo", "-pix_fmt", "bgr24", "-video_size", &format!("{}x{}", options.width, options.height), "-framerate", &options.fps.to_string(), "-i", if options.control.is_some() { FRAMES_BESIDE_CONTROL } else { "pipe:0" }]));
    encode.extend(audio.input);
    encode.extend(strings(&["-map", "0:v:0", "-vf", &encoder.filter]));
    encode.extend(encoder.codec);
    encode.extend(audio.output);
    encode.extend(output_args(options)?);
    let encode = controlled(encode, options.control.as_ref(), r#"exec 3<&0 0<>"$0"; exec "$@""#);
    Ok(BlurCommands { capture, encode })
}

#[derive(Debug, PartialEq)]
pub struct Capture { pub input_format: &'static str, pub size: String, pub fps: u64 }

/// The camera format closest to the wanted size and rate: the exact size, a rate that is reached, the smallest size
/// that still covers the target, MJPG over raw YUYV.
pub fn choose_capture(device: &Device, width: u64, height: u64, fps: u64) -> Capture {
    let target = format!("{width}x{height}");
    let mut options: Vec<(&str, &str, u64)> = Vec::new();
    for format in &device.formats {
        if format.fourcc != "MJPG" && format.fourcc != "YUYV" { continue; }
        for (size, max_fps) in &format.sizes { options.push((format.fourcc.as_str(), size.as_str(), *max_fps)); }
    }
    // Formats unknown (v4l2-ctl missing): let ffmpeg negotiate.
    if options.is_empty() { return Capture { input_format: "mjpeg", size: target, fps }; }
    let dimensions = |size: &str| -> (u64, u64) { let mut parts = size.split('x').map(|part| part.parse::<u64>().unwrap_or(0)); (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) };
    let score = |option: &(&str, &str, u64)| -> [u64; 4] {
        let (w, h) = dimensions(option.1);
        let pixels = w * h;
        let big = w >= width && h >= height;
        [u64::from(option.1 != target), u64::from(option.2 < fps), if big { pixels } else { u64::MAX / 2 - pixels }, u64::from(option.0 != "MJPG")]
    };
    // A stable sort, like Array.prototype.sort.
    options.sort_by_key(score);
    let best = options[0];
    Capture { input_format: if best.0 == "MJPG" { "mjpeg" } else { "yuyv422" }, size: best.1.to_owned(), fps: if best.2 == 0 { fps } else { fps.min(best.2) } }
}

static URL_QUERY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\?.*$").unwrap());
static URL_USER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"//[^/@]*@").unwrap());
static LOG_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(srt|rtsp)://\S+").unwrap());

/// Strips credentials from publish URLs (SRT query, RTSP `user:password@`).
pub fn redact_url(url: &str) -> String { URL_USER.replace(&URL_QUERY.replace(url, ""), "//").into_owned() }

/// A log line with every publish URL redacted (ffmpeg repeats the URL in its errors).
pub fn redact_line(line: &str) -> String { LOG_URL.replace_all(line, |found: &regex::Captures| redact_url(&found[0])).into_owned() }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webcam::devices::Format;
    use crate::webcam::encoders::Kind;
    use std::collections::BTreeMap;

    fn encoder(kind: Kind, codec: Codec) -> Encoder { Encoder { kind, codec, device: None, env: BTreeMap::new(), label: String::new() } }
    fn options(codec: Codec) -> Options {
        Options { ffmpeg: "ffmpeg".into(), camera_input: build_camera_input("/dev/v4l/by-id/cam", "mjpeg", "1280x720", 30), width: 1280, height: 720, fps: 30, bitrate_kbps: 2500, microphones: Vec::new(), control: None,
            encoder: encoder(Kind::Software, codec), publish_url: "srt://cloud:8890?streamid=publish:k:secret&pkt_size=1316".into(), publish_rtsp_url: "rtsp://u:p@cloud:8554/x".into(), local_rtsp_url: "rtsp://127.0.0.1:8554/streambot/webcam-a".into() }
    }
    fn device(formats: &[(&str, &[(&str, u64)])]) -> Device {
        Device { path: "/dev/video0".into(), node: "/dev/video0".into(), stable: "node", name: "Cam".into(), formats: formats.iter().map(|(fourcc, sizes)| Format { fourcc: (*fourcc).into(), sizes: sizes.iter().map(|(size, fps)| ((*size).to_owned(), *fps)).collect() }).collect() }
    }

    #[test]
    fn the_direct_command_encodes_once_and_fans_out_with_tee() {
        let mut with_audio = options(Codec::H264);
        with_audio.microphones = vec![AudioInput { source: "alsa_input.mic".into(), chain: "volume@mic0=volume=1".into() }];
        with_audio.control = Some("/run/a.ctl".into());
        let command = build_direct_command(&with_audio).unwrap().join(" ");
        assert_eq!(command, "sh -c exec 0<>\"$0\"; exec \"$@\" /run/a.ctl ffmpeg -hide_banner -loglevel warning -stats_period 0.05 -f v4l2 -input_format mjpeg -video_size 1280x720 -framerate 30 -i /dev/v4l/by-id/cam \
            -f pulse -i alsa_input.mic -map 0:v:0 -vf scale=1280:720,format=yuv420p \
            -c:v libx264 -preset veryfast -tune zerolatency -profile:v baseline -b:v 2500k -maxrate 2500k -bufsize 5000k -g 60 \
            -filter_complex [1:a:0]aresample=async=1,volume@mic0=volume=1[mic0];[mic0]amix=inputs=1:duration=longest:normalize=0,alimiter=limit=0.95:level=disabled[audio] \
            -map [audio] -c:a libopus -b:a 96k -ac 2 -ar 48000 \
            -fps_mode vfr -f tee [f=mpegts:mpegts_flags=+resend_headers]srt://cloud:8890?streamid=publish:k:secret&pkt_size=1316|[f=rtsp:rtsp_transport=tcp:onfail=ignore]rtsp://127.0.0.1:8554/streambot/webcam-a");
        let mut local_only = options(Codec::H264);
        local_only.publish_url.clear();
        assert!(build_direct_command(&local_only).unwrap().last().unwrap().starts_with("[f=rtsp:rtsp_transport=tcp:onfail=ignore]"));
        local_only.local_rtsp_url.clear();
        assert_eq!(build_direct_command(&local_only).unwrap_err(), "webcam pipeline has no output");
    }

    #[test]
    fn av1_goes_to_the_cloud_over_rtsp_with_the_experimental_flag() {
        let mut av1 = options(Codec::Av1);
        av1.encoder = encoder(Kind::Nvenc, Codec::Av1);
        let tail = build_direct_command(&av1).unwrap();
        let tee = tail.iter().position(|arg| arg == "tee").unwrap();
        assert_eq!(&tail[tee - 3..tee], ["-strict", "experimental", "-f"]);
        assert_eq!(tail[tee + 1], "[f=rtsp:rtsp_transport=tcp:strict=experimental:timeout=10000000]rtsp://u:p@cloud:8554/x|[f=rtsp:rtsp_transport=tcp:strict=experimental:onfail=ignore]rtsp://127.0.0.1:8554/streambot/webcam-a");
    }

    #[test]
    fn urls_are_escaped_for_tee_and_redacted_for_the_log() {
        assert_eq!(tee_escape(r"srt://h?a=b|c'd\e"), r"srt://h?a=b\|c\'d\\e");
        assert_eq!(redact_url("srt://cloud:8890?streamid=publish:k:secret"), "srt://cloud:8890");
        assert_eq!(redact_url("rtsp://user:pw@cloud:8554/path"), "rtsp://cloud:8554/path");
        assert_eq!(redact_line("Error opening output srt://cloud:8890?passphrase=abc: Connection refused"), "Error opening output srt://cloud:8890 Connection refused", "like the TS redaction, the ':' stuck to the URL goes with its query");
        assert_eq!(redact_line("rtsp://u:p@h/x failed and rtsp://h2/y?k=1"), "rtsp://h/x failed and rtsp://h2/y");
    }

    #[test]
    fn the_blur_worker_gets_a_raw_capture_and_an_encoder_process() {
        let commands = build_blur_commands(&options(Codec::H264)).unwrap();
        assert_eq!(commands.capture.join(" "), "ffmpeg -hide_banner -loglevel warning -f v4l2 -input_format mjpeg -video_size 1280x720 -framerate 30 -i /dev/v4l/by-id/cam -vf scale=1280:720 -fps_mode passthrough -enc_time_base 1:1000000 -f rawvideo -pix_fmt bgr24 -");
        let encode = commands.encode.join(" ");
        assert!(encode.starts_with("ffmpeg -hide_banner -loglevel warning -use_wallclock_as_timestamps 1 -f rawvideo -pix_fmt bgr24 -video_size 1280x720 -framerate 30 -i pipe:0 -map 0:v:0 -vf format=yuv420p -c:v libx264"), "{encode}");
        assert!(encode.contains(" -fps_mode vfr -f tee [f=mpegts"));
    }

    #[test]
    fn microphones_are_mixed_after_their_own_filters() {
        let mut two = options(Codec::H264);
        two.microphones = vec![AudioInput { source: "a".into(), chain: "volume@mic0=volume=0".into() }, AudioInput { source: "b".into(), chain: "volume@mic1=volume=1.5".into() }];
        two.control = Some("/run/a.ctl".into());
        let commands = build_blur_commands(&two).unwrap();
        assert_eq!(commands.capture[0], "ffmpeg", "only the encoder has microphones");
        let encode = commands.encode.join(" ");
        assert!(encode.starts_with("sh -c exec 3<&0 0<>\"$0\"; exec \"$@\" /run/a.ctl ffmpeg ") && encode.contains(" -i /dev/fd/3 -f pulse -i a -f pulse -i b -map 0:v:0 "), "{encode}");
        assert!(encode.contains("[1:a:0]aresample=async=1,volume@mic0=volume=0[mic0];[2:a:0]aresample=async=1,volume@mic1=volume=1.5[mic1];[mic0][mic1]amix=inputs=2:"), "{encode}");
    }

    #[test]
    fn the_capture_format_prefers_the_exact_size_then_the_rate_then_the_smallest_cover() {
        let cam = device(&[("YUYV", &[("1280x720", 10), ("640x480", 30)]), ("MJPG", &[("1920x1080", 30), ("1280x720", 30), ("640x480", 30)])]);
        assert_eq!(choose_capture(&cam, 1280, 720, 30), Capture { input_format: "mjpeg", size: "1280x720".into(), fps: 30 });
        // No exact size: the smallest one that covers 800x600 is 1280x720.
        assert_eq!(choose_capture(&cam, 800, 600, 30), Capture { input_format: "mjpeg", size: "1280x720".into(), fps: 30 });
        // The rate cannot be reached at the exact size on MJPG: the other format of that size would, but only below.
        let slow = device(&[("MJPG", &[("1280x720", 15)]), ("YUYV", &[("1280x720", 5)])]);
        assert_eq!(choose_capture(&slow, 1280, 720, 30), Capture { input_format: "mjpeg", size: "1280x720".into(), fps: 15 });
        // Nothing covers the target: the largest wins.
        let small = device(&[("MJPG", &[("320x240", 30), ("640x480", 30)])]);
        assert_eq!(choose_capture(&small, 1920, 1080, 30).size, "640x480");
        // Unknown formats: ffmpeg negotiates.
        assert_eq!(choose_capture(&device(&[]), 1280, 720, 25), Capture { input_format: "mjpeg", size: "1280x720".into(), fps: 25 });
        assert_eq!(choose_capture(&device(&[("YUYV", &[("640x480", 0)])]), 640, 480, 30), Capture { input_format: "yuyv422", size: "640x480".into(), fps: 30 }, "an unknown rate keeps the wanted one");
    }
}
