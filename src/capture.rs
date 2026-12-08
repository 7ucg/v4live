//! Capture + decode pipeline.
//!
//! Three stages, three threads: the V4L2 capture thread (MMAP streaming,
//! minimal buffer depth), the decode thread, and the GUI (elsewhere). Stages
//! hand off through single-slot `LatestSlot`s so only the newest frame ever
//! survives — old frames are dropped, never queued. The UI polls the decoded
//! slot without blocking.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use v4l::buffer::Type;
use v4l::io::traits::CaptureStream;
use v4l::video::Capture;
use v4l::{Device, Format, FourCC};

use crate::decode;
use crate::frame::{DecodedFrame, LatestSlot, RawFrame};
use crate::recorder::RecStats;

/// Recording tap: the capture thread forwards raw (JPEG) frames here while a
/// recording is active. Bounded so a slow disk drops frames instead of stalling
/// capture; drops are counted. Audio has its own channel in the writer. `stride`
/// records only every Nth frame (fps limit for a playable file).
struct RecSink {
    tx: SyncSender<Vec<u8>>,
    stats: Arc<RecStats>,
    stride: u32,
    count: AtomicU64,
}

/// Minimal MMAP buffer depth. Low depth = low latency; 3 is a good floor that
/// stays reliable across UVC drivers (some stall at 2) while holding one fewer
/// frame of latency than 4.
const BUFFER_COUNT: u32 = 3;

#[derive(Clone)]
pub struct StreamConfig {
    pub path: PathBuf,
    pub fourcc: [u8; 4],
    pub width: u32,
    pub height: u32,
    /// Frame interval (numerator, denominator) seconds-per-frame.
    pub interval: (u32, u32),
}

#[derive(Clone, Default)]
pub struct ActualFormat {
    pub fourcc: [u8; 4],
    pub width: u32,
    pub height: u32,
    pub fps: f32,
}

#[derive(Default)]
pub struct Status {
    pub actual: Option<ActualFormat>,
    pub error: Option<String>,
    /// Frames per second actually dequeued from the device (EWMA).
    pub capture_fps: f32,
    /// EWMA size of one captured frame, in KiB (MJPEG frames vary with content).
    pub frame_kb: f32,
    /// EWMA capture bitrate in megabits/s — compare against the USB link speed
    /// (e.g. 5000 for USB3) to tell a bandwidth limit from an encoder limit.
    pub bitrate_mbps: f32,
    pub captured_frames: u64,
    pub decoded_frames: u64,
    /// Frames the decoder could not decode (e.g. a truncated MJPEG from a
    /// bandwidth-starved USB link). The last good frame stays on screen.
    pub dropped_frames: u64,
}

pub struct Pipeline {
    stop: Arc<AtomicBool>,
    capture_thread: Option<JoinHandle<()>>,
    decode_threads: Vec<JoinHandle<()>>,
    raw_slot: Arc<LatestSlot<RawFrame>>,
    pub decoded_slot: Arc<LatestSlot<DecodedFrame>>,
    pub status: Arc<Mutex<Status>>,
    rec: Arc<Mutex<Option<RecSink>>>,
    /// When set, decode workers idle (preview frozen) to save CPU. Capture and
    /// recording are unaffected — they use the raw frames.
    paused: Arc<AtomicBool>,
}

impl Pipeline {
    pub fn start(cfg: StreamConfig) -> Pipeline {
        let stop = Arc::new(AtomicBool::new(false));
        let raw_slot = LatestSlot::<RawFrame>::new();
        let decoded_slot = LatestSlot::<DecodedFrame>::new();
        let status = Arc::new(Mutex::new(Status::default()));
        let rec: Arc<Mutex<Option<RecSink>>> = Arc::new(Mutex::new(None));
        let paused = Arc::new(AtomicBool::new(false));
        // Newest sequence published to the decoded slot, so a slower out-of-order
        // worker result is discarded instead of replacing a fresher frame.
        let published = Arc::new(AtomicU64::new(0));

        let capture_thread = {
            let (stop, raw_slot, status, rec) =
                (stop.clone(), raw_slot.clone(), status.clone(), rec.clone());
            std::thread::Builder::new()
                .name("capture".into())
                .spawn(move || capture_loop(cfg, stop, raw_slot, status, rec))
                .expect("spawn capture thread")
        };

        // One decode worker per core (bounded) — MJPEG frames are independent,
        // so parallel decode scales throughput for high-res/high-fps streams.
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 4);
        let mut decode_threads = Vec::with_capacity(workers);
        for i in 0..workers {
            let (stop, raw_slot, decoded_slot, status, published, paused) = (
                stop.clone(),
                raw_slot.clone(),
                decoded_slot.clone(),
                status.clone(),
                published.clone(),
                paused.clone(),
            );
            decode_threads.push(
                std::thread::Builder::new()
                    .name(format!("decode{i}"))
                    .spawn(move || {
                        decode_worker(stop, raw_slot, decoded_slot, status, published, paused)
                    })
                    .expect("spawn decode thread"),
            );
        }

        Pipeline {
            stop,
            capture_thread: Some(capture_thread),
            decode_threads,
            raw_slot,
            decoded_slot,
            status,
            rec,
            paused,
        }
    }

    /// Pause/resume preview decoding (capture + recording keep running).
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// Install the recording tap: the capture thread forwards every `stride`-th
    /// JPEG frame to `tx` until detached. The writer thread and channels are
    /// owned by the caller (UI), which also wires in the audio tap.
    pub fn attach_recorder(&self, tx: SyncSender<Vec<u8>>, stats: Arc<RecStats>, stride: u32) {
        *self.rec.lock().unwrap() = Some(RecSink {
            tx,
            stats,
            stride: stride.max(1),
            count: AtomicU64::new(0),
        });
    }

    /// Remove the tap; dropping the sender lets the writer flush and close once
    /// the audio sender is also gone.
    pub fn detach_recorder(&self) {
        *self.rec.lock().unwrap() = None;
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // Signal stop, wake any blocked slot waiter, join both threads cleanly.
        self.stop.store(true, Ordering::SeqCst);
        self.raw_slot.close();
        self.decoded_slot.close();
        if let Some(t) = self.capture_thread.take() {
            let _ = t.join();
        }
        for t in self.decode_threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn capture_loop(
    cfg: StreamConfig,
    stop: Arc<AtomicBool>,
    raw_slot: Arc<LatestSlot<RawFrame>>,
    status: Arc<Mutex<Status>>,
    rec: Arc<Mutex<Option<RecSink>>>,
) {
    let dev = match Device::with_path(&cfg.path) {
        Ok(d) => d,
        Err(e) => return fail(&status, format!("open {}: {e}", cfg.path.display())),
    };

    // Negotiate format, then read back what the driver actually accepted.
    let want = Format::new(cfg.width, cfg.height, FourCC::new(&cfg.fourcc));
    let actual_fmt = match Capture::set_format(&dev, &want) {
        Ok(f) => f,
        Err(e) => return fail(&status, format!("set_format: {e}")),
    };

    // Request the frame interval (FPS); ignore if the driver rejects it.
    let mut fps = 0.0;
    if cfg.interval.0 > 0 {
        let params = v4l::video::capture::Parameters::new(v4l::Fraction::new(
            cfg.interval.0,
            cfg.interval.1,
        ));
        if let Ok(applied) = Capture::set_params(&dev, &params) {
            let iv = applied.interval;
            if iv.numerator > 0 {
                fps = iv.denominator as f32 / iv.numerator as f32;
            }
        }
    }

    {
        let mut s = status.lock().unwrap();
        s.actual = Some(ActualFormat {
            fourcc: actual_fmt.fourcc.repr,
            width: actual_fmt.width,
            height: actual_fmt.height,
            fps,
        });
    }

    let mut stream =
        match v4l::io::mmap::Stream::with_buffers(&dev, Type::VideoCapture, BUFFER_COUNT) {
            Ok(s) => s,
            Err(e) => return fail(&status, format!("mmap stream: {e}")),
        };
    // Bounded wait so the stop flag is observed promptly on shutdown.
    // Note: do NOT call stream.start() here — CaptureStream::next() enqueues
    // all buffers and issues STREAMON on its first call. Starting manually
    // beforehand does STREAMON with no queued buffers -> EINVAL.
    stream.set_timeout(Duration::from_millis(300));

    let fourcc = actual_fmt.fourcc.repr;
    let width = actual_fmt.width;
    let height = actual_fmt.height;
    let mut last = Instant::now();
    let mut seq: u64 = 0;

    while !stop.load(Ordering::SeqCst) {
        match CaptureStream::next(&mut stream) {
            Ok((data, meta)) => {
                let now = Instant::now();
                let used = (meta.bytesused as usize).min(data.len());
                seq += 1;
                let bytes = data[..used].to_vec();

                // Recording tap (JPEG copy); keep every stride-th frame, drop on
                // back-pressure, never stall.
                if let Some(sink) = rec.lock().unwrap().as_ref() {
                    let n = sink.count.fetch_add(1, Ordering::Relaxed);
                    if n % sink.stride as u64 == 0 {
                        match sink.tx.try_send(bytes.clone()) {
                            Ok(()) => {}
                            Err(TrySendError::Full(_)) => {
                                sink.stats.dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(TrySendError::Disconnected(_)) => {}
                        }
                    }
                }

                let frame = RawFrame {
                    data: bytes,
                    fourcc,
                    width,
                    height,
                    captured: now,
                    seq,
                };
                raw_slot.put(frame); // latest-frame-wins

                let dt = now.duration_since(last).as_secs_f32();
                last = now;
                let mut s = status.lock().unwrap();
                s.captured_frames += 1;
                let kb = used as f32 / 1024.0;
                s.frame_kb = if s.frame_kb == 0.0 {
                    kb
                } else {
                    s.frame_kb * 0.9 + kb * 0.1
                };
                if dt > 0.0 {
                    let inst = 1.0 / dt;
                    s.capture_fps = if s.capture_fps == 0.0 {
                        inst
                    } else {
                        s.capture_fps * 0.9 + inst * 0.1
                    };
                    let mbps = used as f32 * 8.0 / dt / 1_000_000.0;
                    s.bitrate_mbps = if s.bitrate_mbps == 0.0 {
                        mbps
                    } else {
                        s.bitrate_mbps * 0.9 + mbps * 0.1
                    };
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(e) => {
                fail(&status, format!("capture: {e}"));
                break;
            }
        }
    }
    // Stream's Drop stops streaming and unmaps buffers.
}

fn decode_worker(
    stop: Arc<AtomicBool>,
    raw_slot: Arc<LatestSlot<RawFrame>>,
    decoded_slot: Arc<LatestSlot<DecodedFrame>>,
    status: Arc<Mutex<Status>>,
    published: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        // Preview frozen: idle without decoding (capture/recording unaffected).
        if paused.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        let Some(raw) = raw_slot.take_blocking(Duration::from_millis(200)) else {
            continue;
        };
        match decode::decode(raw) {
            Ok(frame) => {
                // Publish only if this is the newest frame decoded so far,
                // so a slower worker's older frame never overwrites a fresher
                // one. fetch_max returns the previous value.
                let prev = published.fetch_max(frame.seq, Ordering::SeqCst);
                if frame.seq > prev {
                    decoded_slot.put(frame);
                    status.lock().unwrap().decoded_frames += 1;
                } else {
                    // Decoded correctly but already stale — count as dropped.
                    status.lock().unwrap().dropped_frames += 1;
                }
            }
            Err(_) => {
                // A single bad frame is not fatal: count it and keep the last
                // good frame on screen rather than flashing an error.
                status.lock().unwrap().dropped_frames += 1;
            }
        }
    }
}

fn fail(status: &Arc<Mutex<Status>>, msg: String) {
    log::error!("{msg}");
    status.lock().unwrap().error = Some(msg);
}
