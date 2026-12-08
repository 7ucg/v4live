//! v4live — zero-latency live viewer for USB UVC/V4L2 capture cards.

mod audio;
mod autodetect;
mod capture;
mod decode;
mod enumerate;
mod frame;
mod hotplug;
mod recorder;
mod ui;
mod update;

use eframe::egui;

fn main() -> eframe::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // Headless self-check: dump enumeration (compare with `v4l2-ctl
    // --list-formats-ext`) and exit, without opening a window.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--list" || a == "-l") {
        print_enumeration();
        return Ok(());
    }
    if let Some(i) = args.iter().position(|a| a == "--probe") {
        let rest: Vec<String> = args[i + 1..]
            .iter()
            .take_while(|a| !a.starts_with('-'))
            .cloned()
            .collect();
        // Args after --probe: optional /dev path, 4-char fourcc, and WxH size.
        let dev = rest.iter().find(|a| a.contains('/')).cloned();
        let fourcc = rest
            .iter()
            .find(|a| a.len() == 4 && !a.contains('/'))
            .cloned();
        let size = rest.iter().find_map(|a| {
            let (w, h) = a.split_once('x')?;
            Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
        });
        probe(dev, fourcc, size);
        return Ok(());
    }

    // Present without vsync for lowest latency and an uncapped present rate
    // (uses high-refresh monitors instead of locking to 60).
    let mut wgpu_options = eframe::egui_wgpu::WgpuConfiguration::default();
    wgpu_options.surface.present_mode = eframe::wgpu::PresentMode::AutoNoVsync;

    // Only the wgpu backend is enabled, so Renderer::default() selects it.
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 400.0])
            .with_title("v4live — V4L2 live capture"),
        wgpu_options,
        ..Default::default()
    };

    eframe::run_native(
        "v4live",
        options,
        Box::new(|cc| Ok(Box::new(ui::App::new(cc)))),
    )
}

/// Headless end-to-end probe: run the real capture+decode pipeline for ~3s on
/// one device and report negotiated format, decoded frames, measured latency
/// and FPS. Proves the hardware path without opening a window.
fn probe(dev_filter: Option<String>, fourcc: Option<String>, want_size: Option<(u32, u32)>) {
    use std::time::{Duration, Instant};

    let devices = enumerate::enumerate();
    let dev = devices
        .iter()
        .filter(|d| !d.formats.is_empty())
        .find(|d| match &dev_filter {
            Some(p) => d.path.to_string_lossy() == *p,
            None => true,
        });
    let Some(dev) = dev else {
        println!("No usable capture device found.");
        return;
    };

    // Explicit fourcc wins; otherwise prefer MJPEG (highest res/fps), then the
    // uncompressed formats.
    const PREF: [&[u8; 4]; 5] = [b"MJPG", b"YUYV", b"NV12", b"BGR3", b"RGB3"];
    let fmt = if let Some(want) = &fourcc {
        dev.formats.iter().find(|f| f.fourcc_str() == *want)
    } else {
        PREF.iter()
            .find_map(|want| dev.formats.iter().find(|f| f.fourcc == **want))
            .or_else(|| dev.formats.first())
    };
    let Some(fmt) = fmt else {
        println!("Device has no supported format.");
        return;
    };
    // Pick the requested size if given, else the highest-resolution one.
    let size = match want_size {
        Some((w, h)) => fmt
            .sizes
            .iter()
            .find(|s| s.width == w && s.height == h)
            .unwrap_or_else(|| panic!("size {w}x{h} not offered for this format")),
        None => fmt
            .sizes
            .iter()
            .max_by_key(|s| s.width * s.height)
            .expect("format has a size"),
    };
    let interval = size.intervals.first().copied().unwrap_or((1, 30));

    println!(
        "Probing {} [{}] {}x{} @ {:.1} fps ...",
        dev.path.display(),
        fmt.fourcc_str(),
        size.width,
        size.height,
        enumerate::interval_fps(interval.0, interval.1),
    );

    let cfg = capture::StreamConfig {
        path: dev.path.clone(),
        fourcc: fmt.fourcc,
        width: size.width,
        height: size.height,
        interval,
    };
    let pipe = capture::Pipeline::start(cfg);

    let start = Instant::now();
    let mut decoded = 0u64;
    let mut lat_sum = 0.0f32;
    let mut lat_max = 0.0f32;
    while start.elapsed() < Duration::from_secs(3) {
        if let Some(frame) = pipe.decoded_slot.try_take() {
            let lat = Instant::now().duration_since(frame.captured).as_secs_f32() * 1000.0;
            lat_sum += lat;
            lat_max = lat_max.max(lat);
            decoded += 1;
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let secs = start.elapsed().as_secs_f32();
    let s = pipe.status.lock().unwrap();
    if let Some(a) = &s.actual {
        println!(
            "Negotiated: [{}] {}x{} (req {:.1} fps)",
            String::from_utf8_lossy(&a.fourcc),
            a.width,
            a.height,
            a.fps
        );
    }
    if let Some(err) = &s.error {
        println!("Error: {err}");
    }
    println!(
        "Captured {} / decoded {} frames in {:.1}s -> capture {:.1} fps, display {:.1} fps",
        s.captured_frames,
        decoded,
        secs,
        s.captured_frames as f32 / secs,
        decoded as f32 / secs,
    );
    if decoded > 0 {
        println!(
            "Latency capture->decode: avg {:.1} ms, max {:.1} ms",
            lat_sum / decoded as f32,
            lat_max
        );
    }
}

fn print_enumeration() {
    let devices = enumerate::enumerate();
    if devices.is_empty() {
        println!("No V4L2 video devices found.");
        return;
    }
    for d in &devices {
        println!("\n{}", d.path.display());
        println!("  Card   : {}", d.card);
        println!("  Driver : {}", d.driver);
        println!("  Bus    : {}", d.bus);
        if d.formats.is_empty() {
            println!("  (no capture formats)");
        }
        for f in &d.formats {
            println!("  [{}] {}", f.fourcc_str(), f.description);
            for s in &f.sizes {
                let fps: Vec<String> = s
                    .intervals
                    .iter()
                    .map(|(n, den)| format!("{:.3}", enumerate::interval_fps(*n, *den)))
                    .collect();
                println!(
                    "      {}x{}{}  fps: {}",
                    s.width,
                    s.height,
                    if s.stepwise { " (stepwise)" } else { "" },
                    fps.join(", ")
                );
            }
        }
    }
}
