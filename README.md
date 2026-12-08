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

## 4K / 120 Hz / HDR / ALLM — what the software can and cannot do

These are **capture-card** properties, not viewer-software properties. v4live
can only display what the card delivers over V4L2:

- **Resolution / FPS** are capped by the card and its USB link. A USB 2.0 card
  (480 Mbps — e.g. the "Guermok USB2 Video", `bcdUSB 2.00`) tops out around
  **1080p60 MJPEG**; 4K and 120 fps simply do not fit the bus and are not
  offered by the device. "4K60" on the box is the HDMI **input/loop-through**
  max, not the capture resolution. 4K/120 capture needs a USB 3.x or PCIe
  HDMI 2.1 card.
- **HDR**: generic UVC cards capture 8-bit SDR (MJPEG/YUYV, BT.601/709) and do
  not pass HDR10/BT.2020/PQ metadata to V4L2. There is no HDR signal for any
  viewer to show. HDR needs a card with HDR passthrough/capture.
- **ALLM and what the console detects (4K/120/HDR)** are negotiated over HDMI
  via the **card's EDID** between the console and the card (the sink). The PC
  is downstream of USB and cannot influence that EDID, so no PC software —
  v4live included — can make a PS5 believe 4K/120/HDR/ALLM are available.
  That requires a card whose HDMI-in EDID advertises those modes (or an inline
  HDMI EDID emulator plus a card that can actually capture the result).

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
