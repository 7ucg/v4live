//! Source auto-detect.
//!
//! These UVC cards don't expose the incoming HDMI timing (no
//! `VIDIOC_*_DV_TIMINGS` — they report as a plain camera and scale internally),
//! so we can't read "what the console sends" directly. Instead we *measure*:
//! briefly run a few candidate MJPEG modes and record the real capture rate
//! each sustains. The highest rate a light resolution holds ≈ the source
//! refresh; then we pick the largest resolution that still sustains that rate.

use std::time::{Duration, Instant};

use crate::capture::{Pipeline, StreamConfig};
use crate::enumerate::{interval_fps, DeviceInfo};

/// Result of a detection run: selection indices into the device's format list,
/// plus what we measured (for the UI).
#[derive(Clone)]
pub struct Detected {
    pub fmt_idx: usize,
    pub size_idx: usize,
    pub fps_idx: usize,
    pub source_fps: f32,
    pub measured_fps: f32,
    pub width: u32,
    pub height: u32,
}

const SETTLE: Duration = Duration::from_millis(500);
const WINDOW: Duration = Duration::from_millis(700);

/// Measure the real capture rate (frames actually dequeued) for one config.
/// The pipeline is dropped before returning, releasing the device for the next
/// probe.
fn measure(cfg: &StreamConfig) -> f32 {
    let pipe = Pipeline::start(cfg.clone());
    std::thread::sleep(SETTLE); // let the stream ramp up
    let start = pipe.status.lock().unwrap().captured_frames;
    let t = Instant::now();
    std::thread::sleep(WINDOW);
    let end = pipe.status.lock().unwrap().captured_frames;
    let secs = t.elapsed().as_secs_f32();
    if secs > 0.0 {
        end.saturating_sub(start) as f32 / secs
    } else {
        0.0
    }
}

/// Round a noisy measured rate to the nearest common refresh.
fn snap_fps(m: f32) -> f32 {
    const COMMON: [f32; 7] = [30.0, 50.0, 60.0, 100.0, 120.0, 144.0, 240.0];
    *COMMON
        .iter()
        .min_by(|a, b| (**a - m).abs().total_cmp(&(**b - m).abs()))
        .unwrap()
}

/// Detect the best mode for the currently attached source on `dev`.
/// `prefer_fps` caps the resolution at 1080p (competitive, lowest latency);
/// otherwise up to 4K is allowed. Returns None if the device has no usable
/// MJPEG sizes.
pub fn detect(dev: &DeviceInfo, prefer_fps: bool) -> Option<Detected> {
    let fmt_idx =
        dev.formats
            .iter()
            .position(|f| &f.fourcc == b"MJPG")
            .or(if dev.formats.is_empty() {
                None
            } else {
                Some(0)
            })?;
    let fmt = &dev.formats[fmt_idx];
    if fmt.sizes.is_empty() {
        return None;
    }

    let size_pos = |w: u32, h: u32| fmt.sizes.iter().position(|s| s.width == w && s.height == h);
    let fps_at = |si: usize, ii: usize| {
        let iv = fmt.sizes[si].intervals[ii];
        interval_fps(iv.0, iv.1)
    };
    let max_fps_idx = |si: usize| -> usize {
        (0..fmt.sizes[si].intervals.len())
            .max_by(|&a, &b| fps_at(si, a).total_cmp(&fps_at(si, b)))
            .unwrap_or(0)
    };
    // Lowest interval still >= target (don't over-ask); else the max-fps one.
    let idx_at_least = |si: usize, target: f32| -> usize {
        (0..fmt.sizes[si].intervals.len())
            .filter(|&i| fps_at(si, i) >= target - 1.0)
            .min_by(|&a, &b| fps_at(si, a).total_cmp(&fps_at(si, b)))
            .unwrap_or_else(|| max_fps_idx(si))
    };
    let offers = |si: usize, target: f32| {
        (0..fmt.sizes[si].intervals.len()).any(|i| fps_at(si, i) >= target - 1.0)
    };
    let cfg = |si: usize, ii: usize| StreamConfig {
        path: dev.path.clone(),
        fourcc: fmt.fourcc,
        width: fmt.sizes[si].width,
        height: fmt.sizes[si].height,
        interval: fmt.sizes[si].intervals[ii],
    };
    let detected = |si: usize, ii: usize, source_fps: f32, measured: f32| Detected {
        fmt_idx,
        size_idx: si,
        fps_idx: ii,
        source_fps,
        measured_fps: measured,
        width: fmt.sizes[si].width,
        height: fmt.sizes[si].height,
    };

    // 1) Source refresh: probe a light resolution at its max fps. At 720/1080p
    //    the card's encoder rarely limits, so the real rate ≈ the source.
    let light = size_pos(1280, 720).or_else(|| size_pos(1920, 1080))?;
    let light_ii = max_fps_idx(light);
    let src_raw = measure(&cfg(light, light_ii));
    let source_fps = snap_fps(src_raw);

    // 2) Largest resolution (preference order) that still holds the source rate.
    let mut candidates = vec![(3840, 2160), (2560, 1440), (1920, 1080), (1280, 720)];
    if prefer_fps {
        candidates.retain(|(w, _)| *w <= 1920);
    }

    let mut best_measured: Option<Detected> = None;
    for (w, h) in candidates {
        let Some(si) = size_pos(w, h) else { continue };
        if !offers(si, source_fps) {
            continue; // this resolution can't even offer the source rate
        }
        let ii = idx_at_least(si, source_fps);
        let m = measure(&cfg(si, ii));
        let det = detected(si, ii, source_fps, m);
        if m >= 0.9 * source_fps {
            return Some(det); // largest resolution that sustains the source rate
        }
        if best_measured.as_ref().is_none_or(|b| m > b.measured_fps) {
            best_measured = Some(det);
        }
    }

    // Nothing sustained the full rate — take whatever measured best, else the
    // light probe mode.
    best_measured.or_else(|| Some(detected(light, light_ii, source_fps, src_raw)))
}

#[cfg(test)]
mod tests {
    use super::snap_fps;

    #[test]
    fn snaps_measured_rate_to_common_refresh() {
        assert_eq!(snap_fps(44.4), 50.0); // noisy mid value -> nearest
        assert_eq!(snap_fps(58.2), 60.0);
        assert_eq!(snap_fps(118.0), 120.0);
        assert_eq!(snap_fps(232.0), 240.0);
        assert_eq!(snap_fps(141.0), 144.0);
    }
}
