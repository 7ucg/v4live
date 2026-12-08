//! Full enumeration of V4L2 capture devices: every /dev/video*, its caps, and
//! for each device every pixel format, every frame size (discrete AND
//! stepwise) and every frame interval (FPS). Mirrors what
//! `v4l2-ctl --list-formats-ext` reports.

use std::path::PathBuf;

use v4l::context;
use v4l::frameinterval::FrameIntervalEnum;
use v4l::framesize::FrameSizeEnum;
use v4l::video::Capture;
use v4l::{Device, FourCC};

/// Cap on discrete sizes generated from a stepwise range, so a driver that
/// reports a huge continuous range does not produce thousands of entries.
const STEPWISE_SIZE_CAP: usize = 16;

#[derive(Clone)]
pub struct DeviceInfo {
    pub path: PathBuf,
    pub driver: String,
    pub card: String,
    pub bus: String,
    pub formats: Vec<FormatInfo>,
}

impl DeviceInfo {
    /// e.g. "/dev/video0 — USB Video (uvcvideo)"
    pub fn label(&self) -> String {
        format!("{} — {} ({})", self.path.display(), self.card, self.driver)
    }
}

#[derive(Clone)]
pub struct FormatInfo {
    pub fourcc: [u8; 4],
    pub description: String,
    pub sizes: Vec<SizeInfo>,
}

impl FormatInfo {
    pub fn fourcc_str(&self) -> String {
        String::from_utf8_lossy(&self.fourcc).trim_end().to_string()
    }
    pub fn label(&self) -> String {
        format!("{} — {}", self.fourcc_str(), self.description)
    }
}

#[derive(Clone)]
pub struct SizeInfo {
    pub width: u32,
    pub height: u32,
    pub stepwise: bool,
    /// Frame intervals as (numerator, denominator) seconds-per-frame, so the
    /// exact value can be fed back to VIDIOC_S_PARM. FPS = denom/num.
    pub intervals: Vec<(u32, u32)>,
}

impl SizeInfo {
    pub fn label(&self) -> String {
        let tag = if self.stepwise { " (stepwise)" } else { "" };
        format!("{}x{}{}", self.width, self.height, tag)
    }
}

pub fn interval_fps(num: u32, denom: u32) -> f32 {
    if num == 0 {
        0.0
    } else {
        denom as f32 / num as f32
    }
}

/// Enumerate every video node. Nodes that cannot be opened or report no
/// capture formats are still listed (with an empty format list) so the user
/// sees them; truly broken nodes are skipped.
pub fn enumerate() -> Vec<DeviceInfo> {
    let mut out = Vec::new();
    for node in context::enum_devices() {
        let dev = match Device::with_path(node.path()) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let caps = match dev.query_caps() {
            Ok(c) => c,
            Err(_) => continue,
        };
        let formats = enum_formats(&dev);
        out.push(DeviceInfo {
            path: node.path().to_path_buf(),
            driver: caps.driver,
            card: caps.card,
            bus: caps.bus,
            formats,
        });
    }
    out
}

fn enum_formats(dev: &Device) -> Vec<FormatInfo> {
    let descs = match Capture::enum_formats(dev) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let mut formats = Vec::new();
    for desc in descs {
        let sizes = enum_sizes(dev, desc.fourcc);
        formats.push(FormatInfo {
            fourcc: desc.fourcc.repr,
            description: desc.description,
            sizes,
        });
    }
    formats
}

fn enum_sizes(dev: &Device, fourcc: FourCC) -> Vec<SizeInfo> {
    let frame_sizes = match Capture::enum_framesizes(dev, fourcc) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let mut sizes = Vec::new();
    for fs in frame_sizes {
        match fs.size {
            FrameSizeEnum::Discrete(d) => {
                sizes.push(make_size(dev, fourcc, d.width, d.height, false));
            }
            FrameSizeEnum::Stepwise(sw) => {
                for (w, h) in stepwise_points(&sw) {
                    sizes.push(make_size(dev, fourcc, w, h, true));
                }
            }
        }
    }
    sizes
}

/// Expand a stepwise size range into a bounded set of concrete sizes
/// (min, max, and evenly spaced points in between).
fn stepwise_points(sw: &v4l::framesize::Stepwise) -> Vec<(u32, u32)> {
    let step_w = sw.step_width.max(1);
    let step_h = sw.step_height.max(1);
    let w_count = ((sw.max_width - sw.min_width) / step_w) as usize + 1;
    let h_count = ((sw.max_height - sw.min_height) / step_h) as usize + 1;
    let count = w_count.max(h_count).clamp(1, STEPWISE_SIZE_CAP);

    let mut pts = Vec::new();
    for i in 0..count {
        let frac = if count == 1 {
            0.0
        } else {
            i as f32 / (count - 1) as f32
        };
        let w = snap(sw.min_width, sw.max_width, step_w, frac);
        let h = snap(sw.min_height, sw.max_height, step_h, frac);
        pts.push((w, h));
    }
    pts.dedup();
    pts
}

fn snap(min: u32, max: u32, step: u32, frac: f32) -> u32 {
    let raw = min as f32 + frac * (max - min) as f32;
    let steps = ((raw - min as f32) / step as f32).round() as u32;
    (min + steps * step).min(max)
}

fn make_size(dev: &Device, fourcc: FourCC, width: u32, height: u32, stepwise: bool) -> SizeInfo {
    let mut intervals = Vec::new();
    if let Ok(ivals) = Capture::enum_frameintervals(dev, fourcc, width, height) {
        for iv in ivals {
            match iv.interval {
                FrameIntervalEnum::Discrete(f) => intervals.push((f.numerator, f.denominator)),
                FrameIntervalEnum::Stepwise(sw) => {
                    // Represent a continuous interval range by its fastest and
                    // slowest endpoints (smallest interval = highest FPS).
                    intervals.push((sw.min.numerator, sw.min.denominator));
                    intervals.push((sw.max.numerator, sw.max.denominator));
                }
            }
        }
    }
    // Highest FPS first.
    intervals.sort_by(|a, b| {
        interval_fps(b.0, b.1)
            .partial_cmp(&interval_fps(a.0, a.1))
            .unwrap()
    });
    intervals.dedup();
    SizeInfo {
        width,
        height,
        stepwise,
        intervals,
    }
}
