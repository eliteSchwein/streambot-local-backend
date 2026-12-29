//! What the webcam integration can see (TS WebcamDevices): USB cameras, microphones and the
//! hardware that can run the privacy blur.
use super::tools;
use regex::Regex;
use serde::Serialize;
#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use std::{collections::{BTreeMap, HashMap}, fs, path::{Path, PathBuf}, sync::LazyLock};

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Format {
    /// V4L2 fourcc, e.g. MJPG or YUYV.
    pub fourcc: String,
    /// `"1280x720"` -> the highest fps at that size.
    pub sizes: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Device {
    /// The stable path the settings use: by-id, else by-path, else the node.
    pub path: String,
    /// The current kernel node (changes between reconnects).
    pub node: String,
    pub stable: &'static str,
    pub name: String,
    pub formats: Vec<Format>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AudioSource { pub name: String, pub description: String }

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Coral {
    /// libedgetpu device id: `usb:0`, `pci:0`, ...
    pub id: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub node: String,
    /// The bot user can open it (udev rule / apex group in place).
    pub accessible: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Gpu { pub vendor: Option<&'static str>, pub runtime: Option<String> }

/// An AMD NPU with the `amdxdna` driver.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Xdna {
    /// 1 = Phoenix/Hawk Point (experimental on Linux), 2 = Strix, Strix Halo, Krackan and newer.
    pub generation: u8,
    pub node: String,
    /// The bot user can open it (render group).
    pub accessible: bool,
    /// Version of the installed Ryzen AI runtime.
    pub runtime: Option<String>,
    /// Why its last installation failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Accelerators { pub corals: Vec<Coral>, pub gpu: Gpu, pub rockchip_npu: Option<String>, pub xdna: Option<Xdna> }

impl Default for Accelerators {
    fn default() -> Self { Self { corals: Vec::new(), gpu: Gpu { vendor: None, runtime: None }, rockchip_npu: None, xdna: None } }
}

/// The folders the detection reads; the tests use a fake tree.
#[derive(Clone)]
pub struct Roots { pub sys: PathBuf, pub dev: PathBuf, pub proc: PathBuf }

impl Roots { pub fn real() -> Self { Self { sys: "/sys".into(), dev: "/dev".into(), proc: "/proc".into() } } }

fn read(file: impl AsRef<Path>) -> String { fs::read_to_string(file).map(|text| text.trim().to_owned()).unwrap_or_default() }

static FORMAT_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\d+\]:\s*'([^']+)'").unwrap());
static DISCRETE_SIZE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Size:\s*Discrete\s+(\d+x\d+)").unwrap());
static INTERVAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Interval:.*\(([\d.]+)\s*fps\)").unwrap());

/// TS `parseV4l2Formats`: `v4l2-ctl --list-formats-ext` into formats with the best frame rate per size.
pub fn parse_v4l2_formats(output: &str) -> Vec<Format> {
    let mut formats: Vec<Format> = Vec::new();
    let mut size = String::new();
    for line in output.split('\n') {
        if let Some(found) = FORMAT_LINE.captures(line) {
            formats.push(Format { fourcc: found[1].trim().to_owned(), sizes: BTreeMap::new() });
            size.clear();
            continue;
        }
        if let (Some(found), Some(current)) = (DISCRETE_SIZE.captures(line), formats.last_mut()) {
            size = found[1].to_owned();
            current.sizes.entry(size.clone()).or_insert(0);
            continue;
        }
        if let (Some(found), Some(current)) = (INTERVAL.captures(line), formats.last_mut()) {
            if size.is_empty() { continue; }
            let fps = found[1].parse::<f64>().map_or(0, |fps| (fps + 0.5).floor() as u64);
            let best = current.sizes.entry(size.clone()).or_insert(0);
            *best = (*best).max(fps);
        }
    }
    formats.retain(|format| !format.sizes.is_empty());
    formats
}

/// Maps `/dev/videoN` to its udev links in `/dev/v4l/<kind>` (capture interface only).
fn stable_links(dev: &Path, kind: &str) -> HashMap<PathBuf, Vec<PathBuf>> {
    let mut links: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    let directory = dev.join("v4l").join(kind);
    let Ok(entries) = fs::read_dir(&directory) else { return links };
    let mut names: Vec<String> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    for name in names {
        if !name.ends_with("-video-index0") { continue; }
        // by-path has a legacy `usb-` and a newer `usbv2-` alias per port.
        if kind == "by-path" && name.contains("-usbv2-") { continue; }
        let link = directory.join(&name);
        if let Ok(node) = fs::canonicalize(&link) { links.entry(node).or_default().push(link); }
    }
    links
}

/// UVC names are often `Model: Model`; keep one copy.
fn clean_name(name: &str) -> String {
    let parts: Vec<&str> = name.split(':').map(str::trim).collect();
    if parts.len() == 2 && parts[1] == parts[0] { parts[0].to_owned() } else { name.trim().to_owned() }
}

/// `vendor:product:serial` of the USB device behind a video node; empty without a serial.
fn usb_identity(video_base: &Path) -> String {
    let Ok(interface) = fs::canonicalize(video_base.join("device")) else { return String::new() };
    let Some(usb) = interface.parent() else { return String::new() };
    let serial = read(usb.join("serial"));
    if serial.is_empty() { return String::new(); }
    format!("{}:{}:{serial}", read(usb.join("idVendor")), read(usb.join("idProduct")))
}

/// USB (UVC) webcams. Other V4L2 nodes (codec/ISP nodes, decoders, raw CSI sensors) are skipped.
pub async fn list_webcams(roots: &Roots) -> Vec<Device> {
    let class = roots.sys.join("class/video4linux");
    let Ok(entries) = fs::read_dir(&class) else { return Vec::new() };
    let mut names: Vec<String> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.starts_with("video")).collect();
    names.sort_by_key(|name| name[5..].parse::<u64>().unwrap_or(0));

    let (by_id, by_path) = (stable_links(&roots.dev, "by-id"), stable_links(&roots.dev, "by-path"));
    let mut found: Vec<(Device, String)> = Vec::new();
    for entry in names {
        let base = class.join(&entry);
        let driver = fs::canonicalize(base.join("device/driver")).ok().and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned())).unwrap_or_default();
        // UVC exposes a capture node (index 0) and a metadata node per camera.
        if driver != "uvcvideo" || read(base.join("index")) != "0" { continue; }
        let node = roots.dev.join(&entry).to_string_lossy().into_owned();
        // v4l2-ctl missing: the device is still usable with the default format.
        let formats = tools::run("v4l2-ctl", &["-d", &node, "--list-formats-ext"]).await.map(|output| parse_v4l2_formats(&output)).unwrap_or_default();
        let name = Some(clean_name(&read(base.join("name")))).filter(|name| !name.is_empty()).unwrap_or(entry);
        found.push((Device { path: node.clone(), node, stable: "node", name, formats }, usb_identity(&base)));
    }

    // by-id names are vendor, model and serial. Cheap cameras ship without a serial (or "SN0001"), so two of them
    // share a by-id name and udev links only one: those are identified by their USB port instead.
    let mut count: HashMap<String, usize> = HashMap::new();
    for (_, identity) in &found { *count.entry(identity.clone()).or_default() += 1; }
    found.into_iter().map(|(device, identity)| {
        let node = PathBuf::from(&device.node);
        // The links resolve to the real node below `dev`.
        let real = fs::canonicalize(&node).unwrap_or(node);
        let id_link = by_id.get(&real).and_then(|links| links.first());
        let path_link = by_path.get(&real).and_then(|links| links.first());
        let unique = !identity.is_empty() && count.get(&identity) == Some(&1);
        match (id_link, path_link) {
            (Some(link), _) if unique => Device { path: link.to_string_lossy().into_owned(), stable: "by-id", ..device },
            (_, Some(link)) => Device { path: link.to_string_lossy().into_owned(), stable: "by-path", ..device },
            _ => device,
        }
    }).collect()
}

/// PulseAudio/PipeWire input sources (microphones), without monitor sources.
pub async fn list_audio_sources() -> Vec<AudioSource> {
    if let Ok(output) = tools::run("pactl", &["--format=json", "list", "sources"]).await
        && let Ok(Value::Array(sources)) = serde_json::from_str::<Value>(&output) {
            return sources.iter().filter(|source| !source["name"].as_str().unwrap_or_default().ends_with(".monitor")).map(|source| {
                let name = crate::macros::js::to_string(&source["name"]);
                let description = source["description"].as_str().filter(|text| !text.is_empty()).map_or_else(|| name.clone(), str::to_owned);
                AudioSource { name, description }
            }).collect();
        }
    // pactl without JSON support.
    match tools::run("pactl", &["list", "short", "sources"]).await {
        Ok(output) => output.split('\n').filter_map(|line| line.split('\t').nth(1)).filter(|name| !name.is_empty() && !name.ends_with(".monitor")).map(|name| AudioSource { name: name.to_owned(), description: name.to_owned() }).collect(),
        Err(_) => Vec::new(),
    }
}

fn can_open(node: &Path) -> bool {
    // `access(R_OK | W_OK)` without a libc dependency: open for reading and writing.
    fs::OpenOptions::new().read(true).write(true).open(node).is_ok()
}

/// All Coral Edge TPUs; USB ids follow libedgetpu's numbering (`usb:N` in bus/device order).
fn detect_corals(roots: &Roots) -> Vec<Coral> {
    let mut corals = Vec::new();
    let mut usb: Vec<(u64, u64)> = Vec::new();
    if let Ok(devices) = fs::read_dir(roots.sys.join("bus/usb/devices")) {
        for device in devices.flatten() {
            let base = device.path();
            let id = format!("{}:{}", read(base.join("idVendor")), read(base.join("idProduct")));
            // Coral USB before (Global Unichip) and after firmware load (Google).
            if id == "1a6e:089a" || id == "18d1:9302" {
                usb.push((read(base.join("busnum")).parse().unwrap_or(0), read(base.join("devnum")).parse().unwrap_or(0)));
            }
        }
    }
    usb.sort();
    for (index, (bus, dev)) in usb.into_iter().enumerate() {
        let node = roots.dev.join(format!("bus/usb/{bus:03}/{dev:03}"));
        corals.push(Coral { id: format!("usb:{index}"), kind: "usb", accessible: can_open(&node), node: node.to_string_lossy().into_owned() });
    }
    if let Ok(entries) = fs::read_dir(&roots.dev) {
        let mut apex: Vec<String> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.strip_prefix("apex_").is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))).collect();
        apex.sort();
        for entry in apex {
            let node = roots.dev.join(&entry);
            corals.push(Coral { id: format!("pci:{}", &entry[5..]), kind: "pci", accessible: can_open(&node), node: node.to_string_lossy().into_owned() });
        }
    }
    corals
}

fn detect_gpu_vendor(roots: &Roots) -> Option<&'static str> {
    if roots.proc.join("driver/nvidia/version").exists() { return Some("nvidia"); }
    let drivers: Vec<String> = fs::read_dir(roots.sys.join("class/drm")).ok()?.flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.starts_with("renderD"))
        .map(|name| fs::canonicalize(roots.sys.join("class/drm").join(name).join("device/driver")).ok().and_then(|path| path.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default()).collect();
    if drivers.iter().any(|driver| driver == "i915" || driver == "xe") { return Some("intel"); }
    if drivers.iter().any(|driver| driver == "amdgpu") { return Some("amd"); }
    None
}

/// The first NPU of a supported generation (`/sys/class/accel/accelN`).
fn detect_xdna(roots: &Roots, blur_root: &Path) -> Option<Xdna> {
    let mut names: Vec<String> = fs::read_dir(roots.sys.join("class/accel")).ok()?.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names.into_iter().find_map(|name| {
        let device = roots.sys.join("class/accel").join(&name).join("device");
        let generation = match (read(device.join("vendor")).as_str(), read(device.join("device")).as_str()) {
            ("0x1022", "0x1502") => 1,
            ("0x1022", "0x17f0") => 2,
            _ => return None,
        };
        let node = roots.dev.join("accel").join(&name);
        let marker = |file: &str| Some(read(blur_root.join(file))).filter(|text| !text.is_empty());
        Some(Xdna { generation, accessible: can_open(&node), node: node.to_string_lossy().into_owned(), runtime: marker("xdna-runtime"), error: marker("xdna-error") })
    })
}

/// `blur_root` is the install dir of the privacy blur (holds the `gpu-runtime` and `xdna-runtime` markers).
pub fn detect_accelerators(roots: &Roots, blur_root: &Path) -> Accelerators {
    let compatible = read(roots.proc.join("device-tree/compatible")).replace('\0', " ");
    let platform = ["rk3588", "rk3576", "rk3568", "rk3566", "rk3562"].iter().find(|name| compatible.contains(&format!("rockchip,{name}")));
    let rockchip_npu = platform.filter(|_| roots.dev.join("rknpu").exists() || roots.sys.join("module/rknpu").exists()).map(|name| (*name).to_owned());
    let runtime = Some(read(blur_root.join("gpu-runtime"))).filter(|runtime| !runtime.is_empty());
    Accelerators { corals: detect_corals(roots), gpu: Gpu { vendor: detect_gpu_vendor(roots), runtime }, rockchip_npu, xdna: detect_xdna(roots, blur_root) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const SAMPLE: &str = "ioctl: VIDIOC_ENUM_FMT\n\tType: Video Capture\n\n\t[0]: 'MJPG' (Motion-JPEG, compressed)\n\t\tSize: Discrete 1280x720\n\t\t\tInterval: Discrete 0.033s (30.000 fps)\n\t\t\tInterval: Discrete 0.067s (15.000 fps)\n\t\tSize: Discrete 640x480\n\t\t\tInterval: Discrete 0.033s (29.970 fps)\n\t[1]: 'YUYV' (YUYV 4:2:2)\n\t\tSize: Discrete 640x480\n\t\t\tInterval: Discrete 0.100s (10.000 fps)\n\t[2]: 'H264' (H.264)\n\t\tSize: Stepwise 160x120 - 1920x1080\n";

    #[test]
    fn v4l2_listings_become_formats_with_the_best_rate_per_size() {
        let formats = parse_v4l2_formats(SAMPLE);
        assert_eq!(formats.len(), 2, "formats without discrete sizes are dropped");
        assert_eq!((formats[0].fourcc.as_str(), formats[0].sizes.get("1280x720"), formats[0].sizes.get("640x480")), ("MJPG", Some(&30), Some(&30)));
        assert_eq!((formats[1].fourcc.as_str(), formats[1].sizes.get("640x480")), ("YUYV", Some(&10)));
    }

    #[test]
    fn names_keep_one_copy_of_a_repeated_model() {
        assert_eq!((clean_name("C920: C920"), clean_name("Cam: Other"), clean_name(" Plain ")), ("C920".to_owned(), "Cam: Other".to_owned(), "Plain".to_owned()));
    }

    /// A fake /sys and /dev with two UVC cameras (one without a serial) and a metadata node.
    fn fake_system() -> (PathBuf, Roots) {
        let root = std::env::temp_dir().join(format!("streambot-webcam-{}", uuid::Uuid::new_v4()));
        let (sys, dev) = (root.join("sys"), root.join("dev"));
        for (video, name, serial, index) in [("video0", "Cam A: Cam A", "SER1", "0"), ("video1", "Cam A: Cam A", "SER1", "1"), ("video2", "Cheap", "", "0")] {
            let usb = sys.join(format!("devices/usb-{video}"));
            let interface = usb.join("if0");
            fs::create_dir_all(&interface).unwrap();
            fs::write(usb.join("idVendor"), "046d\n").unwrap();
            fs::write(usb.join("idProduct"), "0825\n").unwrap();
            if !serial.is_empty() { fs::write(usb.join("serial"), format!("{serial}\n")).unwrap(); }
            let driver = sys.join("drivers/uvcvideo");
            fs::create_dir_all(&driver).unwrap();
            let _ = symlink(&driver, interface.join("driver"));
            let class = sys.join("class/video4linux").join(video);
            fs::create_dir_all(&class).unwrap();
            fs::write(class.join("name"), format!("{name}\n")).unwrap();
            fs::write(class.join("index"), format!("{index}\n")).unwrap();
            symlink(&interface, class.join("device")).unwrap();
            fs::create_dir_all(&dev).unwrap();
            fs::write(dev.join(video), "").unwrap();
        }
        fs::create_dir_all(dev.join("v4l/by-id")).unwrap();
        fs::create_dir_all(dev.join("v4l/by-path")).unwrap();
        symlink(dev.join("video0"), dev.join("v4l/by-id/usb-Vendor_Cam_A_SER1-video-index0")).unwrap();
        symlink(dev.join("video0"), dev.join("v4l/by-path/pci-0000:00:14.0-usb-0:1:1.0-video-index0")).unwrap();
        symlink(dev.join("video2"), dev.join("v4l/by-path/pci-0000:00:14.0-usb-0:2:1.0-video-index0")).unwrap();
        symlink(dev.join("video2"), dev.join("v4l/by-path/pci-0000:00:14.0-usbv2-0:2:1.0-video-index0")).unwrap();
        (root.clone(), Roots { sys, dev, proc: root.join("proc") })
    }

    #[tokio::test]
    async fn cameras_are_found_by_driver_and_get_the_most_stable_path() {
        let (root, roots) = fake_system();
        let devices = list_webcams(&roots).await;
        let dev = roots.dev.to_string_lossy().into_owned();
        assert_eq!(devices.iter().map(|device| (device.name.as_str(), device.stable)).collect::<Vec<_>>(), [("Cam A", "by-id"), ("Cheap", "by-path")]);
        assert_eq!(devices[0].path, format!("{dev}/v4l/by-id/usb-Vendor_Cam_A_SER1-video-index0"));
        assert_eq!((devices[0].node.clone(), devices[1].path.clone()), (format!("{dev}/video0"), format!("{dev}/v4l/by-path/pci-0000:00:14.0-usb-0:2:1.0-video-index0")));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn accelerators_come_from_usb_apex_and_the_blur_install() {
        let root = std::env::temp_dir().join(format!("streambot-accel-{}", uuid::Uuid::new_v4()));
        let (sys, dev, proc) = (root.join("sys"), root.join("dev"), root.join("proc"));
        for (name, bus, device) in [("1-2", "001", "027"), ("1-1", "001", "003"), ("2-1", "002", "001")] {
            let base = sys.join("bus/usb/devices").join(name);
            fs::create_dir_all(&base).unwrap();
            let (vendor, product) = if name == "2-1" { ("1d6b", "0002") } else if name == "1-1" { ("1a6e", "089a") } else { ("18d1", "9302") };
            fs::write(base.join("idVendor"), vendor).unwrap();
            fs::write(base.join("idProduct"), product).unwrap();
            fs::write(base.join("busnum"), bus.trim_start_matches('0')).unwrap();
            fs::write(base.join("devnum"), device.trim_start_matches('0')).unwrap();
        }
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("apex_0"), "").unwrap();
        fs::write(dev.join("apex_x"), "").unwrap();
        fs::create_dir_all(proc.join("device-tree")).unwrap();
        fs::write(proc.join("device-tree/compatible"), "radxa,rock-5b\0rockchip,rk3588\0").unwrap();
        fs::create_dir_all(sys.join("module/rknpu")).unwrap();
        let blur = root.join("blur");
        fs::create_dir_all(&blur).unwrap();
        fs::write(blur.join("gpu-runtime"), "cuda\n").unwrap();
        let found = detect_accelerators(&Roots { sys, dev, proc }, &blur);
        assert_eq!(found.corals.iter().map(|coral| (coral.id.as_str(), coral.kind)).collect::<Vec<_>>(), [("usb:0", "usb"), ("usb:1", "usb"), ("pci:0", "pci")]);
        assert!(found.corals[0].node.ends_with("dev/bus/usb/001/003") && !found.corals[0].accessible);
        assert_eq!((found.rockchip_npu.as_deref(), found.gpu.runtime.as_deref(), found.gpu.vendor), (Some("rk3588"), Some("cuda"), None));
        assert_eq!(serde_json::to_value(&found.corals[2]).unwrap(), json!({"id": "pci:0", "type": "pci", "node": found.corals[2].node, "accessible": true}));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn amd_npus_are_told_apart_by_their_pci_id() {
        let root = std::env::temp_dir().join(format!("streambot-xdna-{}", uuid::Uuid::new_v4()));
        let roots = Roots { sys: root.join("sys"), dev: root.join("dev"), proc: root.join("proc") };
        let blur = root.join("blur");
        fs::create_dir_all(&blur).unwrap();
        assert_eq!(detect_accelerators(&roots, &blur).xdna, None);
        let add = |name: &str, vendor: &str, product: &str| {
            let device = roots.sys.join("class/accel").join(name).join("device");
            fs::create_dir_all(&device).unwrap();
            fs::write(device.join("vendor"), format!("{vendor}\n")).unwrap();
            fs::write(device.join("device"), format!("{product}\n")).unwrap();
        };
        // Another vendor's accelerator and an unknown AMD NPU are skipped.
        add("accel0", "0x8086", "0x7d1d");
        add("accel1", "0x1022", "0x17f1");
        assert_eq!(detect_accelerators(&roots, &blur).xdna, None);
        add("accel2", "0x1022", "0x1502");
        let node = roots.dev.join("accel/accel2").to_string_lossy().into_owned();
        assert_eq!(detect_accelerators(&roots, &blur).xdna, Some(Xdna { generation: 1, node: node.clone(), accessible: false, runtime: None, error: None }));
        fs::write(blur.join("xdna-error"), "no space\n").unwrap();
        assert_eq!(detect_accelerators(&roots, &blur).xdna.and_then(|npu| npu.error).as_deref(), Some("no space"));
        fs::remove_file(blur.join("xdna-error")).unwrap();
        fs::create_dir_all(roots.dev.join("accel")).unwrap();
        fs::write(&node, "").unwrap();
        fs::write(blur.join("xdna-runtime"), "1.9.0\n").unwrap();
        add("accel2", "0x1022", "0x17f0");
        assert_eq!(detect_accelerators(&roots, &blur).xdna, Some(Xdna { generation: 2, node, accessible: true, runtime: Some("1.9.0".into()), error: None }));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn microphones_are_listed_without_monitor_sources() {
        let _serial = tools::SERIAL.lock().await;
        use std::sync::Arc;
        tools::set_runner(Some(Arc::new(|_, args, _| Box::pin(async move {
            if args.contains(&"--format=json".to_owned()) { Ok(json!([{"name": "alsa_input.usb-mic", "description": "USB Mic"}, {"name": "sink.monitor", "description": "Monitor"}, {"name": "bare", "description": ""}]).to_string()) } else { Err("no".into()) }
        }))));
        assert_eq!(list_audio_sources().await, [AudioSource { name: "alsa_input.usb-mic".into(), description: "USB Mic".into() }, AudioSource { name: "bare".into(), description: "bare".into() }]);
        tools::set_runner(Some(Arc::new(|_, args, _| Box::pin(async move {
            if args.contains(&"short".to_owned()) { Ok("1\tmic1\tmodule\n2\tmic1.monitor\tm".into()) } else { Err("old pactl".into()) }
        }))));
        assert_eq!(list_audio_sources().await, [AudioSource { name: "mic1".into(), description: "mic1".into() }]);
        tools::set_runner(None);
    }
}
