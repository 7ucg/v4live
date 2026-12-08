//! egui/eframe GUI (wgpu backend). Dropdowns for device/format/size/FPS,
//! live preview via a GPU texture, and an overlay showing measured end-to-end
//! latency and actual FPS. Hotplug changes re-enumerate automatically.

use std::time::Instant;

use eframe::egui;

use crate::capture::{Pipeline, StreamConfig};
use crate::enumerate::{self, DeviceInfo};
use crate::hotplug::HotplugWatcher;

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
}

impl App {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let devices = enumerate::enumerate();
        App {
            devices,
            sel_dev: 0,
            sel_fmt: 0,
            sel_size: 0,
            sel_fps: 0,
            pipeline: None,
            texture: None,
            tex_dims: (0, 0),
            hotplug: HotplugWatcher::start(),
            last_gen: 0,
            latency_ms: 0.0,
            display_fps: 0.0,
            last_present: None,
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
        self.clamp_selection();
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

    fn start(&mut self) {
        self.pipeline = None; // stop any running pipeline first
        if let Some(cfg) = self.build_config() {
            self.pipeline = Some(Pipeline::start(cfg));
            self.latency_ms = 0.0;
            self.display_fps = 0.0;
            self.last_present = None;
        }
    }

    fn stop(&mut self) {
        self.pipeline = None;
    }

    /// Pull the newest decoded frame (if any) and upload it to the GPU texture.
    fn pump_frame(&mut self, ctx: &egui::Context) {
        let Some(pipeline) = &self.pipeline else {
            return;
        };
        if let Some(frame) = pipeline.decoded_slot.try_take() {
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

            let dims = (frame.width, frame.height);
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [frame.width as usize, frame.height as usize],
                &frame.rgba,
            );
            match &mut self.texture {
                Some(tex) if self.tex_dims == dims => {
                    tex.set(image, egui::TextureOptions::LINEAR);
                }
                _ => {
                    self.texture =
                        Some(ctx.load_texture("preview", image, egui::TextureOptions::LINEAR));
                    self.tex_dims = dims;
                }
            }
        }
        // Keep polling/painting while streaming.
        ctx.request_repaint();
    }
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

        self.pump_frame(&ctx);

        self.top_bar(ui);
        self.side_info(ui);
        self.preview(ui);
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
                                ui.selectable_value(&mut self.sel_fps, i, txt);
                            }
                        }
                    });
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let running = self.pipeline.is_some();
                if ui
                    .add_enabled(!running, egui::Button::new("▶ Start"))
                    .clicked()
                {
                    self.start();
                }
                if ui
                    .add_enabled(running, egui::Button::new("■ Stop"))
                    .clicked()
                {
                    self.stop();
                }
                if ui.button("⟳ Refresh").clicked() {
                    self.refresh_devices();
                }
                ui.separator();
                if running {
                    let cap_fps = self
                        .pipeline
                        .as_ref()
                        .map(|p| p.status.lock().unwrap().capture_fps)
                        .unwrap_or(0.0);
                    ui.colored_label(
                        egui::Color32::LIGHT_GREEN,
                        format!(
                            "⏱ latency {:.1} ms   •   capture {:.1} fps   •   display {:.1} fps",
                            self.latency_ms, cap_fps, self.display_fps
                        ),
                    );
                } else {
                    ui.weak("stopped");
                }
            });
            ui.add_space(4.0);
        });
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
                            });
                    }
                    if let Some(err) = &s.error {
                        ui.separator();
                        ui.colored_label(egui::Color32::LIGHT_RED, err);
                    }
                } else {
                    ui.weak("Pick a device/format and press Start.");
                }
            });
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            let avail = ui.available_size();
            if let Some(tex) = &self.texture {
                let src = egui::vec2(self.tex_dims.0 as f32, self.tex_dims.1 as f32);
                if src.x > 0.0 && src.y > 0.0 {
                    let scale = (avail.x / src.x).min(avail.y / src.y);
                    let draw = src * scale;
                    let rect = egui::Rect::from_center_size(ui.max_rect().center(), draw);
                    ui.painter().image(
                        tex.id(),
                        rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                }
            } else {
                ui.centered_and_justified(|ui| {
                    ui.weak("No video. Select a device and press Start.");
                });
            }
        });
    }
}
