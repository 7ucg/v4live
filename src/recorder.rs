//! Recording: mux the card's MJPEG frames (and optionally its audio) into an
//! AVI, copy-only for video (the frames are already JPEG) and 16-bit PCM for
//! audio — no re-encode, no ffmpeg. Playable in VLC, mpv and most players.
//!
//! The writer runs on its own thread fed by TWO channels: a bounded video
//! channel (drops on back-pressure so capture never stalls) and a separate
//! unbounded audio channel (never dropped, so the PCM track stays click-free
//! even while the video path is saturated). The writer drains all pending audio
//! between video frames, so the two interleave roughly in time order.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Mutex;
use std::time::Duration;

/// PCM audio format of the recorded track.
#[derive(Clone, Copy)]
pub struct AudioSpec {
    pub channels: u16,
    pub sample_rate: u32,
}

/// Shared recording stats (capture thread + writer thread + UI).
#[derive(Default)]
pub struct RecStats {
    /// Video frames written.
    pub frames: AtomicU64,
    /// Video frames dropped on back-pressure.
    pub dropped: AtomicU64,
    /// Total bytes written (video + audio payload).
    pub bytes: AtomicU64,
    pub done: AtomicBool,
    pub error: Mutex<Option<String>>,
}

/// Byte offsets of the placeholder sizes patched in `finish()`.
struct Patches {
    riff: u64,
    movi_size: u64,
    avih_total: u64,
    vid_len: u64,
    aud_len: Option<u64>,
}

struct Idx {
    ckid: [u8; 4],
    flags: u32,
    offset: u32,
    len: u32,
}

/// Little helper to assemble the header and remember patch offsets.
struct Buf {
    b: Vec<u8>,
}
impl Buf {
    fn tag(&mut self, t: &[u8; 4]) {
        self.b.extend_from_slice(t);
    }
    fn u32(&mut self, v: u32) {
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn u16(&mut self, v: u16) {
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn at(&self) -> u64 {
        self.b.len() as u64
    }
}

fn build_header(width: u32, height: u32, fps: f32, audio: Option<AudioSpec>) -> (Vec<u8>, Patches) {
    let micros = if fps > 0.0 {
        (1_000_000.0 / fps).round() as u32
    } else {
        16_666
    };
    let rate = (fps * 1000.0).round() as u32;
    let size_image = width.saturating_mul(height).saturating_mul(3);
    let streams = if audio.is_some() { 2 } else { 1 };
    // hdrl LIST size: "hdrl" + avih chunk + video strl chunk [+ audio strl chunk]
    let hdrl_size = 4 + 64 + 124 + if audio.is_some() { 102 } else { 0 };

    let mut w = Buf { b: Vec::new() };
    w.tag(b"RIFF");
    let riff = w.at();
    w.u32(0);
    w.tag(b"AVI ");

    w.tag(b"LIST");
    w.u32(hdrl_size);
    w.tag(b"hdrl");

    // avih
    w.tag(b"avih");
    w.u32(56);
    w.u32(micros);
    w.u32(0); // max bytes/sec
    w.u32(0); // padding
    w.u32(0x10); // AVIF_HASINDEX
    let avih_total = w.at();
    w.u32(0); // total frames (patched)
    w.u32(0); // initial frames
    w.u32(streams);
    w.u32(0); // suggested buffer
    w.u32(width);
    w.u32(height);
    w.b.extend_from_slice(&[0u8; 16]);

    // Video strl
    w.tag(b"LIST");
    w.u32(116);
    w.tag(b"strl");
    w.tag(b"strh");
    w.u32(56);
    w.tag(b"vids");
    w.tag(b"MJPG");
    w.u32(0); // flags
    w.u32(0); // priority/language
    w.u32(0); // initial frames
    w.u32(1000); // scale
    w.u32(rate); // rate
    w.u32(0); // start
    let vid_len = w.at();
    w.u32(0); // length (patched)
    w.u32(0); // suggested buffer
    w.u32(0xFFFF_FFFF); // quality
    w.u32(0); // sample size
    w.u16(0);
    w.u16(0);
    w.u16(width as u16);
    w.u16(height as u16);
    w.tag(b"strf");
    w.u32(40);
    w.u32(40); // biSize
    w.u32(width);
    w.u32(height);
    w.u16(1); // planes
    w.u16(24); // bit count
    w.tag(b"MJPG");
    w.u32(size_image);
    w.u32(0);
    w.u32(0);
    w.u32(0);
    w.u32(0);

    // Audio strl (optional)
    let mut aud_len = None;
    if let Some(a) = audio {
        let block = a.channels as u32 * 2; // 16-bit PCM
        w.tag(b"LIST");
        w.u32(94);
        w.tag(b"strl");
        w.tag(b"strh");
        w.u32(56);
        w.tag(b"auds");
        w.u32(0); // handler
        w.u32(0); // flags
        w.u32(0); // priority/language
        w.u32(0); // initial frames
        w.u32(1); // scale
        w.u32(a.sample_rate); // rate
        w.u32(0); // start
        aud_len = Some(w.at());
        w.u32(0); // length in blocks (patched)
        w.u32(0); // suggested buffer
        w.u32(0); // quality
        w.u32(block); // sample size = block align
        w.u16(0);
        w.u16(0);
        w.u16(0);
        w.u16(0);
        // strf = WAVEFORMATEX (PCM, 18 bytes)
        w.tag(b"strf");
        w.u32(18);
        w.u16(1); // wFormatTag = PCM
        w.u16(a.channels);
        w.u32(a.sample_rate);
        w.u32(a.sample_rate * block); // avg bytes/sec
        w.u16(block as u16); // block align
        w.u16(16); // bits per sample
        w.u16(0); // cbSize
    }

    // movi list
    w.tag(b"LIST");
    let movi_size = w.at();
    w.u32(0); // movi size (patched)
    w.tag(b"movi");

    (
        w.b,
        Patches {
            riff,
            movi_size,
            avih_total,
            vid_len,
            aud_len,
        },
    )
}

/// Incrementally writes an AVI with one MJPEG video stream and, optionally, one
/// 16-bit PCM audio stream.
pub struct AviWriter {
    file: File,
    audio: Option<AudioSpec>,
    patch: Patches,
    movi_pos: u64, // position of the 'movi' fourcc
    entries: Vec<Idx>,
    pos: u64,
    video_count: u32,
    audio_samples: u64, // total i16 samples across channels
}

impl AviWriter {
    pub fn new(
        path: &Path,
        width: u32,
        height: u32,
        fps: f32,
        audio: Option<AudioSpec>,
    ) -> io::Result<Self> {
        let (header, patch) = build_header(width, height, fps, audio);
        let movi_pos = header.len() as u64 - 4;
        let pos = header.len() as u64;
        let mut file = File::create(path)?;
        file.write_all(&header)?;
        Ok(Self {
            file,
            audio,
            patch,
            movi_pos,
            entries: Vec::new(),
            pos,
            video_count: 0,
            audio_samples: 0,
        })
    }

    fn chunk(&mut self, ckid: &[u8; 4], flags: u32, data: &[u8]) -> io::Result<()> {
        let chunk_pos = self.pos;
        let size = data.len() as u32;
        self.file.write_all(ckid)?;
        self.file.write_all(&size.to_le_bytes())?;
        self.file.write_all(data)?;
        let mut written = 8 + data.len() as u64;
        if data.len() % 2 == 1 {
            self.file.write_all(&[0])?;
            written += 1;
        }
        self.entries.push(Idx {
            ckid: *ckid,
            flags,
            offset: (chunk_pos - self.movi_pos) as u32,
            len: size,
        });
        self.pos += written;
        Ok(())
    }

    pub fn push_video(&mut self, frame: &[u8]) -> io::Result<()> {
        self.chunk(b"00dc", 0x10, frame)?; // AVIIF_KEYFRAME
        self.video_count += 1;
        Ok(())
    }

    pub fn push_audio(&mut self, samples: &[i16]) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        self.chunk(b"01wb", 0, &bytes)?;
        self.audio_samples += samples.len() as u64;
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<()> {
        let movi_end = self.pos;
        self.file.write_all(b"idx1")?;
        let idx_bytes = (self.entries.len() * 16) as u32;
        self.file.write_all(&idx_bytes.to_le_bytes())?;
        for e in &self.entries {
            self.file.write_all(&e.ckid)?;
            self.file.write_all(&e.flags.to_le_bytes())?;
            self.file.write_all(&e.offset.to_le_bytes())?;
            self.file.write_all(&e.len.to_le_bytes())?;
        }
        let file_end = movi_end + 8 + idx_bytes as u64;

        let p = &self.patch;
        patch_at(&mut self.file, p.riff, (file_end - 8) as u32)?;
        patch_at(
            &mut self.file,
            p.movi_size,
            (movi_end - self.movi_pos) as u32,
        )?;
        patch_at(&mut self.file, p.avih_total, self.video_count)?;
        patch_at(&mut self.file, p.vid_len, self.video_count)?;
        if let (Some(at), Some(a)) = (p.aud_len, self.audio) {
            let blocks = self.audio_samples / a.channels.max(1) as u64;
            patch_at(&mut self.file, at, blocks as u32)?;
        }
        self.file.flush()
    }
}

fn patch_at(file: &mut File, at: u64, v: u32) -> io::Result<()> {
    file.seek(SeekFrom::Start(at))?;
    file.write_all(&v.to_le_bytes())?;
    file.seek(SeekFrom::End(0))?;
    Ok(())
}

/// Writer thread body: mux video (bounded, droppable) and audio (unbounded,
/// never dropped) into the AVI. Drains all pending audio between video frames so
/// the tiny audio buffers never queue behind large JPEG frames. Ends when the
/// video sender disconnects (recording stopped); then flushes any trailing
/// audio and finalizes.
#[allow(clippy::too_many_arguments)]
pub fn record(
    path: std::path::PathBuf,
    width: u32,
    height: u32,
    fps: f32,
    audio: Option<AudioSpec>,
    vrx: Receiver<Vec<u8>>,
    arx: Receiver<Vec<i16>>,
    stats: std::sync::Arc<RecStats>,
) {
    let result = (|| -> io::Result<()> {
        let mut w = AviWriter::new(&path, width, height, fps, audio)?;
        let drain_audio = |w: &mut AviWriter| -> io::Result<()> {
            while let Ok(s) = arx.try_recv() {
                w.push_audio(&s)?;
                stats
                    .bytes
                    .fetch_add((s.len() * 2) as u64, Ordering::Relaxed);
            }
            Ok(())
        };
        loop {
            drain_audio(&mut w)?;
            match vrx.recv_timeout(Duration::from_millis(10)) {
                Ok(f) => {
                    w.push_video(&f)?;
                    stats.frames.fetch_add(1, Ordering::Relaxed);
                    stats.bytes.fetch_add(f.len() as u64, Ordering::Relaxed);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        drain_audio(&mut w)?; // trailing audio after video stopped
        w.finish()
    })();
    if let Err(e) = result {
        *stats.error.lock().unwrap() = Some(e.to_string());
    }
    stats.done.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(data: &[u8], needle: &[u8]) -> Option<usize> {
        data.windows(needle.len()).position(|w| w == needle)
    }

    #[test]
    fn writes_well_formed_avi() {
        let path = std::env::temp_dir().join(format!("v4live-v-{}.avi", std::process::id()));
        {
            let mut w = AviWriter::new(&path, 4, 2, 30.0, None).unwrap();
            w.push_video(&[0xFF, 0xD8, 0xFF]).unwrap(); // odd -> padded
            w.push_video(&[0xFF, 0xD9]).unwrap();
            w.finish().unwrap();
        }
        let data = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(&data[8..12], b"AVI ");
        let riff = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        assert_eq!(riff, data.len() - 8);
        assert_eq!(u32::from_le_bytes(data[48..52].try_into().unwrap()), 2); // avih total
        assert!(find(&data, b"idx1").is_some());
        // 'movi' fourcc right before the first chunk.
        let movi = find(&data, b"movi").unwrap();
        assert_eq!(&data[movi + 4..movi + 8], b"00dc");
    }

    #[test]
    fn writes_avi_with_audio_stream() {
        let path = std::env::temp_dir().join(format!("v4live-a-{}.avi", std::process::id()));
        let spec = AudioSpec {
            channels: 2,
            sample_rate: 48000,
        };
        {
            let mut w = AviWriter::new(&path, 4, 2, 60.0, Some(spec)).unwrap();
            w.push_video(&[0xFF, 0xD8]).unwrap();
            w.push_audio(&[1, 2, 3, 4]).unwrap(); // 2 blocks (stereo)
            w.push_video(&[0xFF, 0xD9]).unwrap();
            w.finish().unwrap();
        }
        let data = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(&data[0..4], b"RIFF");
        // Two streams declared, both stream descriptors present.
        assert_eq!(u32::from_le_bytes(data[56..60].try_into().unwrap()), 2); // dwStreams
        assert!(find(&data, b"vids").is_some());
        assert!(find(&data, b"auds").is_some());
        assert!(find(&data, b"01wb").is_some());
        let riff = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        assert_eq!(riff, data.len() - 8);
    }
}
