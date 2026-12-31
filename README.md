# Pongo Screen Mirroring

Lightweight pure-Rust multi-device Android screen mirroring for phone farms (Windows & Linux).

- Single-window OpenGL (`egui_glow`) UI with custom NV12 -> RGB GPU shader
- Embedded `scrcpy-server v5.2` (Android 16 compatible), Plus Jakarta Sans + IBM Plex Mono fonts
- Hardware H.264 decoding with automatic CPU fallback:
  - **Windows**: Media Foundation + shared global D3D11VA (zero external DLLs)
  - **Linux**: FFmpeg `libavcodec` + VA-API (Intel/AMD) / NVDEC (NVIDIA)
- Virtual scrolling (`show_rows`), viewport culling, Dual-Profile Grid vs Focus (`Boost 720p`), and `Sync Touch` broadcast

## Build on Windows

Prerequisites: Rust (`msvc` toolchain), Visual Studio Build Tools, and `adb` in `PATH`.

```powershell
cargo build --release
.\target\release\pongo-mirror.exe
```

## Build on Linux

### Ubuntu / Debian
```bash
sudo apt update
sudo apt install -y build-essential pkg-config clang libclang-dev \
  libavcodec-dev libavformat-dev libavutil-dev libgl1-mesa-dev libx11-dev libxkbcommon-dev \
  libwayland-dev android-tools-adb

cargo build --release
./target/release/pongo-mirror
```

*(For Intel/AMD hardware decode on Ubuntu/Debian, install `intel-media-va-driver` or `mesa-va-drivers`.)*

### Arch Linux
```bash
sudo pacman -S --needed base-devel pkgconf clang ffmpeg mesa libx11 libxkbcommon wayland android-tools
cargo build --release
```

### Fedora
```bash
sudo dnf install -y gcc pkg-config clang-devel ffmpeg-free-devel mesa-libGL-devel \
  libX11-devel libxkbcommon-devel wayland-devel android-tools
cargo build --release
```

## Keyboard Shortcuts
- `Ctrl+B`: Toggle left control rail
- `Ctrl+S`: Toggle Sync Touch broadcast
- `Ctrl+A`: Select all visible devices
- `Esc`: Close Focus window
