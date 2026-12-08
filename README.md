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
- Separate threads: capture / decode / GUI. GPU texture upload via wgpu.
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
| `src/ui.rs`       | egui app: dropdowns, preview, stats                         |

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

## Notes & limits

- "4K60" on these cards is the HDMI loop-in/input max; the real capture
  resolution is lower and is read from the device — v4live shows what the
  hardware actually offers, nothing hardcoded.
- Decoding assumes packed scanlines (`stride == width*bpp`), the normal UVC
  case. A device that pads scanlines would need `Format::stride` honored in
  `decode.rs`.
- Stepwise frame-size ranges are expanded to up to 16 representative sizes to
  keep the dropdown usable.
