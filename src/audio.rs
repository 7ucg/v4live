//! Optional audio monitor.
//!
//! An HDMI capture card carries the embedded audio on a *separate* USB-audio
//! (ALSA) device, not through V4L2. This grabs that input and plays it to the
//! default output with low latency: a latest-wins ring buffer (drop oldest on
//! overflow) keeps the delay small, matching the viewer's zero-latency rule.
//!
//! Rate and channel conversion are nearest-neighbour — fine for live
//! monitoring, not for mastering.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat};

use crate::recorder::{AudioSpec, RecMsg};

/// Shared playback gain (linear), read by the output callback each buffer and
/// written live by the UI slider. Survives monitor restarts.
#[derive(Clone)]
pub struct Volume(Arc<AtomicU32>);

impl Volume {
    pub fn new(v: f32) -> Self {
        Self(Arc::new(AtomicU32::new(v.to_bits())))
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    pub fn set(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
}

/// Shared input peak level (0..1), written by the active input callback
/// (monitor or recorder) and read by the UI meter. Survives restarts.
#[derive(Clone, Default)]
pub struct Level(Arc<AtomicU32>);

impl Level {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    pub fn set(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
}

/// Peak absolute amplitude of a sample buffer, as f32 in 0..1.
fn peak<T>(data: &[T]) -> f32
where
    T: Sample,
    f32: FromSample<T>,
{
    let mut pk = 0.0f32;
    for &s in data {
        let v = f32::from_sample(s).abs();
        if v > pk {
            pk = v;
        }
    }
    pk
}

/// Names of the available audio input devices (for the UI dropdown).
pub fn input_devices() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

/// Index into `input_devices()` of the capture card's own audio input, if we
/// can spot it by name — an HDMI card's embedded audio shows up as a USB-audio
/// device. Falls back to None (caller keeps the default) when nothing matches.
pub fn preferred_input(devices: &[String]) -> Option<usize> {
    // Names for these HDMI cards' audio input, most specific first. We avoid
    // bare "usb"/"audio"/"usb audio" so we never grab an unrelated USB headset
    // or mic — the card is matched by its own name or its "USB … Video" label.
    const HINTS: [&str; 4] = ["guermok", "macrosilicon", "video_1", "usb video"];
    for hint in HINTS {
        if let Some(i) = devices
            .iter()
            .position(|n| n.to_ascii_lowercase().contains(hint))
        {
            return Some(i);
        }
    }
    None
}

fn err_cb(e: cpal::StreamError) {
    log::error!("audio stream: {e}");
}

/// Map one input frame (`in_ch` samples) to `out_ch` samples and push them to
/// the ring, dropping the oldest samples past `cap` so latency stays bounded.
fn push_frame<T>(ring: &mut VecDeque<f32>, frame: &[T], in_ch: usize, out_ch: usize, cap: usize)
where
    T: Sample,
    f32: FromSample<T>,
{
    for o in 0..out_ch {
        let v = if in_ch == out_ch {
            f32::from_sample(frame[o])
        } else if in_ch == 1 {
            f32::from_sample(frame[0])
        } else if out_ch == 1 {
            (f32::from_sample(frame[0]) + f32::from_sample(frame[1])) * 0.5
        } else if o < in_ch {
            f32::from_sample(frame[o])
        } else {
            0.0
        };
        if ring.len() >= cap {
            ring.pop_front();
        }
        ring.push_back(v);
    }
}

/// A running audio monitor. Dropping it stops both streams.
pub struct AudioMonitor {
    _in_stream: cpal::Stream,
    _out_stream: cpal::Stream,
}

impl AudioMonitor {
    /// Start monitoring the given input device (by name; `None` = default) to
    /// the default output, scaled by the shared `volume`.
    pub fn start(
        device_name: Option<&str>,
        volume: &Volume,
        level: &Level,
    ) -> Result<AudioMonitor, String> {
        let host = cpal::default_host();
        let input = match device_name {
            Some(name) => host
                .input_devices()
                .map_err(|e| e.to_string())?
                .find(|d| d.name().map(|n| n == name).unwrap_or(false))
                .ok_or_else(|| format!("input device '{name}' not found"))?,
            None => host
                .default_input_device()
                .ok_or("no default input device")?,
        };
        let output = host
            .default_output_device()
            .ok_or("no default output device")?;

        let in_cfg = input.default_input_config().map_err(|e| e.to_string())?;
        let out_cfg = output.default_output_config().map_err(|e| e.to_string())?;

        let in_rate = in_cfg.sample_rate().0 as f64;
        let out_rate = out_cfg.sample_rate().0 as f64;
        let in_ch = in_cfg.channels() as usize;
        let out_ch = out_cfg.channels() as usize;
        if in_ch == 0 || out_ch == 0 {
            return Err("device reports zero channels".into());
        }

        // Ready-to-play f32, interleaved at the output rate/channels. ~200 ms.
        let cap = (out_rate as usize * out_ch / 5).max(out_ch);
        let ring = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(cap)));

        // Input: resample (nearest) + channel-map into the ring.
        let ratio = in_rate / out_rate; // input frames consumed per output frame
        let ring_in = ring.clone();
        let lvl = level.clone();
        let in_stream = {
            let cfg = in_cfg.config();
            macro_rules! build_in {
                ($t:ty) => {{
                    let mut pos = 0.0f64;
                    input.build_input_stream(
                        &cfg,
                        move |data: &[$t], _: &_| {
                            let frames = data.len() / in_ch;
                            if frames == 0 {
                                return;
                            }
                            lvl.set(peak(data));
                            let mut ring = ring_in.lock().unwrap();
                            while (pos as usize) < frames {
                                let base = (pos as usize) * in_ch;
                                push_frame::<$t>(
                                    &mut ring,
                                    &data[base..base + in_ch],
                                    in_ch,
                                    out_ch,
                                    cap,
                                );
                                pos += ratio;
                            }
                            pos -= frames as f64;
                        },
                        err_cb,
                        None,
                    )
                }};
            }
            match in_cfg.sample_format() {
                SampleFormat::F32 => build_in!(f32),
                SampleFormat::I16 => build_in!(i16),
                SampleFormat::U16 => build_in!(u16),
                other => return Err(format!("unsupported input sample format {other:?}")),
            }
            .map_err(|e| e.to_string())?
        };

        // Output: drain the ring, scale by gain; silence on underrun.
        let ring_out = ring.clone();
        let vol = volume.clone();
        let out_stream = {
            let cfg = out_cfg.config();
            macro_rules! build_out {
                ($t:ty) => {{
                    output.build_output_stream(
                        &cfg,
                        move |data: &mut [$t], _: &_| {
                            let g = vol.get();
                            let mut ring = ring_out.lock().unwrap();
                            for s in data.iter_mut() {
                                *s = <$t>::from_sample(ring.pop_front().unwrap_or(0.0) * g);
                            }
                        },
                        err_cb,
                        None,
                    )
                }};
            }
            match out_cfg.sample_format() {
                SampleFormat::F32 => build_out!(f32),
                SampleFormat::I16 => build_out!(i16),
                SampleFormat::U16 => build_out!(u16),
                other => return Err(format!("unsupported output sample format {other:?}")),
            }
            .map_err(|e| e.to_string())?
        };

        in_stream.play().map_err(|e| e.to_string())?;
        out_stream.play().map_err(|e| e.to_string())?;
        Ok(AudioMonitor {
            _in_stream: in_stream,
            _out_stream: out_stream,
        })
    }
}

/// Open an input capture stream that forwards 16-bit PCM to the recorder
/// channel, and report its format. The returned stream must be kept alive for
/// the recording; dropping it stops the tap. Runs independently of the live
/// monitor (a second capture of the same ALSA device may fail if the driver is
/// exclusive — then the caller records video only).
pub fn start_record(
    device_name: Option<&str>,
    tx: SyncSender<RecMsg>,
    level: &Level,
) -> Result<(cpal::Stream, AudioSpec), String> {
    let host = cpal::default_host();
    let input = match device_name {
        Some(name) => host
            .input_devices()
            .map_err(|e| e.to_string())?
            .find(|d| d.name().map(|n| n == name).unwrap_or(false))
            .ok_or_else(|| format!("input device '{name}' not found"))?,
        None => host
            .default_input_device()
            .ok_or("no default input device")?,
    };
    let cfg = input.default_input_config().map_err(|e| e.to_string())?;
    let spec = AudioSpec {
        channels: cfg.channels(),
        sample_rate: cfg.sample_rate().0,
    };
    let config = cfg.config();

    let lvl = level.clone();
    macro_rules! build {
        ($t:ty) => {{
            input.build_input_stream(
                &config,
                move |data: &[$t], _: &_| {
                    lvl.set(peak(data));
                    let mut buf = Vec::with_capacity(data.len());
                    for &s in data {
                        buf.push(i16::from_sample(s));
                    }
                    // Drop on back-pressure (brief audio gap) rather than block.
                    let _ = tx.try_send(RecMsg::Audio(buf));
                },
                err_cb,
                None,
            )
        }};
    }
    let stream = match cfg.sample_format() {
        SampleFormat::F32 => build!(f32),
        SampleFormat::I16 => build!(i16),
        SampleFormat::U16 => build!(u16),
        other => return Err(format!("unsupported input sample format {other:?}")),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok((stream, spec))
}
