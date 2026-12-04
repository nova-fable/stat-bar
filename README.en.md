# StatBar

[中文](README.md) | **English**

[![CI](https://github.com/nova-fable/stat-bar/actions/workflows/ci.yml/badge.svg)](https://github.com/nova-fable/stat-bar/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

A desktop-resident system monitor. CPU, memory and network speed live in the macOS menu bar / Windows system tray; click to open a panel with live data and details.

## Features

- **Menu bar / tray**: a compact combined icon showing the CPU trend and memory usage in real time (network speed goes into the tooltip on Windows)
- **Panel**: CPU, memory, network and disk cards. Click one to open its detail view (large trend charts, memory breakdown, per-process and per-interface details)
- **Temperature (macOS only)**: the CPU and disk detail views show the SoC die temperature and the built-in SSD's NAND temperature (Apple Silicon exposes no memory temperature sensor)
- **Speed test (macOS only)**: overall bandwidth shown on a semi-circular gauge that tracks the rate live during the test (download, upload, latency, responsiveness), plus a per-site comparison (first-byte latency and download throughput for GitHub, npm, a mirror and crates.io)
- **Background testing (macOS only)**: a running test survives the panel closing; only the Stop button ends it, and reopening the panel returns to the running test
- **Rate units (macOS only)**: switch between bytes per second (MB/s) and bits per second (Mbps) at any time, before or after a test; the choice is remembered
- **Settings**: theme (follow system / light / dark), language (follow system / 中文 / English), panel base color and opacity, all persisted
- **Low footprint**: the main view never enumerates processes; process and network details are only sampled while a detail view is open

## Technical approach

The UI is rendered with GPUI (through gpui-kit) and reused across platforms; the resident icon and system sampling are platform-specific: macOS uses the objc2 / AppKit status item plus host_statistics64 / IOKit / nettop, while Windows uses the tray-icon crate plus GetSystemTimes / GetPerformanceInfo / PDH / IO_COUNTERS. Both paths run in one process: GPUI drives the main loop, the resident icon is created in its run callback, and clicks are bridged to GPUI through async-channel, so the app does not poll while idle.

Measured in release builds (vmmap Physical footprint):

| State | Private footprint | Startup |
|---|---|---|
| Panel closed (typical) | about 16 MB | status item ready in about 160 ms |
| Panel open | about 31 MB (about 64 MB peak while shaders load) | first open about 390 ms (one-time) |

## Installation

**macOS**: Download the latest `StatBar-vX.Y.Z-macos-arm64.dmg` from [Releases](https://github.com/nova-fable/stat-bar/releases), open it and drag StatBar into Applications.

The current build is only ad-hoc signed and not notarized by Apple, so macOS will say it cannot verify the developer the first time you open it. Right-click StatBar in Finder and choose "Open". If it is still blocked, go to System Settings → Privacy & Security and click "Open Anyway".

**Windows**: No installer yet — build from source (see below).

## Requirements

**macOS**

- macOS 27+ on Apple Silicon (aarch64)
- Rust toolchain (stable)
- Xcode 27+ and the **Metal Toolchain** (gpui compiles shaders at build time):

  ```sh
  xcodebuild -runFirstLaunch
  xcodebuild -downloadComponent MetalToolchain
  ```

**Windows**

- Windows 10 1809+ (acrylic blur floor) / Windows 11
- Rust toolchain (stable)

## Build and run

```sh
cargo run --release
```

On macOS, left-click the menu bar icon to open or close the panel. On Windows, left-click the tray icon; the right-click menu can show the panel or quit (the icon starts in the tray overflow area — pin it from taskbar settings if you want it always visible).

To build the `.app` and the DMG (put the icon and background art in `assets/` first):

```sh
scripts/bundle.sh                        # creates target/bundle/StatBar.app
scripts/make-dmg.sh StatBar.dmg          # creates a drag-to-install DMG
```

Debug flags (launch straight into a view, handy during development):

| Flag | Effect |
|---|---|
| `--open-panel` | open the panel on launch |
| `--open-cpu` | open the CPU detail on launch |
| `--open-net` | open the network detail on launch |
| `--open-disk` | open the disk detail on launch |
| `--open-speed` | open the speed test on launch |
| `--open-settings` | open settings on launch |

## Project layout

```text
src/
├── main.rs              entry point (app, theme, language, platform icon, click bridge, debug flags)
├── platform.rs          platform facade: OS version / open URL / native stack label
├── app.rs               panel window lifecycle: open / position / resize per view / dismiss on blur
├── status_item.rs       [macOS only] menu bar item: combined icon (CoreGraphics + CoreText), click bridge, sampling timer
├── tray.rs              [Windows only] tray: software-rendered icon, click and menu bridge
├── sampler.rs           sampling orchestration and data model (snapshot / history / details)
├── sampler/mac_metrics.rs   [macOS only] host_statistics64 / IOKit / proc_pid_rusage / nettop
├── sampler/win_metrics.rs   [Windows only] GetSystemTimes / GetPerformanceInfo / PDH / IO_COUNTERS
├── nettest.rs           [macOS only] network speed tests (built-in bandwidth test + per-site curl tests + live rate sampling)
├── thermal.rs           [macOS only] temperature reading (HID sensors, sampled only in CPU / disk details)
├── i18n.rs              UI localization: Chinese / English, follows the system language by default
├── prefs.rs             persisted settings (macOS NSUserDefaults / Windows %APPDATA% key-value file)
├── fmt.rs               number formatting and rate-unit conversion
├── icons.rs             app icon extraction for process details
└── ui/                  panel views: home, resource details, speed test, settings, theme modes (shared across platforms)
```

`scripts/` contains the packaging scripts (`bundle.sh` builds the `.app`, `make-dmg.sh` builds the DMG). `assets/` holds the app icon and the DMG background.

## Contributing

Issues and pull requests are welcome. Development conventions, code layering and platform notes are in [CONTRIBUTING.md](CONTRIBUTING.md) (in Chinese) and [AGENTS.md](AGENTS.md).

## Roadmap

- Package the `.app` with `LSUIElement`, launch at login via SMAppService, signing and notarized distribution
- Windows packaging (exe / installer) and launch at login
- Polish: open on mouse-down, a richer mini chart in the menu bar

## License

[MIT](LICENSE) © 2026 dsjerry
