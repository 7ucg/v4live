<p align="center">
  <img src="assets/banner.svg" alt="v4live" width="760">
</p>

# v4live

Zero-latency live viewer for USB UVC/V4L2 capture cards (e.g. Guermok 4K60 HDMI).
Native Rust, egui/wgpu GUI, pure-ioctl V4L2 — no libv4l, no ffmpeg.

## What it does

- Enumerates **every** `/dev/video*` device, its V4L2 caps (driver / card / bus),
  and per device **all** pixel formats, **all** frame sizes (discrete *and*
  stepwise) and **all** frame intervals (FPS) — same data as
  `v4l2-ctl --list-formats-ext`.
- Dropdowns for device / format / resolution / FPS. The requested format is
  applied and **read back**; decoding follows what the driver actually gave you.
- Decoders: **YUYV**, **NV12** (BT.601 limited-range), **MJPEG** (zune-jpeg),
  plus **BGR3/RGB3** packed 24-bit as fallback.
- MMAP streaming with minimal buffer depth and a **latest-frame-wins** single
  slot between every stage — old frames are dropped, never queued.
- Separate threads: capture, a **multi-threaded decode pool** (one worker per
  core, capped) with newest-wins ordering, and the GUI. GPU texture upload via wgpu.
- **Auto-detect source**: UVC cards don't expose the incoming HDMI timing, so
  ⚡ Auto *measures* — it briefly runs candidate MJPEG modes and reads the real
  capture rate, finds the source refresh, then picks the largest resolution that
  sustains it (profile caps resolution: Competitive ≤1080p for lowest latency).
  Optional auto-detect-and-start when a device appears. Fullscreen toggle (F11).
- **Audio monitor**: an HDMI card exposes its embedded audio as a *separate*
  USB-audio (ALSA) input. v4live auto-picks the card's own audio input (not the
  generic default) and can start it together with video; capture it and play to
  your default output with low latency, with a live **volume** slider, **mute**,
  and a **VU meter** that confirms audio is actually arriving.
- **Freeze** the preview on the last frame (capture keeps running), and optional
  **auto-restart** that recovers capture from a transient USB error (only ever
  re-opening the same device, never re-enabling audio you turned off).
- **Display controls**: fit modes (Fit / Fill / Stretch / 1:1), horizontal and
  vertical **flip** (free, via UV — for mirrored sources), and a **clean view**
  (H) that hides every panel for pure fullscreen video, with an on-video
  REC / FROZEN overlay and an optional **on-video stats OSD** (O — resolution,
  capture/display fps, latency) that stays visible in fullscreen. Freeze also
  **idles the decode pool** so a paused preview stops burning CPU, and the
  window title tracks the live format and REC/pause state.
- **Screenshot + recording**: 📸 saves the current frame as a PNG; ⏺ records
  the live MJPEG stream straight to an AVI (Motion-JPEG, a lossless *copy* — no
  re-encode, no ffmpeg) **with the card's audio muxed in** as a 16-bit PCM
  track. Video goes through a bounded, drop-on-backpressure channel so capture
  never stalls; **audio has its own unbounded channel so it never drops**
  (no clicks). By default the recorded frame rate is capped to ~60 fps so the
  file stays playable (a 240 fps MJPEG chokes most players) — toggle it off for
  every frame. Both land in a configurable folder (default `~/Videos/v4live`).
  Shortcuts: Space start/stop, S screenshot, R record, P freeze, M mute,
  H clean view, O stats overlay.
- **Unicode / fonts**: loads system Noto/DejaVu fallback fonts when present, so
  non-Latin text and a wider symbol range render instead of tofu boxes.
- **Persisted config**: settings, the selected device/format/resolution/FPS
  (MJPEG by default), the audio input, volume and the save folder are saved to
  `$XDG_CONFIG_HOME/v4live/config.json` and restored next launch.
- Live **end-to-end latency (ms)** and **actual FPS** (capture + display).
- **Hotplug**: plug/unplug is detected live (1 Hz /dev poll) and the device
  list refreshes itself.

## Architecture

```
 V4L2 MMAP            decode              egui/wgpu
 capture thread ──▶  thread        ──▶   GUI thread
   (dequeue,      LatestSlot<Raw>   LatestSlot<Decoded>   (texture upload,
    requeue)       latest wins       latest wins           latency/fps)
```

| File              | Role                                                        |
|-------------------|-------------------------------------------------------------|
| `src/enumerate.rs`| Device + format/size/FPS enumeration                        |
| `src/capture.rs`  | Capture + decode pipeline, threads, negotiated format       |
| `src/decode.rs`   | YUYV / NV12 / MJPEG → RGBA (with unit tests)                 |
| `src/frame.rs`    | Frame types + `LatestSlot` (single-slot, latest-wins)       |
| `src/hotplug.rs`  | Polling hotplug watcher                                      |
| `src/audio.rs`    | Optional audio monitor (cpal: capture input → play output)  |
| `src/autodetect.rs`| Source auto-detect by measuring real capture rate per mode |
| `src/recorder.rs` | Motion-JPEG AVI writer (copy-only) + recording stats        |
| `src/ui.rs`       | egui app: dropdowns, preview, stats, screenshot, recording  |

## Install

One script for Ubuntu/Debian, Fedora, Arch and openSUSE — installs the
dependencies, builds the release binary, and adds a desktop launcher:

```bash
./install.sh
```

It installs into `~/.local` (binary at `~/.local/bin/v4live`, launcher in your
app menu) and adds you to the `video` group if needed — log out and back in for
that to apply. Flags: `--no-deps` to skip the package step, `--uninstall` to
remove. For a system-wide install: `PREFIX=/usr/local ./install.sh`.

The manual per-distro steps below are an alternative if you'd rather not run the
script.

## Fedora setup

```bash
# Toolchain
sudo dnf install rust cargo            # or: rustup

# Graphics / windowing for wgpu + winit (Wayland and X11)
sudo dnf install mesa-libgbm mesa-vulkan-drivers vulkan-loader \
                 libxkbcommon wayland-devel libX11 libXcursor libXrandr libXi

# Optional: reference tool to cross-check enumeration
sudo dnf install v4l-utils
```

> v4live talks to V4L2 via raw ioctls, so **no `libv4l` dev package is
> required** to build or run. `v4l-utils` is only for the cross-check below.

### Device permissions

Capture nodes are `/dev/video*`, owned by group `video`. Add yourself once:

```bash
sudo usermod -aG video "$USER"
```

Log out and back in (or `newgrp video`) for the group to take effect. Check:

```bash
id | tr ',' '\n' | grep video
ls -l /dev/video*
```

## Build & run

```bash
cargo build --release
./target/release/v4live
```

Then: pick a device → format → resolution → FPS, press **Start**.
Plug the capture card in at any time — it shows up by itself.

Logging (optional):

```bash
RUST_LOG=debug ./target/release/v4live
```

### Headless modes (no window)

```bash
# List every device + all formats/sizes/FPS (your self-check reference)
./target/release/v4live --list

# Run the real capture+decode pipeline ~3s and report latency + FPS.
# Optional device path and fourcc:
./target/release/v4live --probe /dev/video0        # auto-picks MJPEG
./target/release/v4live --probe /dev/video0 YUYV
```

Measured on a Guermok USB2 card: MJPEG 1920x1080 ≈ 55 fps at ~6 ms
capture→decode latency; YUYV/NV12/BGR3 at 1.5–4 ms.

## Verify the enumeration

With `v4l-utils` installed and the card plugged in, compare v4live's dropdowns
against:

```bash
v4l2-ctl --list-devices
v4l2-ctl -d /dev/video0 --list-formats-ext
```

The formats, resolutions (discrete + stepwise ranges) and frame intervals shown
in v4live should match this reference output.

## 4K / 120 Hz / HDR / ALLM — what the software can and cannot do

Resolution and FPS are **capture-card + USB-link** properties, not viewer
properties. v4live displays whatever modes the card exposes over V4L2.

**USB 2.0 vs USB 3.0 mode is decisive.** These cards (e.g. the Guermok
USB-C 4K card) run in one of two modes depending on how they are connected:

| Link        | MJPEG modes the card offers                                  |
|-------------|--------------------------------------------------------------|
| **USB 3.0** | 4096x2160@60, 3840x2160@60, 2560x1440@144/120, 1920x1080@240/144/120, … |
| **USB 2.0** | 1920x1080@60, 1280x720@60, … (what fits 480 Mbps)            |

If the device enumerates as `bcdUSB 2.00` / 480 Mbps (`lsusb -t` shows the
video node at `480M`), it is stuck in USB 2.0 mode and you only get ~1080p60.
To unlock the 4K/120/144 modes:

- Plug the card into a real **USB 3.x port** — a SuperSpeed root hub
  (`lsusb -t` shows `5000M`/`10000M`); on a PC usually a **blue / "SS"** USB-A
  port or a USB-C 3.x port.
- Use a **USB 3 cable / the USB 3 side of the adapter**. A USB-2-only cable or
  hub caps the link no matter which port it ends in.
- If it still shows 480M, **flip the USB-C plug 180°** (the SuperSpeed lanes
  are orientation-dependent on some cables), and feed the card's **PD** port
  for stable 4K.

Once on a SuperSpeed link the card re-enumerates and v4live lists the 4K/high-
refresh modes in its dropdowns.

- **What the console detects (4K/120/HDR/ALLM)** is negotiated over HDMI via
  the **card's EDID** between the console and the card (the sink). The PC is
  downstream of USB and cannot change that EDID, so no PC software can set it.
  Many of these cards present a fuller EDID (up to their HDMI-in max, here
  4K60) once in USB 3.0 mode, so fixing the link above often also lets the
  console pick higher output modes. The HDMI input is HDMI-2.0-class (4K60),
  so true 4K120 (HDMI 2.1) is beyond this card.
- **HDR**: this generic UVC card captures 8-bit SDR (MJPEG/YUYV, BT.601/709)
  and does not pass HDR10/BT.2020/PQ metadata to V4L2.

## Notes & limits

- Undecodable frames (e.g. a truncated MJPEG from a saturated USB link) are
  counted as "dropped"; the last good frame stays on screen. MJPEG is decoded
  in non-strict mode to tolerate slightly off-spec frames.
- Presents without vsync (`AutoNoVsync`) for lowest latency and to use
  high-refresh monitors.
- Decoding assumes packed scanlines (`stride == width*bpp`), the normal UVC
  case. A device that pads scanlines would need `Format::stride` honored in
  `decode.rs`.
- Decoding assumes packed scanlines (`stride == width*bpp`), the normal UVC
  case. A device that pads scanlines would need `Format::stride` honored in
  `decode.rs`.
- Stepwise frame-size ranges are expanded to up to 16 representative sizes to
  keep the dropdown usable.
