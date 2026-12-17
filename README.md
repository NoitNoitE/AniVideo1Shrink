# AniVideo1Shrink

Personal script which let me compress Yuri animates and watch those, 100% Slop and IDC.

Tauri for GUI.
Fetch non-AV1 codec video and convert it into AV1.
![](demo.png)
## Install
### Prerequisites

- **Rust toolchain (`cargo` & `rustc`)** installed via `rustup`, plus **FFmpeg & FFprobe** on `PATH` (or configured in Settings).
- **Windows:**
  - Microsoft Edge WebView2 Runtime (built into modern Windows 10/11).
  - For GNU toolchains, ensure `%USERPROFILE%\.cargo\bin` and MinGW/GCC (e.g. `C:\msys64\ucrt64\bin`) are on `PATH`.
- **Linux (WebKitGTK native WebView + build libraries):**
  - **Ubuntu / Debian:**
    ```bash
    sudo apt update
    sudo apt install -y build-essential pkg-config libwebkit2gtk-4.1-dev librsvg2-dev patchelf libsecret-tools ffmpeg
    ```
  - **Fedora:**
    ```bash
    sudo dnf install -y gcc pkg-config webkit2gtk4.1-devel librsvg2-devel libsecret ffmpeg
    ```
  - **Arch Linux:**
    ```bash
    sudo pacman -S --needed base-devel webkit2gtk-4.1 librsvg libsecret ffmpeg
    ```
- **macOS (WKWebView native WebView):**
  - Xcode Command Line Tools (`xcode-select --install`) and FFmpeg (`brew install ffmpeg`).

### Build from Source

```bash
cd AniVideo1Shrink
cargo build --release
```

*(Optional)* Run the test suite:

```bash
cargo test
```

### Install & Run

- **Windows:** Copy `WebView2Loader.dll` from `target\release\build\...\x64\` alongside `target\release\AniVideo1Shrink.exe` and run it, or use `.\run.ps1`.
- **Linux:** Run `./target/release/AniVideo1Shrink` (or install into `~/.local/bin/`).
- **macOS:** Run `./target/release/AniVideo1Shrink` (or package an app bundle with `cargo tauri build` if `@tauri-apps/cli` is installed).

Configuration and job state are stored in:
- **Windows:** `%APPDATA%\AniVideo1Shrink\`
- **Linux:** `~/.config/AniVideo1Shrink/`
- **macOS:** `~/Library/Application Support/AniVideo1Shrink/`


Licensed under the **GNU General Public License v3.0 (`GPL-3.0-or-later`)** — see [LICENSE](LICENSE).