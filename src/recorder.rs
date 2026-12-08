//! Recording: mux the card's MJPEG frames into a Motion-JPEG AVI, copy-only
//! (no re-encode, no ffmpeg) — the frames are already JPEG. Playable in VLC,
//! mpv and most players.
//!
//! The writer runs on its own thread, fed a bounded channel from the capture
//! thread. When the channel is full the capture side drops (counted), so a slow
//! disk can't stall capture.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Mutex;

/// Shared recording stats (capture thread + writer thread + UI).
#[derive(Default)]
pub struct RecStats {
    pub frames: AtomicU64,
    pub dropped: AtomicU64,
    pub bytes: AtomicU64,
    pub done: AtomicBool,
    pub error: Mutex<Option<String>>,
}

const HEADER_LEN: u64 = 224;
const MOVI_FOURCC_POS: u64 = 220;

/// Incrementally writes a Motion-JPEG AVI.
pub struct AviWriter {
    file: File,
    entries: Vec<(u32, u32)>, // (offset from 'movi' fourcc, frame length)
    pos: u64,
    count: u32,
}

fn build_header(width: u32, height: u32, fps: f32) -> Vec<u8> {
    let micros = if fps > 0.0 {
        (1_000_000.0 / fps).round() as u32
    } else {
        16_666
    };
    let scale = 1000u32;
    let rate = (fps * 1000.0).round() as u32;
    let size_image = width.saturating_mul(height).saturating_mul(3);

    let mut b = Vec::with_capacity(HEADER_LEN as usize);
    let u32le = |b: &mut Vec<u8>, v: u32| b.extend_from_slice(&v.to_le_bytes());
    let u16le = |b: &mut Vec<u8>, v: u16| b.extend_from_slice(&v.to_le_bytes());

    b.extend_from_slice(b"RIFF");
    u32le(&mut b, 0); // riff size (patched)
    b.extend_from_slice(b"AVI ");

    b.extend_from_slice(b"LIST");
    u32le(&mut b, 192); // hdrl size
    b.extend_from_slice(b"hdrl");

    // avih
    b.extend_from_slice(b"avih");
    u32le(&mut b, 56);
    u32le(&mut b, micros); // dwMicroSecPerFrame
    u32le(&mut b, 0); // dwMaxBytesPerSec
    u32le(&mut b, 0); // dwPaddingGranularity
    u32le(&mut b, 0x10); // dwFlags = AVIF_HASINDEX
    u32le(&mut b, 0); // dwTotalFrames (patched @48)
    u32le(&mut b, 0); // dwInitialFrames
    u32le(&mut b, 1); // dwStreams
    u32le(&mut b, 0); // dwSuggestedBufferSize
    u32le(&mut b, width);
    u32le(&mut b, height);
    b.extend_from_slice(&[0u8; 16]); // reserved

    // strl
    b.extend_from_slice(b"LIST");
    u32le(&mut b, 116);
    b.extend_from_slice(b"strl");

    // strh
    b.extend_from_slice(b"strh");
    u32le(&mut b, 56);
    b.extend_from_slice(b"vids");
    b.extend_from_slice(b"MJPG");
    u32le(&mut b, 0); // flags
    u32le(&mut b, 0); // priority/language
    u32le(&mut b, 0); // initial frames
    u32le(&mut b, scale); // dwScale
    u32le(&mut b, rate); // dwRate
    u32le(&mut b, 0); // dwStart
    u32le(&mut b, 0); // dwLength (patched @140)
    u32le(&mut b, 0); // suggested buffer
    u32le(&mut b, 0xFFFF_FFFF); // quality
    u32le(&mut b, 0); // sample size
    u16le(&mut b, 0); // rcFrame.left
    u16le(&mut b, 0); // rcFrame.top
    u16le(&mut b, width as u16); // right
    u16le(&mut b, height as u16); // bottom

    // strf (BITMAPINFOHEADER)
    b.extend_from_slice(b"strf");
    u32le(&mut b, 40);
    u32le(&mut b, 40); // biSize
    u32le(&mut b, width); // biWidth
    u32le(&mut b, height); // biHeight
    u16le(&mut b, 1); // biPlanes
    u16le(&mut b, 24); // biBitCount
    b.extend_from_slice(b"MJPG"); // biCompression
    u32le(&mut b, size_image);
    u32le(&mut b, 0); // xppm
    u32le(&mut b, 0); // yppm
    u32le(&mut b, 0); // clrused
    u32le(&mut b, 0); // clrimportant

    // movi list
    b.extend_from_slice(b"LIST");
    u32le(&mut b, 0); // movi size (patched @216)
    b.extend_from_slice(b"movi");

    debug_assert_eq!(b.len() as u64, HEADER_LEN);
    b
}

impl AviWriter {
    pub fn new(path: &Path, width: u32, height: u32, fps: f32) -> io::Result<Self> {
        let mut file = File::create(path)?;
        file.write_all(&build_header(width, height, fps))?;
        Ok(Self {
            file,
            entries: Vec::new(),
            pos: HEADER_LEN,
            count: 0,
        })
    }

    /// Append one JPEG frame as a `00dc` chunk.
    pub fn push(&mut self, frame: &[u8]) -> io::Result<()> {
        let chunk_pos = self.pos;
        let size = frame.len() as u32;
        self.file.write_all(b"00dc")?;
        self.file.write_all(&size.to_le_bytes())?;
        self.file.write_all(frame)?;
        let mut written = 8 + frame.len() as u64;
        if frame.len() % 2 == 1 {
            self.file.write_all(&[0])?; // word-align
            written += 1;
        }
        self.entries
            .push(((chunk_pos - MOVI_FOURCC_POS) as u32, size));
        self.pos += written;
        self.count += 1;
        Ok(())
    }

    /// Write the index and patch the placeholder sizes.
    pub fn finish(mut self) -> io::Result<()> {
        let movi_end = self.pos;
        self.file.write_all(b"idx1")?;
        let idx_bytes = (self.entries.len() * 16) as u32;
        self.file.write_all(&idx_bytes.to_le_bytes())?;
        for (off, len) in &self.entries {
            self.file.write_all(b"00dc")?;
            self.file.write_all(&0x10u32.to_le_bytes())?; // AVIIF_KEYFRAME
            self.file.write_all(&off.to_le_bytes())?;
            self.file.write_all(&len.to_le_bytes())?;
        }
        let file_end = movi_end + 8 + idx_bytes as u64;

        self.patch(4, (file_end - 8) as u32)?; // RIFF size
        self.patch(48, self.count)?; // avih dwTotalFrames
        self.patch(140, self.count)?; // strh dwLength
        self.patch(216, (movi_end - MOVI_FOURCC_POS) as u32)?; // movi LIST size
        self.file.flush()
    }

    fn patch(&mut self, at: u64, v: u32) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(at))?;
        self.file.write_all(&v.to_le_bytes())?;
        self.file.seek(SeekFrom::End(0))?;
        Ok(())
    }
}

/// Writer thread body: drain `rx` into an AVI until the sender disconnects.
pub fn record(
    path: std::path::PathBuf,
    width: u32,
    height: u32,
    fps: f32,
    rx: Receiver<Vec<u8>>,
    stats: std::sync::Arc<RecStats>,
) {
    let result = (|| -> io::Result<()> {
        let mut w = AviWriter::new(&path, width, height, fps)?;
        for frame in rx.iter() {
            w.push(&frame)?;
            stats.frames.fetch_add(1, Ordering::Relaxed);
            stats.bytes.fetch_add(frame.len() as u64, Ordering::Relaxed);
        }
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

    #[test]
    fn writes_well_formed_avi() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("v4live-test-{}.avi", std::process::id()));
        {
            let mut w = AviWriter::new(&path, 4, 2, 30.0).unwrap();
            // Two tiny odd-length "frames" to exercise padding.
            w.push(&[0xFF, 0xD8, 0xFF]).unwrap(); // 3 bytes (odd)
            w.push(&[0xFF, 0xD9]).unwrap(); // 2 bytes (even)
            w.finish().unwrap();
        }
        let data = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(&data[8..12], b"AVI ");
        // RIFF size field == file length - 8.
        let riff = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        assert_eq!(riff, data.len() - 8);
        // Frame count patched into avih and strh.
        assert_eq!(u32::from_le_bytes(data[48..52].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(data[140..144].try_into().unwrap()), 2);
        // Index present.
        let idx = data.windows(4).position(|w| w == b"idx1");
        assert!(idx.is_some(), "idx1 chunk missing");
        // 'movi' at the expected offset.
        assert_eq!(&data[220..224], b"movi");
    }
}
