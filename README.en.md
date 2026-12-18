# StatBar

[中文](README.md) | **English**

[![CI](https://github.com/nova-fable/stat-bar/actions/workflows/ci.yml/badge.svg)](https://github.com/nova-fable/stat-bar/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

A desktop-resident system monitor. CPU, memory and network speed live in the macOS menu bar / Windows system tray; click to open a panel with live data and details.

Current version: **0.6.0**.

## Features

- **Menu bar / tray**: a compact combined icon whose items are configurable (CPU trend / memory bar / network rate / disk I/O / CPU percent text / memory percent text, at least one kept); hovering shows a snapshot summary tooltip (including temperature readings when available); the right-click menu opens the CPU / memory / network / disk detail views or settings, or shows/hides the panel and quits
- **Panel**: CPU, memory, network and disk cards. Click one to open its detail view (large trend charts, peak markers, detail lists)
- **Trends and history**: trend charts show peak markers; history window selectable between 2 / 10 / 30 minutes and survives view switches
- **CPU details**: user/system split, per-core usage strip, thermal pressure state (macOS only), SoC die temperature (macOS only)
- **Memory details**: memory pressure level (macOS kernel pressure / Windows commit headroom), swap (macOS only), four-segment stacked bar
- **Network details**: live upload/download rates, per-app network usage (macOS only, nettop) / per-adapter rates (Windows), cumulative traffic and per-adapter details, speed test entry (overall bandwidth and site tests on macOS; site tests on Windows)
- **Disk details**: butterfly I/O chart with peaks, volume capacity, built-in SSD NAND temperature (macOS only), per-process disk I/O
- **Process details**: search by name / PID, sort by metric / name / PID / uptime, pin favorites (persisted keywords), two-step confirmed process termination (graceful exit first, then asks before forcing; never ends itself or critical system processes, no bulk kill)
- **Threshold alerts**: system notification (macOS notification / Windows tray balloon) on CPU ≥ 90% for over 2 minutes, critical memory pressure, or disk free < 10%, with de-duplication and a cooldown; toggle, per-kind thresholds and durations, and recent alerts in settings
- **Launch at login**: toggle in settings (macOS LaunchAgent / Windows per-user startup entry), or query/set via `--autostart [on|off]`
- **Temperature (macOS only)**: CPU and disk detail views show the SoC die temperature / built-in SSD NAND temperature plus temperature history (Apple Silicon exposes no memory temperature sensor)
- **Speed test**: on macOS, overall bandwidth shown on a semi-circular gauge that tracks the rate live during the test (download, upload, latency, responsiveness) plus a per-site comparison (first-byte latency and download throughput for GitHub, npm, a mirror and crates.io); on Windows, site speed tests are available
- **Background testing**: a running test survives the panel closing; only the Stop button ends it, and reopening the panel returns to the running test (overall bandwidth testing is macOS only)
- **Rate units**: switch between bytes per second (MB/s) and bits per second (Mbps) at any time, before or after a test; the choice is remembered
- **On-demand diagnostics**: listening ports (read only while the panel/detail view is open), disk usage scan (explicitly triggered, cancellable), battery info, system info and diagnostics copy (one-click copy of version/platform/sampling stack)
- **App aggregation**: groups related processes by app in process details (e.g. browser helpers, Docker processes) without extra sampling
- **Settings**: theme (follow system / light / dark), language (follow system / 中文 / English), panel base color and opacity (separate light and dark base color slots), status bar items, trend window, alert configuration, launch at login, all persisted
- **Low footprint**: the main view never enumerates processes; process and network details are only sampled while a detail view is open; heavy operations such as port queries and disk scans run only on demand and release on panel close

## Technical approach

The UI is rendered with GPUI (through gpui-kit) and reused across platforms; the resident icon and system sampling are platform-specific: macOS uses the objc2 / AppKit status item plus host_statistics64 / IOKit / proc_pid_rusage / nettop, while Windows uses the tray-icon crate plus GetSystemTimes / GetPerformanceInfo / NtQuerySystemInformation (IO_COUNTERS for whole-disk and per-core) / GetProcessIoCounters. Both paths run in one process: GPUI drives the main loop, the resident icon is created in its run callback, and clicks are bridged to GPUI through async-channel, so the app does not poll while idle.

Measured in release builds (vmmap Physical footprint):

| State | Private footprint | Startup |
|---|---|---|
| Panel closed (typical) | about 16 MB | status item ready in about 160 ms |
| Panel open | about 31 MB (about 64 MB peak while shaders load) | first open about 390 ms (one-time) |

## Installation

**macOS**: Download the latest `StatBar-vX.Y.Z-macos-arm64.dmg` (currently `v0.6.0`) from [Releases](https://github.com/nova-fable/stat-bar/releases), open it and drag StatBar into Applications.

The current build is only ad-hoc signed and not notarized by Apple, so macOS will say it cannot verify the developer the first time you open it. Right-click StatBar in Finder and choose "Open". If it is still blocked, go to System Settings → Privacy & Security and click "Open Anyway".

**Windows**: No prebuilt installer yet — build from source. The installer script lives in `scripts/windows/statbar.iss` (Inno Setup 6, default version 0.6.0) and produces `target\installer\StatBar-0.6.0-setup.exe`.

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

On macOS, left-click the menu bar icon to open or close the panel; right-click (or control-click) opens its menu. On Windows, left-click the tray icon to open or close the panel and right-click for its menu (the icon starts in the tray overflow area — pin it from taskbar settings if you want it always visible). On both platforms the right-click menu offers show/hide panel, CPU / memory / network / disk details, settings and quit.

To build the `.app` and the DMG (put the icon and background art in `assets/` first):

```sh
scripts/bundle.sh                        # creates target/bundle/StatBar.app
scripts/make-dmg.sh StatBar.dmg          # creates a drag-to-install DMG
```

Windows installer (on Windows, after building the executable):

```bat
cargo build --release --locked
ISCC.exe /DMyAppVersion=0.6.0 scripts\windows\statbar.iss
```

Debug flags (launch straight into a view, run headless exports, or manage launch at login):

| Flag | Effect |
|---|---|
| `--open-panel` | open the panel on launch |
| `--open-cpu` | open the CPU detail on launch |
| `--open-mem` | open the memory detail on launch |
| `--open-net` | open the network detail on launch |
| `--open-disk` | open the disk detail on launch |
| `--open-speed` | open the speed test on launch (overall bandwidth and site tests on macOS, site tests only on Windows) |
| `--open-settings` | open settings on launch |
| `--dump-json [--ticks N]` | sample N ticks (default 2) headlessly, print JSON and exit |
| `--autostart [on\|off]` | query or set launch at login for the current user, then exit |

Tests and checks (same as CI):

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked
cargo test --locked                            # pure-logic unit tests; temperature sensor tests are ignored by default
cargo test --locked -- --skip thermal::tests   # what the macOS CI job runs
```

## Project layout

```text
src/
├── main.rs              entry point (app, theme, language, platform icon, click bridge, debug flags, headless CLI)
├── platform.rs          platform facade: OS version / system info / open URL / clipboard / native stack label / refresh resident icon
├── app.rs               panel window lifecycle: open / position / resize per view / dismiss on blur / shutdown cleanup
├── status_item.rs       [macOS only] menu bar item: combined icon (CoreGraphics + CoreText), click and context-menu bridge, tooltip, sampling timer
├── tray.rs              [Windows only] tray: software-rendered icon, click and context-menu bridge, tooltip
├── ports.rs             listening TCP port enumeration (on demand, no resident polling)
├── disk_scan.rs         on-demand background scan of large disk directories (Top N, cancellable)
├── alert.rs             threshold alert state machine (sustain / dedupe / cooldown) and notification delivery
├── autostart.rs         launch at login (macOS LaunchAgent / Windows HKCU Run)
├── process_ctl.rs       process termination backend (safety checks, graceful exit and force kill)
├── sampler.rs           sampling orchestration and data model (snapshot / history / details)
├── sampler/mac_metrics.rs   [macOS only] host_statistics64 / host_processor_info / IOKit / proc_pid_rusage / nettop / sysctl
├── sampler/win_metrics.rs   [Windows only] GetSystemTimes / GetPerformanceInfo / NtQuerySystemInformation (IO_COUNTERS, per-core) / GetProcessIoCounters
├── nettest.rs           [macOS only] network speed tests (built-in bandwidth test + per-site curl tests + live rate sampling)
├── nettest_stub.rs      [non-macOS] same-name speed test implementation (Windows: curl site tests only, overall bandwidth unavailable)
├── thermal.rs           [macOS only] temperature reading (HID sensors, sampled only in CPU / disk details)
├── thermal_stub.rs      [non-macOS] same-name stub for temperature
├── i18n.rs              UI localization: Chinese / English, follows the system language by default
├── prefs.rs             persisted settings (macOS NSUserDefaults / Windows %APPDATA% key-value file; includes dual light/dark base-color slots)
├── fmt.rs               number formatting and rate-unit conversion
├── icons.rs             app icon extraction for process details
└── ui/                  panel views: home, resource details, process details interaction, speed test, settings, theme modes (shared across platforms)
```

`scripts/` contains the packaging scripts (`bundle.sh` builds the `.app`, `make-dmg.sh` builds the DMG, `windows/statbar.iss` is the Windows installer script). `assets/` holds the app icon and the DMG background.

## Contributing

Issues and pull requests are welcome. Development conventions, code layering and platform notes are in [CONTRIBUTING.md](CONTRIBUTING.md) (in Chinese) and [AGENTS.md](AGENTS.md).

## Roadmap

- Signing and notarized distribution, evaluation of migrating to `SMAppService`
- Prebuilt Windows installer releases (the Inno Setup script is available for local builds)
- Polish: open on mouse-down, a richer mini chart in the menu bar

## License

[MIT](LICENSE) © 2026 dsjerry
