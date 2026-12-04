# StatBar

**中文** | [English](README.en.md)

[![CI](https://github.com/nova-fable/stat-bar/actions/workflows/ci.yml/badge.svg)](https://github.com/nova-fable/stat-bar/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

桌面常驻系统监视器：macOS 菜单栏 / Windows 托盘常驻显示 CPU / 内存 / 网速，点击弹出面板查看实时数据与明细。

## 功能

- **状态栏 / 托盘**：常驻组合图标，实时显示 CPU 趋势与内存占用（Windows 上网速在 tooltip）
- **面板**：CPU、内存、网络、磁盘卡片，点击进入详情视图（大图趋势、内存分类、进程与网卡明细）
- **温度（仅 macOS）**：CPU 与磁盘详情页显示芯片 die 温度 / 内置 SSD 的 NAND 温度（Apple Silicon 无内存温度传感器）
- **测速（仅 macOS）**：总网速（半圆仪表盘实时显示测试中的速率，下行 / 上行 / 延迟 / 响应性）与多站点对比（GitHub、npm、镜像、crates.io 的首字节延迟与下载速度）
- **后台测速（仅 macOS）**：测速不随面板收起而中断，只有点「停止」才中止；重开面板会回到正在跑的测试
- **速率单位（仅 macOS）**：字节每秒（MB/s）与比特每秒（Mbps）随时切换，测速前后都生效，选择会记住
- **设置**：主题跟随系统 / 亮色 / 暗色，语言跟随系统 / 中文 / English，面板底色与透明度可调，设置持久化
- **低占用**：主视图不枚举进程；进程与网卡明细仅在详情视图打开时采样

## 技术路线

UI 层用 GPUI（经 gpui-kit）渲染，跨平台复用；常驻图标与系统采样按平台分流：
macOS 走 objc2 / AppKit 状态栏 + host_statistics64 / IOKit / nettop，
Windows 走 tray-icon 托盘 + GetSystemTimes / GetPerformanceInfo / PDH / IO_COUNTERS。
两条路径在同一进程中运行：GPUI 接管主循环，常驻图标在其 run 回调中创建，
点击事件经 async-channel 桥接到 GPUI，空闲时零轮询。

实测（release，vmmap Physical footprint）：

| 状态 | 私有占用 | 启动 |
|---|---|---|
| 面板关闭（常态） | 约 16 MB | 状态栏就绪约 160 ms |
| 面板打开 | 约 31 MB（shader 加载瞬时峰值约 64 MB） | 首次打开约 390 ms（一次性） |

## 安装

**macOS**：从 [Releases](https://github.com/nova-fable/stat-bar/releases) 下载最新的 `StatBar-vX.Y.Z-macos-arm64.dmg`，打开后将 StatBar 拖入 Applications。

当前版本仅做 ad-hoc 签名、未经 Apple 公证，首次打开时 macOS 会提示无法验证开发者。可以在 Finder 中右键 StatBar 选择「打开」；若仍被拦截，前往「系统设置 → 隐私与安全性」，点击「仍要打开」。

**Windows**：暂无安装包，自行构建（见下）。

## 环境要求

**macOS**

- macOS 27+，Apple Silicon（aarch64）
- Rust 工具链（stable）
- Xcode 27+ 及 **Metal Toolchain**（gpui 编译期需要编译 shader）：

  ```sh
  xcodebuild -runFirstLaunch
  xcodebuild -downloadComponent MetalToolchain
  ```

**Windows**

- Windows 10 1809+（毛玻璃 Acrylic 下限）/ Windows 11
- Rust 工具链（stable）

## 构建与运行

```sh
cargo run --release
```

macOS 左键点击状态栏图标开关面板；Windows 左键点击托盘图标开关面板，
右键菜单可显示面板或退出（托盘图标默认在溢出区，可在任务栏设置中固定显示）。

打包 `.app` 与 DMG（需先将图标与背景图放入 `assets/`）：

```sh
scripts/bundle.sh                        # 生成 target/bundle/StatBar.app
scripts/make-dmg.sh StatBar.dmg          # 生成拖拽安装的 DMG
```

调试参数（启动即进入指定视图，便于开发时直接测试）：

| 参数 | 作用 |
|---|---|
| `--open-panel` | 启动即打开面板 |
| `--open-cpu` | 启动即进入 CPU 详情 |
| `--open-net` | 启动即进入网络详情 |
| `--open-disk` | 启动即进入磁盘详情 |
| `--open-speed` | 启动即进入测速 |
| `--open-settings` | 启动即进入设置 |

## 项目结构

```text
src/
├── main.rs              入口装配（应用、主题、语言、平台图标、点击桥接、调试参数）
├── platform.rs          平台小门面：系统版本串 / 打开链接 / 原生栈文案
├── app.rs               面板窗口生命周期：打开 / 定位 / 按视图联动高度 / 失焦收起
├── status_item.rs       【仅 macOS】菜单栏状态项：组合图标（CoreGraphics + CoreText）、点击桥接、采样定时器
├── tray.rs              【仅 Windows】托盘：图标软件渲染、点击与菜单桥接
├── sampler.rs           采样编排与数据模型（快照 / 历史 / 明细发布）
├── sampler/mac_metrics.rs   【仅 macOS】host_statistics64 / IOKit / proc_pid_rusage / nettop
├── sampler/win_metrics.rs   【仅 Windows】GetSystemTimes / GetPerformanceInfo / PDH / IO_COUNTERS
├── nettest.rs           【仅 macOS】网速测试（系统测速 + 多站点 curl 测速 + 实时速率采样）
├── thermal.rs           【仅 macOS】温度读取（HID 温度传感器，仅 CPU / 磁盘详情页采样）
├── i18n.rs              界面国际化：中文 / 英文，默认跟随系统语言
├── prefs.rs             设置持久化（macOS NSUserDefaults / Windows %APPDATA% 键值文件）
├── fmt.rs               数值格式化与速率单位换算
├── icons.rs             进程应用图标提取（用于进程明细）
└── ui/                  面板视图：主页、资源详情、测速、设置与主题三态（跨平台复用）
```

`scripts/` 为打包脚本（`bundle.sh` 生成 `.app`，`make-dmg.sh` 生成 DMG），`assets/` 存放应用图标与 DMG 背景图。

## 贡献

欢迎提交 Issue 与 Pull Request。开发约定、代码分层与平台注意事项见 [CONTRIBUTING.md](CONTRIBUTING.md) 与 [AGENTS.md](AGENTS.md)。

## 路线图

- 打包 `.app`（LSUIElement）、SMAppService 开机自启、签名与公证分发
- Windows 打包（exe / 安装器）与开机自启
- 打磨：鼠标按下即开、状态栏迷你图增强

## 许可证

[MIT](LICENSE) © 2026 dsjerry
