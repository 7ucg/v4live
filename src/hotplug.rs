//! Hotplug detection by polling /dev for video nodes once a second. A udev
//! dependency would be heavier for no gain here: a 1 Hz directory scan catches
//! plug/unplug live without a busy loop. The UI watches `generation` and
//! re-enumerates when it changes.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

pub struct HotplugWatcher {
    generation: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HotplugWatcher {
    pub fn start() -> HotplugWatcher {
        let generation = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (generation, stop) = (generation.clone(), stop.clone());
            std::thread::Builder::new()
                .name("hotplug".into())
                .spawn(move || watch(generation, stop))
                .expect("spawn hotplug thread")
        };
        HotplugWatcher {
            generation,
            stop,
            thread: Some(thread),
        }
    }

    /// Current change generation; increments whenever the set of video nodes
    /// changes. The UI remembers the last value it acted on.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }
}

impl Drop for HotplugWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn watch(generation: Arc<AtomicU64>, stop: Arc<AtomicBool>) {
    let mut prev = snapshot();
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(1000));
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let now = snapshot();
        if now != prev {
            prev = now;
            generation.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Sorted list of /dev/video* node names currently present.
fn snapshot() -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/dev") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("video") && name[5..].chars().all(|c| c.is_ascii_digit()) {
                names.push(name);
            }
        }
    }
    names.sort();
    names
}
