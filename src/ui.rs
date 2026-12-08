//! egui/eframe GUI (wgpu backend). Dropdowns for device/format/size/FPS,
//! live preview via a GPU texture, and an overlay showing measured end-to-end
//! latency and actual FPS. Hotplug changes re-enumerate automatically.
//! A settings window toggles the scaling filter, the stats graph and the info
//! panel; the graph plots capture FPS, display FPS and latency over a rolling
//! window, each curve selectable.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::capture::{Pipeline, StreamConfig};
use crate::enumerate::{self, DeviceInfo};
use crate::hotplug::HotplugWatcher;
use crate::recorder::RecStats;

/// Hard cap on history length regardless of window, so memory stays bounded
/// even at high FPS.
const MAX_SAMPLES: usize = 6000;

/// One point of measured stats, timestamped from app start.
struct Sample {
    t: f32,
    cap_fps: f32,
    disp_fps: f32,
    latency: f32,
}

/// Auto-pick profile: what to optimize the chosen mode for.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Profile {
    /// Lowest latency / highest fps — 1080p @ max.
    Competitive,
    /// Sharp and smooth — 1440p @ high fps.
    Balanced,
    /// Max detail — 4K @ 60.
    Quality,
}

/// How the preview fits the available area.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
enum FitMode {
    /// Whole image, keep aspect (letterbox).
    #[default]
    Fit,
    /// Fill the area, keep aspect (crop overflow).
    Fill,
    /// Fill the area, ignore aspect.
    Stretch,
    /// Native pixels, centered (crop if larger).
    OneToOne,
}

impl FitMode {
    fn label(self) -> &'static str {
        match self {
            FitMode::Fit => "Fit",
            FitMode::Fill => "Fill",
            FitMode::Stretch => "Stretch",
            FitMode::OneToOne => "1:1",
        }
    }
}

impl Profile {
    fn label(self) -> &'static str {
        match self {
            Profile::Competitive => "Competitive",
            Profile::Balanced => "Balanced",
            Profile::Quality => "Quality",
        }
    }
    fn hint(self) -> &'static str {
        match self {
            Profile::Competitive => {
                "1080p @ max fps (240/120) — lowest latency, smoothest motion for shooters."
            }
            Profile::Balanced => "1440p @ 120 — sharp and smooth, good all-round.",
            Profile::Quality => "4K @ 60 — maximum detail for slower / cinematic content.",
        }
    }
}

/// User-tweakable view options (the settings window).
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    nearest: bool,
    show_graph: bool,
    show_info: bool,
    window_secs: f32,
    show_cap: bool,
    show_disp: bool,
    show_lat: bool,
    fullscreen: bool,
    auto_on_detect: bool,
    auto_audio: bool,
    log_drops: bool,
    record_audio: bool,
    limit_rec_fps: bool,
    auto_restart: bool,
    fit: FitMode,
    flip_h: bool,
    flip_v: bool,
    clean_view: bool,
    show_osd: bool,
    profile: Profile,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            nearest: false,
            show_graph: true,
            show_info: true,
            window_secs: 15.0,
            show_cap: true,
            show_disp: true,
            show_lat: true,
            fullscreen: false,
            auto_on_detect: false,
            auto_audio: true,
            log_drops: true,
            record_audio: true,
            limit_rec_fps: true,
            auto_restart: true,
            fit: FitMode::Fit,
            flip_h: false,
            flip_v: false,
            clean_view: false,
            show_osd: false,
            profile: Profile::Balanced,
        }
    }
}

impl Settings {
    fn tex_options(&self) -> egui::TextureOptions {
        if self.nearest {
            egui::TextureOptions::NEAREST
        } else {
            egui::TextureOptions::LINEAR
        }
    }
}

fn default_volume() -> f32 {
    1.0
}

/// Default folder for screenshots and recordings: `~/Videos/v4live`.
fn default_output_dir() -> String {
    std::env::var_os("HOME")
        .map(|h| {
            PathBuf::from(h)
                .join("Videos/v4live")
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| "v4live".into())
}

/// Milliseconds since the Unix epoch — unique, sortable filename stamp.
fn epoch_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Encode an RGBA8 frame to a PNG file.
fn write_png(path: &Path, rgba: &[u8], w: u32, h: u32) -> std::io::Result<()> {
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let to_io = |e: png::EncodingError| std::io::Error::other(e.to_string());
    let mut writer = enc.write_header().map_err(to_io)?;
    writer.write_image_data(rgba).map_err(to_io)?;
    Ok(())
}

/// Load system Unicode fallback fonts (Noto / DejaVu) so non-Latin text and a
/// wider symbol range render instead of showing tofu boxes. egui's built-in
/// fonts cover Latin + the UI glyphs we use; these extend coverage where the
/// files exist. Plain `.ttf` only — variable `.ttc` collections can panic the
/// font parser, so they're skipped.
fn install_fonts(ctx: &egui::Context) {
    const CANDIDATES: [&str; 8] = [
        "/usr/share/fonts/google-noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/google-noto/NotoSansArabic-Regular.ttf",
        "/usr/share/fonts/google-noto/NotoSansHebrew-Regular.ttf",
        "/usr/share/fonts/google-noto/NotoSansThai-Regular.ttf",
        "/usr/share/fonts/gdouros-symbola/Symbola.ttf",
    ];
    let mut fonts = egui::FontDefinitions::default();
    let mut added = Vec::new();
    for path in CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            let name = path.rsplit('/').next().unwrap_or(path).to_string();
            fonts
                .font_data
                .insert(name.clone(), Arc::new(egui::FontData::from_owned(bytes)));
            added.push(name);
        }
    }
    if added.is_empty() {
        return; // keep egui defaults
    }
    // Append as fallbacks after the default fonts (built-ins win for shared
    // glyphs; these fill the gaps).
    for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        if let Some(v) = fonts.families.get_mut(&fam) {
            v.extend(added.iter().cloned());
        }
    }
    ctx.set_fonts(fonts);
}

/// Everything persisted between runs: view settings, the current selection
/// (by value, so it survives re-enumeration) and the audio input + volume.
#[derive(Serialize, Deserialize)]
struct Config {
    #[serde(default)]
    settings: Settings,
    #[serde(default)]
    audio_input: Option<String>,
    #[serde(default = "default_volume")]
    volume: f32,
    #[serde(default)]
    dev_path: Option<String>,
    #[serde(default)]
    fourcc: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    fps_num: Option<u32>,
    #[serde(default)]
    fps_den: Option<u32>,
    /// Folder for screenshots and recordings.
    #[serde(default = "default_output_dir")]
    output_dir: String,
}

fn config_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config"))
        })?;
    let dir = base.join("v4live");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("config.json"))
}

fn load_config() -> Option<Config> {
    let s = std::fs::read_to_string(config_path()?).ok()?;
    serde_json::from_str(&s).ok()
}

/// Map a saved selection (by value) to indices on the current device list.
/// Defaults to MJPEG + the largest size when nothing matches.
fn resolve_selection(devices: &[DeviceInfo], cfg: Option<&Config>) -> (usize, usize, usize, usize) {
    let dev_i = cfg
        .and_then(|c| c.dev_path.as_ref())
        .and_then(|p| devices.iter().position(|d| d.path.to_string_lossy() == *p))
        .unwrap_or(0);
    let Some(dev) = devices.get(dev_i) else {
        return (0, 0, 0, 0);
    };
    let fmt_i = cfg
        .and_then(|c| c.fourcc.as_ref())
        .and_then(|f| dev.formats.iter().position(|x| x.fourcc_str() == *f))
        .or_else(|| dev.formats.iter().position(|x| &x.fourcc == b"MJPG")) // MJPG default
        .unwrap_or(0);
    let Some(fmt) = dev.formats.get(fmt_i) else {
        return (dev_i, 0, 0, 0);
    };
    let size_i = cfg
        .and_then(|c| Some((c.width?, c.height?)))
        .and_then(|(w, h)| fmt.sizes.iter().position(|s| s.width == w && s.height == h))
        .or_else(|| {
            fmt.sizes
                .iter()
                .enumerate()
                .max_by_key(|(_, s)| s.width * s.height)
                .map(|(i, _)| i)
        })
        .unwrap_or(0);
    let fps_i = cfg
        .and_then(|c| Some((c.fps_num?, c.fps_den?)))
        .and_then(|(n, d)| {
            fmt.sizes
                .get(size_i)
                .and_then(|s| s.intervals.iter().position(|iv| iv.0 == n && iv.1 == d))
        })
        .unwrap_or(0);
    (dev_i, fmt_i, size_i, fps_i)
}

// Curve colors, shared by graph and legend.
const COL_CAP: egui::Color32 = egui::Color32::from_rgb(0x4f, 0xc3, 0xf7); // blue
const COL_DISP: egui::Color32 = egui::Color32::from_rgb(0x81, 0xc7, 0x84); // green
const COL_LAT: egui::Color32 = egui::Color32::from_rgb(0xff, 0xb7, 0x4d); // orange

pub struct App {
    devices: Vec<DeviceInfo>,
    sel_dev: usize,
    sel_fmt: usize,
    sel_size: usize,
    sel_fps: usize,

    pipeline: Option<Pipeline>,
    texture: Option<egui::TextureHandle>,
    tex_dims: (u32, u32),

    hotplug: HotplugWatcher,
    last_gen: u64,

    latency_ms: f32,
    display_fps: f32,
    last_present: Option<Instant>,

    audio: Option<crate::audio::AudioMonitor>,
    audio_devices: Vec<String>,
    /// Index of the selected input, or None when nothing is chosen/present —
    /// never a fail-open fallback to device 0 (that would be an unrelated mic).
    sel_audio: Option<usize>,
    /// The chosen input's name, remembered across unplug/re-enumeration so the
    /// selection is restored on replug and persisted; None = never chosen.
    audio_name: Option<String>,
    audio_error: Option<String>,
    volume: crate::audio::Volume,
    /// Live input peak level (shared with the active input stream) + its decayed
    /// display value for the VU meter.
    audio_level: crate::audio::Level,
    audio_level_disp: f32,
    /// Volume to restore on unmute (set when muting).
    vol_before_mute: f32,

    /// Freeze the preview on the last frame (capture keeps running).
    frozen: bool,
    /// Last window title pushed, to avoid resending an unchanged one.
    last_title: String,

    /// Auto-restart bookkeeping: when we last retried a failed capture and how
    /// many times in a row, to recover from transient USB errors without spin.
    last_restart: Option<Instant>,
    restart_count: u32,
    /// Path of the device the running pipeline was started on, so auto-restart
    /// only ever re-opens that same device (never a different one at the index).
    running_path: Option<PathBuf>,

    /// Running source-detection job (measures modes on a background thread).
    detecting: Option<JoinHandle<Option<crate::autodetect::Detected>>>,
    detect_status: Option<String>,

    /// Recent error messages (newest last), also appended to `log_path`.
    errors: VecDeque<String>,
    /// Last seen per-source error, so a persistent status is logged only once.
    last_cap_err: Option<String>,
    last_audio_err: Option<String>,
    log_path: Option<std::path::PathBuf>,
    /// Dropped-frame count already written to the log, and when (rate-limited).
    drop_logged: u64,
    drop_log_at: Instant,

    /// Running update check + its last result line.
    update_check: Option<JoinHandle<String>>,
    update_status: Option<String>,

    /// Serialized config last written, to persist only on actual change.
    last_cfg_json: String,

    /// Folder for screenshots + recordings, and the edit buffer for it.
    output_dir: String,
    /// Newest decoded frame (RGBA + dims), kept for the screenshot button.
    last_frame: Option<(Vec<u8>, u32, u32)>,
    /// Recording: shared stats while active, start instant, and target path.
    rec_stats: Option<Arc<RecStats>>,
    rec_started: Option<Instant>,
    rec_path: Option<PathBuf>,
    /// Audio capture stream feeding the recording (kept alive while recording;
    /// lives on the UI thread since cpal streams aren't Send).
    rec_audio_stream: Option<cpal::Stream>,
    /// Transient confirmation message (e.g. "saved …") and when it was set.
    toast: Option<(String, Instant)>,

    settings: Settings,
    show_settings: bool,
    /// Last fullscreen state we pushed to the viewport, so we only send a
    /// command when it actually changes.
    applied_fullscreen: bool,
    /// Device path we last auto-started, so auto-on-detect fires once per plug.
    auto_started_path: Option<std::path::PathBuf>,
    history: VecDeque<Sample>,
    start_time: Instant,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        let devices = enumerate::enumerate();
        let audio_devices = crate::audio::input_devices();
        let cfg = load_config();

        // Restore the saved selection (by value); default to MJPEG otherwise.
        let (sel_dev, sel_fmt, sel_size, sel_fps) = resolve_selection(&devices, cfg.as_ref());
        // Saved audio input by name; if absent and never chosen, auto-pick the
        // card's input and remember it; otherwise no selection (no fail-open).
        let mut audio_name = cfg.as_ref().and_then(|c| c.audio_input.clone());
        let sel_audio = match audio_name
            .as_ref()
            .and_then(|name| audio_devices.iter().position(|n| n == name))
        {
            Some(i) => Some(i),
            None if audio_name.is_none() => {
                let i = crate::audio::preferred_input(&audio_devices);
                if let Some(idx) = i {
                    audio_name = audio_devices.get(idx).cloned();
                }
                i
            }
            None => None,
        };
        let settings = cfg.as_ref().map(|c| c.settings.clone()).unwrap_or_default();
        let volume = crate::audio::Volume::new(cfg.as_ref().map(|c| c.volume).unwrap_or(1.0));
        let output_dir = cfg
            .as_ref()
            .map(|c| c.output_dir.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(default_output_dir);

        App {
            devices,
            audio: None,
            sel_audio,
            audio_name,
            audio_devices,
            audio_error: None,
            volume,
            audio_level: crate::audio::Level::new(),
            audio_level_disp: 0.0,
            vol_before_mute: 1.0,
            frozen: false,
            last_title: String::new(),
            last_restart: None,
            restart_count: 0,
            running_path: None,
            detecting: None,
            detect_status: None,
            errors: VecDeque::new(),
            last_cap_err: None,
            last_audio_err: None,
            log_path: error_log_path(),
            drop_logged: 0,
            drop_log_at: Instant::now(),
            update_check: None,
            update_status: None,
            last_cfg_json: String::new(),
            output_dir,
            last_frame: None,
            rec_stats: None,
            rec_started: None,
            rec_path: None,
            rec_audio_stream: None,
            toast: None,
            sel_dev,
            sel_fmt,
            sel_size,
            sel_fps,
            pipeline: None,
            texture: None,
            tex_dims: (0, 0),
            hotplug: HotplugWatcher::start(),
            last_gen: 0,
            latency_ms: 0.0,
            display_fps: 0.0,
            last_present: None,
            settings,
            show_settings: false,
            applied_fullscreen: false,
            auto_started_path: None,
            history: VecDeque::new(),
            start_time: Instant::now(),
        }
    }

    /// Build the current persistable config snapshot.
    fn current_config(&self) -> Config {
        let dev = self.devices.get(self.sel_dev);
        let fmt = dev.and_then(|d| d.formats.get(self.sel_fmt));
        let size = fmt.and_then(|f| f.sizes.get(self.sel_size));
        let iv = size.and_then(|s| s.intervals.get(self.sel_fps));
        Config {
            settings: self.settings.clone(),
            audio_input: self.audio_name.clone(),
            volume: self.volume.get(),
            dev_path: dev.map(|d| d.path.to_string_lossy().into_owned()),
            fourcc: fmt.map(|f| f.fourcc_str()),
            width: size.map(|s| s.width),
            height: size.map(|s| s.height),
            fps_num: iv.map(|(n, _)| *n),
            fps_den: iv.map(|(_, d)| *d),
            output_dir: self.output_dir.clone(),
        }
    }

    /// Persist the config, but only when it actually changed.
    fn save_config_if_changed(&mut self) {
        if let Ok(json) = serde_json::to_string_pretty(&self.current_config()) {
            if json != self.last_cfg_json {
                if let Some(p) = config_path() {
                    let _ = std::fs::write(p, &json);
                }
                self.last_cfg_json = json;
            }
        }
    }

    fn refresh_devices(&mut self) {
        // Preserve the current selection by path across a re-enumeration.
        let keep = self.devices.get(self.sel_dev).map(|d| d.path.clone());
        self.devices = enumerate::enumerate();
        if let Some(path) = keep {
            if let Some(i) = self.devices.iter().position(|d| d.path == path) {
                self.sel_dev = i;
            }
        }
        // Allow auto-start to fire again if the device it started was unplugged.
        if let Some(p) = &self.auto_started_path {
            if !self.devices.iter().any(|d| &d.path == p) {
                self.auto_started_path = None;
            }
        }
        self.audio_devices = crate::audio::input_devices();
        self.resolve_audio();
        self.clamp_selection();
    }

    /// Resolve `sel_audio` from the remembered name: match it on the current
    /// device list; if the name was never set, auto-pick the capture card's
    /// input and remember it; otherwise leave it unselected (remembered device
    /// absent). Never falls open to device 0.
    fn resolve_audio(&mut self) {
        let by_name = self
            .audio_name
            .as_ref()
            .and_then(|name| self.audio_devices.iter().position(|n| n == name));
        if by_name.is_some() {
            self.sel_audio = by_name;
            return;
        }
        if self.audio_name.is_none() {
            if let Some(i) = crate::audio::preferred_input(&self.audio_devices) {
                self.audio_name = self.audio_devices.get(i).cloned();
                self.sel_audio = Some(i);
                return;
            }
        }
        self.sel_audio = None; // remembered input absent / none to pick
    }

    fn clamp_selection(&mut self) {
        if self.sel_dev >= self.devices.len() {
            self.sel_dev = self.devices.len().saturating_sub(1);
        }
        let fmts = self
            .devices
            .get(self.sel_dev)
            .map(|d| d.formats.len())
            .unwrap_or(0);
        if self.sel_fmt >= fmts {
            self.sel_fmt = 0;
        }
        let sizes = self
            .devices
            .get(self.sel_dev)
            .and_then(|d| d.formats.get(self.sel_fmt))
            .map(|f| f.sizes.len())
            .unwrap_or(0);
        if self.sel_size >= sizes {
            self.sel_size = 0;
        }
        let fps = self
            .devices
            .get(self.sel_dev)
            .and_then(|d| d.formats.get(self.sel_fmt))
            .and_then(|f| f.sizes.get(self.sel_size))
            .map(|s| s.intervals.len())
            .unwrap_or(0);
        if self.sel_fps >= fps {
            self.sel_fps = 0;
        }
    }

    fn build_config(&self) -> Option<StreamConfig> {
        let dev = self.devices.get(self.sel_dev)?;
        let fmt = dev.formats.get(self.sel_fmt)?;
        let size = fmt.sizes.get(self.sel_size)?;
        let interval = size.intervals.get(self.sel_fps).copied().unwrap_or((1, 30));
        Some(StreamConfig {
            path: dev.path.clone(),
            fourcc: fmt.fourcc,
            width: size.width,
            height: size.height,
            interval,
        })
    }

    /// (Re)start only the video pipeline on the current selection. Records the
    /// device path so auto-restart can verify identity. Does not touch audio, so
    /// a restart never newly enables an input the user didn't ask for.
    fn restart_pipeline(&mut self) {
        // Dropping the old pipeline flushes any active recording to disk.
        self.rec_audio_stream = None; // stop the audio tap first
        self.pipeline = None; // stop any running pipeline first
        self.rec_stats = None;
        self.rec_started = None;
        self.rec_path = None;
        if let Some(cfg) = self.build_config() {
            self.running_path = Some(cfg.path.clone());
            self.pipeline = Some(Pipeline::start(cfg));
            self.latency_ms = 0.0;
            self.display_fps = 0.0;
            self.last_present = None;
            self.drop_logged = 0;
            self.drop_log_at = Instant::now();
            self.frozen = false;
        } else {
            self.running_path = None;
        }
    }

    fn start(&mut self) {
        self.restart_pipeline();
        // Auto-follow with audio: honor an explicit choice; auto-pick the card's
        // input only when nothing was chosen (resolve_audio), and start only if
        // there is a selection — never the OS default mic, never overwrite the
        // user's choice. Only on an explicit start, never on auto-restart.
        if self.pipeline.is_some() && self.settings.auto_audio && self.audio.is_none() {
            self.resolve_audio();
            if self.sel_audio.is_some() {
                self.toggle_audio();
            }
        }
    }

    fn stop(&mut self) {
        self.stop_recording();
        self.pipeline = None;
        self.running_path = None;
    }

    /// Transient confirmation shown in the status bar for a few seconds.
    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    /// Reflect live status in the window title (taskbar), only on change.
    fn update_window_title(&mut self, ctx: &egui::Context) {
        let actual = self
            .pipeline
            .as_ref()
            .and_then(|p| p.status.lock().unwrap().actual.clone());
        let title = match actual {
            Some(a) => {
                let mut t = format!("v4live — {}×{} @{:.0}", a.width, a.height, a.fps);
                if self.rec_stats.is_some() {
                    t.push_str(" • ⏺REC");
                } else if self.frozen {
                    t.push_str(" • ⏸");
                }
                t
            }
            None => "v4live".to_string(),
        };
        if title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }
    }

    /// Save the current frame as a timestamped PNG in the output folder.
    fn save_screenshot(&mut self) {
        let Some((rgba, w, h)) = self.last_frame.clone() else {
            self.set_toast("No frame to capture yet");
            return;
        };
        let dir = PathBuf::from(&self.output_dir);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.note_error(format!("screenshot: create dir: {e}"));
            return;
        }
        let path = dir.join(format!("v4live-{}.png", epoch_ms()));
        match write_png(&path, &rgba, w, h) {
            Ok(()) => self.set_toast(format!("📸 Saved {}", path.display())),
            Err(e) => self.note_error(format!("screenshot: {e}")),
        }
    }

    /// Begin recording the running MJPEG stream to a timestamped AVI.
    fn start_recording(&mut self) {
        if self.rec_stats.is_some() {
            return;
        }
        // Read negotiated params, then drop the pipeline borrow so the audio
        // setup below can take &mut self.
        let params = self.pipeline.as_ref().and_then(|p| {
            let s = p.status.lock().unwrap();
            s.actual.as_ref().map(|a| {
                (
                    a.fourcc,
                    a.width,
                    a.height,
                    if a.fps > 0.0 { a.fps } else { s.capture_fps },
                )
            })
        });
        let Some((fourcc, w, h, fps)) = params else {
            return;
        };
        if &fourcc != b"MJPG" {
            self.note_error(
                "recording needs MJPEG (lossless copy, no re-encode) — switch Format to MJPG"
                    .into(),
            );
            return;
        }
        let dir = PathBuf::from(&self.output_dir);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.note_error(format!("recording: create dir: {e}"));
            return;
        }
        let path = dir.join(format!("v4live-{}.avi", epoch_ms()));
        let fps = if fps > 0.0 { fps } else { 60.0 };

        // Limit the recorded frame rate so the file stays playable: a 240 fps
        // MJPEG AVI chokes most players. Keep every stride-th frame, target ~60.
        let stride = if self.settings.limit_rec_fps && fps > 90.0 {
            (fps / 60.0).round().max(1.0) as u32
        } else {
            1
        };
        let eff_fps = fps / stride as f32;

        // Separate channels: video is bounded (drops on back-pressure); audio is
        // unbounded so it never drops (audio drops = clicks, not just stutter).
        let (vtx, vrx) = std::sync::mpsc::sync_channel::<Vec<u8>>(256);
        let (atx, arx) = std::sync::mpsc::channel::<Vec<i16>>();
        let stats = Arc::new(RecStats::default());

        // Optional audio tap. Keep the cpal stream on this (UI) thread. A second
        // capture of the card's input may fail if the driver is exclusive — then
        // we record video only and note it.
        let mut audio_spec = None;
        if self.settings.record_audio {
            // Only ever record the input shown in the dropdown — never fall back
            // to the OS default microphone (that would capture an unrelated mic
            // the user never picked). No selection → video only.
            match self
                .sel_audio
                .and_then(|i| self.audio_devices.get(i))
                .cloned()
            {
                Some(name) => {
                    match crate::audio::start_record(Some(&name), atx, &self.audio_level) {
                        Ok((stream, spec)) => {
                            self.rec_audio_stream = Some(stream);
                            audio_spec = Some(spec);
                        }
                        Err(e) => {
                            self.note_error(format!("recording audio: {e} — recording video only"))
                        }
                    }
                }
                None => self
                    .note_error("recording audio: no input selected — recording video only".into()),
            }
        }

        let writer_stats = stats.clone();
        let wpath = path.clone();
        std::thread::Builder::new()
            .name("record".into())
            .spawn(move || {
                crate::recorder::record(wpath, w, h, eff_fps, audio_spec, vrx, arx, writer_stats)
            })
            .expect("spawn record thread");

        if let Some(pipe) = &self.pipeline {
            pipe.attach_recorder(vtx, stats.clone(), stride);
        }
        self.rec_stats = Some(stats);
        self.rec_started = Some(Instant::now());
        self.rec_path = Some(path);
    }

    /// Stop recording: drops both senders so the writer flushes and closes.
    fn stop_recording(&mut self) {
        if self.rec_stats.is_none() {
            return;
        }
        self.rec_audio_stream = None; // stop + drop the audio sender
        if let Some(pipe) = &self.pipeline {
            pipe.detach_recorder(); // drop the video sender
        }
        if let Some(p) = self.rec_path.take() {
            self.set_toast(format!("⏹ Recording saved {}", p.display()));
        }
        self.rec_stats = None;
        self.rec_started = None;
    }

    /// Append one timestamped line to the persistent log file (if we have one).
    fn append_log(&self, msg: &str) {
        if let Some(path) = &self.log_path {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                use std::io::Write;
                let _ = writeln!(f, "{secs}\t{msg}");
            }
        }
    }

    /// Record a real error: log file + the in-UI "Errors" history.
    fn note_error(&mut self, msg: String) {
        self.append_log(&msg);
        self.errors.push_back(msg);
        while self.errors.len() > 50 {
            self.errors.pop_front();
        }
    }

    /// Pick up any new capture/audio error (once per change) and, if enabled,
    /// rate-limited dropped-frame counts — logged to file only, not the error
    /// history (a dropped frame isn't a failure).
    fn collect_errors(&mut self) {
        let cap = self
            .pipeline
            .as_ref()
            .and_then(|p| p.status.lock().unwrap().error.clone());
        if cap != self.last_cap_err {
            self.last_cap_err = cap.clone();
            if let Some(e) = cap {
                self.note_error(format!("capture: {e}"));
            }
        }
        let au = self.audio_error.clone();
        if au != self.last_audio_err {
            self.last_audio_err = au.clone();
            if let Some(e) = au {
                self.note_error(format!("audio: {e}"));
            }
        }

        if self.settings.log_drops {
            let dropped = self
                .pipeline
                .as_ref()
                .map(|p| p.status.lock().unwrap().dropped_frames);
            if let Some(dropped) = dropped {
                if dropped > self.drop_logged
                    && self.drop_log_at.elapsed() >= Duration::from_secs(2)
                {
                    let delta = dropped - self.drop_logged;
                    self.drop_logged = dropped;
                    self.drop_log_at = Instant::now();
                    self.append_log(&format!("dropped {delta} frame(s) (total {dropped})"));
                }
            }
        }
    }

    /// Kick off a GitHub update check on a background thread.
    fn start_update_check(&mut self) {
        if self.update_check.is_some() {
            return;
        }
        self.update_status = Some("Checking …".into());
        self.update_check = Some(std::thread::spawn(crate::update::check));
    }

    /// Poll a running update check; store its result when done.
    fn poll_update(&mut self) {
        if self.update_check.as_ref().is_some_and(|h| h.is_finished()) {
            let h = self.update_check.take().unwrap();
            self.update_status = Some(h.join().unwrap_or_else(|_| "update check failed".into()));
        }
    }

    /// Start audio monitoring with the selected input, or stop it if running.
    fn toggle_audio(&mut self) {
        if self.audio.is_some() {
            self.audio = None;
            return;
        }
        // Require an explicitly selected input — never pass None, which would
        // open the OS default microphone the user never chose.
        let Some(name) = self
            .sel_audio
            .and_then(|i| self.audio_devices.get(i))
            .cloned()
        else {
            self.audio_error = Some("no audio input selected".into());
            return;
        };
        match crate::audio::AudioMonitor::start(Some(&name), &self.volume, &self.audio_level) {
            Ok(m) => {
                self.audio = Some(m);
                self.audio_error = None;
            }
            Err(e) => self.audio_error = Some(e),
        }
    }

    /// Toggle mute: remember the volume and drop to 0, or restore it.
    fn toggle_mute(&mut self) {
        let v = self.volume.get();
        if v > 0.0 {
            self.vol_before_mute = v;
            self.volume.set(0.0);
        } else {
            self.volume.set(if self.vol_before_mute > 0.0 {
                self.vol_before_mute
            } else {
                1.0
            });
        }
    }

    /// Kick off source auto-detect on a background thread: it measures what the
    /// attached source (e.g. a console) actually delivers and picks the best
    /// matching mode. Releases the device first so the probes can stream.
    fn start_detect(&mut self) {
        if self.detecting.is_some() {
            return;
        }
        let Some(dev) = self.devices.get(self.sel_dev).cloned() else {
            return;
        };
        if dev.formats.is_empty() {
            return;
        }
        self.stop(); // free /dev/video* for the probe pipelines
        let prefer_fps = self.settings.profile == Profile::Competitive;
        self.detect_status = Some("Calibrating — measuring source …".into());
        self.detecting = Some(
            std::thread::Builder::new()
                .name("autodetect".into())
                .spawn(move || crate::autodetect::detect(&dev, prefer_fps))
                .expect("spawn autodetect"),
        );
    }

    /// Apply a finished detection: select its mode and start streaming.
    fn apply_detected(&mut self, d: crate::autodetect::Detected) {
        self.sel_fmt = d.fmt_idx;
        self.sel_size = d.size_idx;
        self.sel_fps = d.fps_idx;
        self.clamp_selection();
        self.detect_status = Some(format!(
            "Source ~{:.0} fps → {}x{} @ {:.0} fps (measured {:.0})",
            d.source_fps, d.width, d.height, d.source_fps, d.measured_fps
        ));
        self.start();
    }

    /// Poll a running detection; apply its result once finished.
    fn poll_detect(&mut self) {
        if self.detecting.as_ref().is_some_and(|h| h.is_finished()) {
            let handle = self.detecting.take().unwrap();
            match handle.join().ok().flatten() {
                Some(d) => self.apply_detected(d),
                None => self.detect_status = Some("Auto-detect: no usable mode".into()),
            }
        }
    }

    /// Auto-detect on source detection: when enabled and nothing is running,
    /// detect once per physical device (tracked by path) so a manual stop isn't
    /// overridden.
    fn maybe_auto_start(&mut self) {
        if !self.settings.auto_on_detect || self.pipeline.is_some() || self.detecting.is_some() {
            return;
        }
        let Some(dev) = self.devices.get(self.sel_dev) else {
            return;
        };
        if dev.formats.is_empty() {
            return;
        }
        let path = dev.path.clone();
        if self.auto_started_path.as_ref() == Some(&path) {
            return;
        }
        self.auto_started_path = Some(path);
        self.start_detect();
    }

    /// Recover from a transient capture error (e.g. a USB hiccup): if the
    /// running pipeline reported an error and the device is still present,
    /// restart it, backing off 2 s between tries and giving up after 5 in a row
    /// (reset once a good frame arrives).
    fn maybe_auto_restart(&mut self) {
        if !self.settings.auto_restart || self.restart_count >= 5 {
            return;
        }
        let errored = self
            .pipeline
            .as_ref()
            .map(|p| p.status.lock().unwrap().error.is_some())
            .unwrap_or(false);
        if !errored {
            return;
        }
        // Only restart the *same* device that was running (by path) — never a
        // different camera that happens to sit at this index now.
        let same_device = self.running_path.as_ref().is_some_and(|p| {
            self.devices
                .get(self.sel_dev)
                .is_some_and(|d| &d.path == p && !d.formats.is_empty())
        });
        if !same_device {
            return;
        }
        let due = self
            .last_restart
            .map(|t| t.elapsed() >= Duration::from_secs(2))
            .unwrap_or(true);
        if !due {
            return;
        }
        self.last_restart = Some(Instant::now());
        self.restart_count += 1;
        self.note_error(format!(
            "capture error — auto-restart attempt {}/5",
            self.restart_count
        ));
        // Video only — don't re-enable audio the user may have turned off.
        self.restart_pipeline();
    }

    /// Pull the newest decoded frame (if any) and upload it to the GPU texture.
    fn pump_frame(&mut self, ctx: &egui::Context) {
        let Some(pipeline) = &self.pipeline else {
            return;
        };
        // Frozen: keep the last frame on screen, capture keeps running.
        if self.frozen {
            ctx.request_repaint();
            return;
        }
        if let Some(frame) = pipeline.decoded_slot.try_take() {
            // A good frame means capture is healthy — reset restart backoff.
            self.restart_count = 0;
            let now = Instant::now();
            let lat = now.duration_since(frame.captured).as_secs_f32() * 1000.0;
            self.latency_ms = ewma(self.latency_ms, lat);
            if let Some(prev) = self.last_present {
                let dt = now.duration_since(prev).as_secs_f32();
                if dt > 0.0 {
                    self.display_fps = ewma(self.display_fps, 1.0 / dt);
                }
            }
            self.last_present = Some(now);

            let cap_fps = pipeline.status.lock().unwrap().capture_fps;
            let opts = self.settings.tex_options();

            let dims = (frame.width, frame.height);
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [frame.width as usize, frame.height as usize],
                &frame.rgba,
            );
            match &mut self.texture {
                Some(tex) if self.tex_dims == dims => {
                    tex.set(image, opts);
                }
                _ => {
                    self.texture = Some(ctx.load_texture("preview", image, opts));
                    self.tex_dims = dims;
                }
            }
            // Keep the latest RGBA for the screenshot button.
            self.last_frame = Some((frame.rgba, frame.width, frame.height));

            // Record a stats sample and trim the rolling history by time + cap.
            let t = now.duration_since(self.start_time).as_secs_f32();
            self.history.push_back(Sample {
                t,
                cap_fps,
                disp_fps: self.display_fps,
                latency: self.latency_ms,
            });
            let cutoff = t - self.settings.window_secs;
            while self.history.front().is_some_and(|s| s.t < cutoff) {
                self.history.pop_front();
            }
            while self.history.len() > MAX_SAMPLES {
                self.history.pop_front();
            }
        }
        // Keep polling/painting while streaming.
        ctx.request_repaint();
    }
}

/// Trim long ALSA device names for the dropdown (full name is on hover).
fn short_audio(name: &str) -> String {
    if name.chars().count() <= 32 {
        name.to_string()
    } else {
        format!("{}…", name.chars().take(31).collect::<String>())
    }
}

/// Where persistent error logs go: `$XDG_STATE_HOME/v4live/v4live.log` (or
/// `~/.local/state/...`). Creates the directory; returns None if HOME is unset.
fn error_log_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state"))
        })?;
    let dir = base.join("v4live");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("v4live.log"))
}

fn ewma(cur: f32, sample: f32) -> f32 {
    if cur == 0.0 {
        sample
    } else {
        cur * 0.9 + sample * 0.1
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // Live hotplug: re-enumerate when the device set changes.
        let gen = self.hotplug.generation();
        if gen != self.last_gen {
            self.last_gen = gen;
            self.refresh_devices();
        }

        // Fullscreen: F11 toggles; only send a viewport command on change.
        if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
            self.settings.fullscreen = !self.settings.fullscreen;
        }
        if self.settings.fullscreen != self.applied_fullscreen {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.settings.fullscreen));
            self.applied_fullscreen = self.settings.fullscreen;
        }

        // Keyboard shortcuts (ignored while typing in a text field):
        // Space = Start/Stop, S = Screenshot, R = Record, P = Freeze, M = Mute.
        if ctx.memory(|m| m.focused().is_none()) {
            if ctx.input(|i| i.key_pressed(egui::Key::Space)) {
                if self.pipeline.is_some() {
                    self.stop();
                } else {
                    self.start();
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::S)) {
                self.save_screenshot();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::R)) {
                if self.rec_stats.is_some() {
                    self.stop_recording();
                } else {
                    self.start_recording();
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::P)) {
                self.frozen = !self.frozen;
            }
            if ctx.input(|i| i.key_pressed(egui::Key::M)) {
                self.toggle_mute();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::H)) {
                self.settings.clean_view = !self.settings.clean_view;
            }
            if ctx.input(|i| i.key_pressed(egui::Key::O)) {
                self.settings.show_osd = !self.settings.show_osd;
            }
            // Esc leaves clean view (common convention, in case H isn't known).
            if self.settings.clean_view && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.settings.clean_view = false;
            }
        }

        self.poll_detect();
        self.poll_update();
        self.collect_errors();
        self.maybe_auto_start();
        self.maybe_auto_restart();
        if self.detecting.is_some() || self.update_check.is_some() {
            ctx.request_repaint(); // keep polling background jobs
        }
        // VU meter: follow the live peak, decay smoothly; zero when idle.
        let lv = if self.audio.is_some() || self.rec_audio_stream.is_some() {
            self.audio_level.get()
        } else {
            0.0
        };
        self.audio_level_disp = lv.max(self.audio_level_disp * 0.85);
        // Freeze idles the decode pool (CPU/power) — capture/recording run on.
        if let Some(p) = &self.pipeline {
            p.set_paused(self.frozen);
        }
        self.update_window_title(&ctx);
        self.pump_frame(&ctx);

        self.settings_window(&ctx);

        // Clean view (H): only the video, for fullscreen. REC/FROZEN still show
        // as an on-video overlay.
        if !self.settings.clean_view {
            self.top_bar(ui);
            if self.settings.show_info {
                self.side_info(ui);
            }
            if self.settings.show_graph {
                self.graph_panel(ui);
            }
        } else {
            // Always-visible way back out (the top bar's button is hidden here).
            egui::Window::new("clean_exit")
                .title_bar(false)
                .resizable(false)
                .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-10.0, 10.0))
                .show(&ctx, |ui| {
                    if ui
                        .button("🖥 Show UI")
                        .on_hover_text("Leave clean view (H or Esc)")
                        .clicked()
                    {
                        self.settings.clean_view = false;
                    }
                });
        }
        self.preview(ui);

        self.save_config_if_changed();
    }
}

impl App {
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("controls").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                self.clamp_selection();

                // Device
                let dev_label = self
                    .devices
                    .get(self.sel_dev)
                    .map(|d| d.label())
                    .unwrap_or_else(|| "— no device —".into());
                let mut changed = false;
                egui::ComboBox::from_label("Device")
                    .selected_text(dev_label)
                    .width(320.0)
                    .show_ui(ui, |ui| {
                        for (i, d) in self.devices.iter().enumerate() {
                            changed |= ui
                                .selectable_value(&mut self.sel_dev, i, d.label())
                                .changed();
                        }
                    });
                if changed {
                    self.sel_fmt = 0;
                    self.sel_size = 0;
                    self.sel_fps = 0;
                }

                // Format
                let fmt_label = self
                    .devices
                    .get(self.sel_dev)
                    .and_then(|d| d.formats.get(self.sel_fmt))
                    .map(|f| f.label())
                    .unwrap_or_else(|| "—".into());
                let mut fmt_changed = false;
                egui::ComboBox::from_label("Format")
                    .selected_text(fmt_label)
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        if let Some(dev) = self.devices.get(self.sel_dev) {
                            for (i, f) in dev.formats.iter().enumerate() {
                                fmt_changed |= ui
                                    .selectable_value(&mut self.sel_fmt, i, f.label())
                                    .changed();
                            }
                        }
                    });
                if fmt_changed {
                    self.sel_size = 0;
                    self.sel_fps = 0;
                }

                // Resolution
                let size_label = self
                    .devices
                    .get(self.sel_dev)
                    .and_then(|d| d.formats.get(self.sel_fmt))
                    .and_then(|f| f.sizes.get(self.sel_size))
                    .map(|s| s.label())
                    .unwrap_or_else(|| "—".into());
                let mut size_changed = false;
                egui::ComboBox::from_label("Resolution")
                    .selected_text(size_label)
                    .width(160.0)
                    .show_ui(ui, |ui| {
                        if let Some(f) = self
                            .devices
                            .get(self.sel_dev)
                            .and_then(|d| d.formats.get(self.sel_fmt))
                        {
                            for (i, s) in f.sizes.iter().enumerate() {
                                size_changed |= ui
                                    .selectable_value(&mut self.sel_size, i, s.label())
                                    .changed();
                            }
                        }
                    });
                if size_changed {
                    self.sel_fps = 0;
                }

                // FPS
                let fps_label = self
                    .devices
                    .get(self.sel_dev)
                    .and_then(|d| d.formats.get(self.sel_fmt))
                    .and_then(|f| f.sizes.get(self.sel_size))
                    .and_then(|s| s.intervals.get(self.sel_fps))
                    .map(|(n, d)| format!("{:.0} fps", enumerate::interval_fps(*n, *d)))
                    .unwrap_or_else(|| "—".into());
                let mut fps_changed = false;
                egui::ComboBox::from_label("FPS")
                    .selected_text(fps_label)
                    .width(110.0)
                    .show_ui(ui, |ui| {
                        if let Some(s) = self
                            .devices
                            .get(self.sel_dev)
                            .and_then(|d| d.formats.get(self.sel_fmt))
                            .and_then(|f| f.sizes.get(self.sel_size))
                        {
                            for (i, (n, d)) in s.intervals.iter().enumerate() {
                                let txt = format!("{:.2} fps", enumerate::interval_fps(*n, *d));
                                fps_changed |=
                                    ui.selectable_value(&mut self.sel_fps, i, txt).changed();
                            }
                        }
                    });

                // Live-apply: if a stream is running and the mode selection
                // changed, restart it on the new format immediately.
                if self.pipeline.is_some()
                    && (changed || fmt_changed || size_changed || fps_changed)
                {
                    self.start();
                }
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let running = self.pipeline.is_some();
                let detecting = self.detecting.is_some();

                let green = egui::Color32::from_rgb(0x2e, 0x7d, 0x32);
                let red = egui::Color32::from_rgb(0x8e, 0x24, 0x24);
                let blue = egui::Color32::from_rgb(0x15, 0x65, 0xc0);

                if ui
                    .add_enabled(!running, egui::Button::new("▶ Start").fill(green))
                    .on_hover_text("Start capture on the selected device/format")
                    .clicked()
                {
                    self.start();
                }
                if ui
                    .add_enabled(running, egui::Button::new("■ Stop").fill(red))
                    .on_hover_text("Stop capture")
                    .clicked()
                {
                    self.stop();
                }
                let auto_txt = if detecting {
                    "⏳ Detecting…"
                } else {
                    "⚡ Auto"
                };
                if ui
                    .add_enabled(!detecting, egui::Button::new(auto_txt).fill(blue))
                    .on_hover_text(format!(
                        "Measure what the source delivers and pick the best mode ('{}' profile)",
                        self.settings.profile.label()
                    ))
                    .clicked()
                {
                    self.start_detect();
                }
                if ui
                    .button("⟳ Refresh")
                    .on_hover_text("Re-scan video + audio devices")
                    .clicked()
                {
                    self.refresh_devices();
                }
                let fs_txt = if self.settings.fullscreen {
                    "🗗 Window"
                } else {
                    "⛶ Fullscreen"
                };
                if ui
                    .button(fs_txt)
                    .on_hover_text("Toggle fullscreen (F11)")
                    .clicked()
                {
                    self.settings.fullscreen = !self.settings.fullscreen;
                }
                if ui
                    .button("⚙ Settings")
                    .on_hover_text("View options, profiles, auto mode")
                    .clicked()
                {
                    self.show_settings = !self.show_settings;
                }
                if ui
                    .button("🖥 Clean")
                    .on_hover_text("Hide all panels — video only (⌨ H or Esc, or the Show UI button)")
                    .clicked()
                {
                    self.settings.clean_view = true;
                }

                // Screenshot: save the current frame as PNG.
                if ui
                    .add_enabled(
                        self.last_frame.is_some(),
                        egui::Button::new("📸 Screenshot"),
                    )
                    .on_hover_text(format!("Save a PNG to {}", self.output_dir))
                    .clicked()
                {
                    self.save_screenshot();
                }

                // Record: MJPEG → AVI (lossless copy). Only for an MJPEG stream.
                let actual_mjpg = self
                    .pipeline
                    .as_ref()
                    .map(|p| p.status.lock().unwrap().actual.as_ref().map(|a| a.fourcc))
                    == Some(Some(*b"MJPG"));
                if self.rec_stats.is_some() {
                    let rec_red = egui::Color32::from_rgb(0xc6, 0x28, 0x28);
                    if ui
                        .add(egui::Button::new("⏹ Stop Rec").fill(rec_red))
                        .on_hover_text("Stop recording and finalize the file")
                        .clicked()
                    {
                        self.stop_recording();
                    }
                } else if ui
                    .add_enabled(running && actual_mjpg, egui::Button::new("⏺ Record"))
                    .on_hover_text(if actual_mjpg {
                        "Record the live MJPEG stream to an AVI (lossless copy)"
                    } else {
                        "Recording needs an MJPEG stream (switch Format to MJPG)"
                    })
                    .clicked()
                {
                    self.start_recording();
                }

                // Freeze: hold the last frame (capture keeps running).
                let freeze_txt = if self.frozen { "▶ Live" } else { "⏸ Freeze" };
                if ui
                    .add_enabled(running, egui::Button::new(freeze_txt))
                    .on_hover_text("Freeze/resume the preview (P)")
                    .clicked()
                {
                    self.frozen = !self.frozen;
                }

                // Audio monitor: input picker + on/off toggle.
                let audio_on = self.audio.is_some();
                let audio_label = self
                    .sel_audio
                    .and_then(|i| self.audio_devices.get(i))
                    .map(|n| short_audio(n))
                    .unwrap_or_else(|| "— no audio in —".into());
                let mut audio_changed = false;
                egui::ComboBox::from_id_salt("audio_in")
                    .selected_text(audio_label)
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        for (i, n) in self.audio_devices.iter().enumerate() {
                            audio_changed |= ui
                                .selectable_value(&mut self.sel_audio, Some(i), short_audio(n))
                                .on_hover_text(n)
                                .changed();
                        }
                    });
                // Remember the user's pick by name so it survives re-enumeration.
                if audio_changed {
                    self.audio_name = self.sel_audio.and_then(|i| self.audio_devices.get(i)).cloned();
                }
                let btn = if audio_on {
                    "🔈 Audio ✓"
                } else {
                    "🔈 Audio"
                };
                if ui
                    .add_enabled(!self.audio_devices.is_empty(), egui::Button::new(btn))
                    .clicked()
                {
                    self.toggle_audio();
                }
                // Mute toggle (M).
                let muted = self.volume.get() <= 0.0;
                if ui
                    .button(if muted { "🔇" } else { "🔉" })
                    .on_hover_text("Mute/unmute monitor (M)")
                    .clicked()
                {
                    self.toggle_mute();
                }
                // Volume: live gain, applied to the running monitor immediately.
                let mut vol = self.volume.get();
                if ui
                    .add(
                        egui::Slider::new(&mut vol, 0.0..=1.5)
                            .show_value(false)
                            .text("🔊"),
                    )
                    .on_hover_text(format!("Volume {:.0}%", vol * 100.0))
                    .changed()
                {
                    self.volume.set(vol);
                }
                // VU meter: live input peak (green→red), active while monitoring
                // or recording — confirms the card's audio is actually arriving.
                if self.audio.is_some() || self.rec_audio_stream.is_some() {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(70.0, 12.0), egui::Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(rect, 2.0, egui::Color32::from_gray(30));
                    let lv = self.audio_level_disp.clamp(0.0, 1.0);
                    let col = if lv > 0.9 {
                        egui::Color32::from_rgb(0xe5, 0x3e, 0x3e)
                    } else {
                        egui::Color32::from_rgb(0x66, 0xbb, 0x6a)
                    };
                    let fill = egui::Rect::from_min_size(
                        rect.min,
                        egui::vec2(rect.width() * lv, rect.height()),
                    );
                    p.rect_filled(fill, 2.0, col);
                }
                // Re-open the stream on the new device if it was already running.
                if audio_changed && self.audio.is_some() {
                    self.audio = None;
                    self.toggle_audio();
                }
                if let Some(e) = &self.audio_error {
                    ui.colored_label(egui::Color32::LIGHT_RED, format!("audio: {e}"));
                }
                ui.separator();
                if running {
                    let (cap_fps, mbps, frame_kb) = self
                        .pipeline
                        .as_ref()
                        .map(|p| {
                            let s = p.status.lock().unwrap();
                            (s.capture_fps, s.bitrate_mbps, s.frame_kb)
                        })
                        .unwrap_or((0.0, 0.0, 0.0));
                    ui.colored_label(
                        egui::Color32::LIGHT_GREEN,
                        format!(
                            "⏱ latency {:.1} ms   •   capture {:.1} fps   •   display {:.1} fps   •   {:.0} Mbps ({:.0} KB/frame)",
                            self.latency_ms, cap_fps, self.display_fps, mbps, frame_kb
                        ),
                    );
                } else if self.detecting.is_some() {
                    ui.colored_label(egui::Color32::LIGHT_YELLOW, "⏳ calibrating …");
                } else {
                    ui.weak("stopped");
                }
                if self.frozen && running {
                    ui.colored_label(egui::Color32::from_rgb(0x4f, 0xc3, 0xf7), "⏸ FROZEN");
                }
                if let Some(m) = &self.detect_status {
                    ui.weak(m);
                }

                // Recording indicator: blinking ● REC, elapsed, dropped count.
                if let (Some(stats), Some(since)) = (&self.rec_stats, self.rec_started) {
                    let secs = since.elapsed().as_secs();
                    let frames = stats.frames.load(std::sync::atomic::Ordering::Relaxed);
                    let dropped = stats.dropped.load(std::sync::atomic::Ordering::Relaxed);
                    let bytes = stats.bytes.load(std::sync::atomic::Ordering::Relaxed);
                    let blink = (since.elapsed().as_millis() / 500) % 2 == 0;
                    let dot = if blink { "●" } else { "○" };
                    let mic = if self.rec_audio_stream.is_some() {
                        " 🎤"
                    } else {
                        ""
                    };
                    let mut txt = format!(
                        "{dot} REC{mic} {:02}:{:02}  {} f  {:.0} MB",
                        secs / 60,
                        secs % 60,
                        frames,
                        bytes as f64 / 1_000_000.0,
                    );
                    if dropped > 0 {
                        txt.push_str(&format!("  (dropped {dropped})"));
                    }
                    ui.colored_label(egui::Color32::from_rgb(0xff, 0x52, 0x52), txt);
                    if let Some(err) = stats.error.lock().unwrap().clone() {
                        ui.colored_label(egui::Color32::LIGHT_RED, format!("rec: {err}"));
                    }
                }

                // Transient toast (screenshot / recording-saved confirmation).
                if let Some((msg, at)) = &self.toast {
                    if at.elapsed() < Duration::from_secs(5) {
                        ui.colored_label(egui::Color32::LIGHT_BLUE, msg);
                    } else {
                        self.toast = None;
                    }
                }
            });
            ui.add_space(4.0);
        });
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        egui::Window::new("⚙ Settings")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let s = &mut self.settings;
                ui.strong("Display");
                ui.checkbox(&mut s.fullscreen, "Fullscreen (F11)");
                ui.separator();

                ui.strong("Auto mode");
                ui.checkbox(
                    &mut s.auto_on_detect,
                    "Auto-detect source + start when a device appears",
                );
                ui.checkbox(
                    &mut s.auto_audio,
                    "Auto-start audio on the capture card's input",
                );
                ui.checkbox(
                    &mut s.auto_restart,
                    "Auto-restart capture on a transient error",
                );
                ui.label("Profile:");
                ui.radio_value(&mut s.profile, Profile::Competitive, "Competitive");
                ui.radio_value(&mut s.profile, Profile::Balanced, "Balanced");
                ui.radio_value(&mut s.profile, Profile::Quality, "Quality");
                ui.add_space(2.0);
                ui.weak(s.profile.hint());
                ui.add_space(4.0);
                egui::CollapsingHeader::new("Which mode for what?").show(ui, |ui| {
                    ui.label(
                        "• Competitive — 1080p @ 240/120: lowest latency, smoothest motion. \
                         Best for fast shooters / fighting games (e.g. PS5 120 Hz mode).\n\
                         • Balanced — 1440p @ 120/144: sharp and still very smooth. \
                         Good all-round default.\n\
                         • Quality — 4K (3840) @ 60: maximum detail, higher latency. \
                         Best for slower / cinematic content and screenshots.\n\n\
                         MJPEG carries the high res/fps modes. YUYV/NV12 are uncompressed \
                         (no JPEG artifacts) but limited to lower res/fps over USB. \
                         Avoid 4096 (DCI) unless you need it — it is the most decode-heavy.",
                    );
                });
                ui.separator();

                ui.strong("Preview");
                ui.checkbox(&mut s.nearest, "Nearest-neighbor scaling (sharp pixels)");
                ui.horizontal(|ui| {
                    ui.label("Fit:");
                    for m in [
                        FitMode::Fit,
                        FitMode::Fill,
                        FitMode::Stretch,
                        FitMode::OneToOne,
                    ] {
                        ui.selectable_value(&mut s.fit, m, m.label());
                    }
                });
                ui.horizontal(|ui| {
                    ui.checkbox(&mut s.flip_h, "Flip H");
                    ui.checkbox(&mut s.flip_v, "Flip V");
                    ui.checkbox(&mut s.clean_view, "Clean view (H)");
                });
                ui.checkbox(&mut s.show_osd, "On-video stats overlay (O)");
                ui.separator();
                ui.strong("Panels");
                ui.checkbox(&mut s.show_info, "Device info panel");
                ui.checkbox(&mut s.show_graph, "Stats graph");
                ui.separator();
                ui.strong("Graph");
                ui.horizontal(|ui| {
                    ui.label("Window");
                    ui.add(egui::Slider::new(&mut s.window_secs, 5.0..=60.0).suffix(" s"));
                });
                ui.horizontal(|ui| {
                    ui.colored_label(COL_CAP, "■");
                    ui.checkbox(&mut s.show_cap, "Capture FPS");
                });
                ui.horizontal(|ui| {
                    ui.colored_label(COL_DISP, "■");
                    ui.checkbox(&mut s.show_disp, "Display FPS");
                });
                ui.horizontal(|ui| {
                    ui.colored_label(COL_LAT, "■");
                    ui.checkbox(&mut s.show_lat, "Latency (ms)");
                });
                ui.separator();
                ui.strong("Logging");
                ui.checkbox(&mut s.log_drops, "Log dropped frames to the log file");

                // `s` is no longer used below, so we can touch self again.
                ui.separator();
                ui.strong("Files");
                ui.label("Save folder (screenshots + recordings):");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.output_dir).desired_width(240.0));
                    if ui.button("📂 Open").clicked() {
                        let _ = std::process::Command::new("xdg-open")
                            .arg(&self.output_dir)
                            .spawn();
                    }
                });
                ui.checkbox(
                    &mut self.settings.record_audio,
                    "Record audio into the video (PCM)",
                );
                ui.checkbox(
                    &mut self.settings.limit_rec_fps,
                    "Limit recording to ~60 fps (playable file)",
                )
                .on_hover_text(
                    "A 240 fps MJPEG file chokes most players. On keeps every \
                     few frames to target ~60 fps; off records every frame.",
                );
                ui.weak(
                    "📸 Screenshot = PNG · ⏺ Record = MJPEG→AVI (lossless copy) + PCM audio.\n\
                     Shortcuts: Space Start/Stop · S Screenshot · R Record · P Freeze · M Mute · H Clean · O OSD.",
                );
                ui.separator();
                ui.strong("About");
                ui.label(format!(
                    "v4live {} ({})",
                    env!("CARGO_PKG_VERSION"),
                    crate::update::short_local()
                ));
                if let Some(p) = &self.log_path {
                    ui.weak(format!("Log: {}", p.display()));
                }
                if ui
                    .add_enabled(
                        self.update_check.is_none(),
                        egui::Button::new("Check for updates"),
                    )
                    .on_hover_text("Compares this build to the latest commit on GitHub (needs git)")
                    .clicked()
                {
                    self.start_update_check();
                }
                if let Some(st) = &self.update_status {
                    ui.weak(st);
                }
            });
        self.show_settings = open;
    }

    fn graph_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("graph")
            .resizable(false)
            .exact_size(170.0)
            .show(ui, |ui| {
                ui.add_space(2.0);
                let (cap, disp, lat) = self
                    .history
                    .back()
                    .map(|s| (s.cap_fps, s.disp_fps, s.latency))
                    .unwrap_or((0.0, 0.0, 0.0));
                ui.horizontal(|ui| {
                    if self.settings.show_cap {
                        ui.colored_label(COL_CAP, format!("● capture {cap:.1} fps"));
                    }
                    if self.settings.show_disp {
                        ui.colored_label(COL_DISP, format!("● display {disp:.1} fps"));
                    }
                    if self.settings.show_lat {
                        ui.colored_label(COL_LAT, format!("● latency {lat:.1} ms"));
                    }
                });
                let (resp, painter) =
                    ui.allocate_painter(ui.available_size(), egui::Sense::hover());
                self.draw_graph(&painter, resp.rect);
            });
    }

    /// Paint the rolling stats graph: FPS on the left scale, latency on its own
    /// right scale, newest sample at the right edge.
    fn draw_graph(&self, painter: &egui::Painter, rect: egui::Rect) {
        painter.rect_filled(rect, 4.0, egui::Color32::from_gray(20));
        if self.history.len() < 2 {
            return;
        }
        let now_t = self.history.back().unwrap().t;
        let window = self.settings.window_secs.max(1.0);

        // Axis ranges, rounded up a little and floored to sane minimums.
        let mut max_fps = 30.0f32;
        let mut max_lat = 20.0f32;
        for s in &self.history {
            if self.settings.show_cap {
                max_fps = max_fps.max(s.cap_fps);
            }
            if self.settings.show_disp {
                max_fps = max_fps.max(s.disp_fps);
            }
            if self.settings.show_lat {
                max_lat = max_lat.max(s.latency);
            }
        }
        max_fps *= 1.1;
        max_lat *= 1.1;

        // Horizontal gridlines + left (FPS) labels.
        let grid = egui::Stroke::new(1.0, egui::Color32::from_gray(45));
        for i in 0..=4 {
            let f = i as f32 / 4.0;
            let y = rect.bottom() - f * rect.height();
            painter.line_segment(
                [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
                grid,
            );
            painter.text(
                egui::pos2(rect.left() + 2.0, y),
                egui::Align2::LEFT_BOTTOM,
                format!("{:.0}", f * max_fps),
                egui::FontId::monospace(9.0),
                egui::Color32::from_gray(130),
            );
        }

        let x_of = |t: f32| rect.right() - ((now_t - t) / window) * rect.width();
        let plot = |enabled: bool, color: egui::Color32, max: f32, get: &dyn Fn(&Sample) -> f32| {
            if !enabled || max <= 0.0 {
                return;
            }
            let stroke = egui::Stroke::new(1.5, color);
            let mut prev: Option<egui::Pos2> = None;
            for s in &self.history {
                let x = x_of(s.t);
                let y = rect.bottom() - (get(s) / max).clamp(0.0, 1.0) * rect.height();
                let p = egui::pos2(x, y);
                if let Some(pp) = prev {
                    painter.line_segment([pp, p], stroke);
                }
                prev = Some(p);
            }
        };
        plot(self.settings.show_cap, COL_CAP, max_fps, &|s| s.cap_fps);
        plot(self.settings.show_disp, COL_DISP, max_fps, &|s| s.disp_fps);
        plot(self.settings.show_lat, COL_LAT, max_lat, &|s| s.latency);
    }

    fn side_info(&mut self, ui: &mut egui::Ui) {
        egui::Panel::right("info")
            .resizable(false)
            .exact_size(260.0)
            .show(ui, |ui| {
                ui.heading("Device");
                if let Some(dev) = self.devices.get(self.sel_dev) {
                    egui::Grid::new("caps")
                        .num_columns(2)
                        .striped(true)
                        .show(ui, |ui| {
                            ui.label("Path");
                            ui.label(dev.path.display().to_string());
                            ui.end_row();
                            ui.label("Card");
                            ui.label(&dev.card);
                            ui.end_row();
                            ui.label("Driver");
                            ui.label(&dev.driver);
                            ui.end_row();
                            ui.label("Bus");
                            ui.label(&dev.bus);
                            ui.end_row();
                            ui.label("Formats");
                            ui.label(dev.formats.len().to_string());
                            ui.end_row();
                        });
                } else {
                    ui.weak(
                        "No capture device found.\nPlug one in — it appears here automatically.",
                    );
                }

                ui.separator();
                ui.heading("Negotiated");
                if let Some(p) = &self.pipeline {
                    let s = p.status.lock().unwrap();
                    if let Some(a) = &s.actual {
                        egui::Grid::new("neg")
                            .num_columns(2)
                            .striped(true)
                            .show(ui, |ui| {
                                ui.label("Format");
                                ui.label(String::from_utf8_lossy(&a.fourcc).to_string());
                                ui.end_row();
                                ui.label("Size");
                                ui.label(format!("{}x{}", a.width, a.height));
                                ui.end_row();
                                ui.label("FPS (req)");
                                ui.label(format!("{:.2}", a.fps));
                                ui.end_row();
                                ui.label("Frames");
                                ui.label(format!(
                                    "{} cap / {} dec",
                                    s.captured_frames, s.decoded_frames
                                ));
                                ui.end_row();
                                ui.label("Dropped");
                                ui.label(s.dropped_frames.to_string());
                                ui.end_row();
                                ui.label("Bitrate");
                                ui.label(format!("{:.0} Mbps", s.bitrate_mbps));
                                ui.end_row();
                                ui.label("Frame size");
                                ui.label(format!("{:.0} KB", s.frame_kb));
                                ui.end_row();
                            });
                        if s.dropped_frames > 0 {
                            ui.weak(format!(
                                "{} frame(s) dropped (undecodable — often a truncated \
                                 MJPEG over a saturated USB link). Last good frame kept.",
                                s.dropped_frames
                            ));
                        }
                    }
                    if let Some(err) = &s.error {
                        ui.separator();
                        ui.colored_label(egui::Color32::LIGHT_RED, err);
                    }
                } else {
                    ui.weak("Pick a device/format and press Start.");
                }

                if !self.errors.is_empty() {
                    ui.separator();
                    egui::CollapsingHeader::new(format!("⚠ Errors ({})", self.errors.len())).show(
                        ui,
                        |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(140.0)
                                .show(ui, |ui| {
                                    for e in self.errors.iter().rev() {
                                        ui.colored_label(egui::Color32::LIGHT_RED, e);
                                    }
                                });
                            if let Some(p) = &self.log_path {
                                ui.weak(format!("Saved to {}", p.display()));
                            }
                            if ui.button("Clear").clicked() {
                                self.errors.clear();
                            }
                        },
                    );
                }
            });
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            let area = ui.max_rect();
            if let Some(tex) = &self.texture {
                let src = egui::vec2(self.tex_dims.0 as f32, self.tex_dims.1 as f32);
                if src.x > 0.0 && src.y > 0.0 {
                    let avail = area.size();
                    // Target rect per fit mode (overflow is clipped to the panel).
                    let draw = match self.settings.fit {
                        FitMode::Fit => src * (avail.x / src.x).min(avail.y / src.y),
                        FitMode::Fill => src * (avail.x / src.x).max(avail.y / src.y),
                        FitMode::Stretch => avail,
                        FitMode::OneToOne => src,
                    };
                    let rect = egui::Rect::from_center_size(area.center(), draw);
                    // Flip by inverting the UV rectangle (no pixel work).
                    let (u0, u1) = if self.settings.flip_h {
                        (1.0, 0.0)
                    } else {
                        (0.0, 1.0)
                    };
                    let (v0, v1) = if self.settings.flip_v {
                        (1.0, 0.0)
                    } else {
                        (0.0, 1.0)
                    };
                    let painter = ui.painter_at(area); // clip overflow (Fill/1:1)
                    painter.image(
                        tex.id(),
                        rect,
                        egui::Rect::from_min_max(egui::pos2(u0, v0), egui::pos2(u1, v1)),
                        egui::Color32::WHITE,
                    );
                    self.preview_overlay(&painter, area);
                }
            } else {
                ui.centered_and_justified(|ui| {
                    ui.weak("No video. Select a device and press Start.");
                });
            }
        });
    }

    /// Minimal on-video status (top-left): REC dot and FROZEN — so they're
    /// visible in fullscreen / clean view where the top bar is hidden.
    fn preview_overlay(&self, painter: &egui::Painter, area: egui::Rect) {
        let mut y = area.top() + 10.0;
        let x = area.left() + 12.0;
        if self.rec_stats.is_some() {
            let blink = self
                .rec_started
                .map(|t| (t.elapsed().as_millis() / 500) % 2 == 0)
                .unwrap_or(true);
            if blink {
                painter.circle_filled(
                    egui::pos2(x + 4.0, y + 6.0),
                    5.0,
                    egui::Color32::from_rgb(0xff, 0x52, 0x52),
                );
            }
            painter.text(
                egui::pos2(x + 16.0, y),
                egui::Align2::LEFT_TOP,
                "REC",
                egui::FontId::proportional(14.0),
                egui::Color32::from_rgb(0xff, 0x52, 0x52),
            );
            y += 20.0;
        }
        if self.frozen {
            painter.text(
                egui::pos2(x, y),
                egui::Align2::LEFT_TOP,
                "⏸ FROZEN",
                egui::FontId::proportional(14.0),
                egui::Color32::from_rgb(0x4f, 0xc3, 0xf7),
            );
        }

        // OSD stats (toggle O): bottom-left, works in clean view / fullscreen.
        if self.settings.show_osd {
            let (res, cap) = match &self.pipeline {
                Some(p) => {
                    let st = p.status.lock().unwrap();
                    let cap = st.capture_fps;
                    let res = st
                        .actual
                        .as_ref()
                        .map(|a| format!("{}×{} @{:.0}", a.width, a.height, a.fps))
                        .unwrap_or_else(|| "—".into());
                    (res, cap)
                }
                None => ("—".into(), 0.0),
            };
            let lines = [
                res,
                format!("cap {cap:.0} / disp {:.0} fps", self.display_fps),
                format!("latency {:.1} ms", self.latency_ms),
            ];
            let font = egui::FontId::monospace(13.0);
            let mut oy = area.bottom() - 12.0 - lines.len() as f32 * 17.0;
            for ln in lines {
                painter.text(
                    egui::pos2(x, oy),
                    egui::Align2::LEFT_TOP,
                    &ln,
                    font.clone(),
                    egui::Color32::from_rgb(0xb9, 0xf6, 0xca),
                );
                oy += 17.0;
            }
        }
    }
}
