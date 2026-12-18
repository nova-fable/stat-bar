# StatBar

**中文** | [English](README.en.md)

[![CI](https://github.com/nova-fable/stat-bar/actions/workflows/ci.yml/badge.svg)](https://github.com/nova-fable/stat-bar/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

桌面常驻系统监视器：macOS 菜单栏 / Windows 托盘常驻显示 CPU / 内存 / 网速，点击弹出面板查看实时数据与明细。

当前版本：**0.6.0**。

## 功能

- **状态栏 / 托盘**：常驻组合图标，显示项可配置（CPU 趋势 / 内存条 / 网速 / 磁盘 IO / CPU 百分比文字 / 内存百分比文字，至少保留一项）；悬停提示显示当前快照摘要（含温度读数时一并显示）；右键菜单可直接打开 CPU / 内存 / 网络 / 磁盘详情、设置，或显示/隐藏面板、退出
- **面板**：CPU、内存、网络、磁盘四张资源卡，点击进入详情视图（大图趋势、峰值标注、明细列表）
- **趋势与历史**：趋势图带峰值标注；历史窗口可选 2 / 10 / 30 分钟，切换视图不丢历史
- **CPU 详情**：用户态 / 系统态拆分、每核利用率条带、热压力等级（仅 macOS）、芯片 die 温度（仅 macOS）
- **内存详情**：内存压力等级（macOS 内核压力 / Windows 提交余量）、交换空间（仅 macOS）、四段分类堆叠条
- **网络详情**：实时收发速率、应用网络占用（仅 macOS，nettop）/ 每网卡速率（Windows）、累计流量与每网卡明细、测速入口（macOS 支持总带宽与站点测速，Windows 支持站点测速）
- **磁盘详情**：读写速率蝶形图与峰值、磁盘卷容量、内置 SSD 的 NAND 温度（仅 macOS）、每进程磁盘 IO
- **进程明细**：按名称 / PID 搜索，按主指标 / 名称 / PID / 启动时长排序，关注置顶（关键词持久化），二次确认结束进程（先温和退出，未退出再询问强制结束；自身与系统关键进程禁止结束，不做批量结束）
- **阈值告警**：CPU 持续 ≥ 90% 超过 2 分钟、内存压力严重、磁盘剩余 < 10% 时发系统通知（macOS 通知 / Windows 托盘气泡），带去重与静默期；设置页可开关、调整各类阈值与持续时长并查看最近告警
- **开机自启**：设置页开关（macOS LaunchAgent / Windows 当前用户启动项），也可用 `--autostart [on|off]` 查询或设置
- **温度（仅 macOS）**：CPU 与磁盘详情页显示芯片 die 温度 / 内置 SSD 的 NAND 温度与温度趋势（Apple Silicon 无内存温度传感器）
- **测速**：macOS 提供总网速（半圆仪表盘实时显示测试中的速率，下行 / 上行 / 延迟 / 响应性）与多站点对比（GitHub、npm、镜像、crates.io 的首字节延迟与下载速度）；Windows 提供站点测速
- **后台测速**：测速不随面板收起而中断，只有点「停止」才中止；重开面板会回到正在跑的测试（总带宽测试仅 macOS）
- **速率单位**：字节每秒（MB/s）与比特每秒（Mbps）随时切换，测速前后都生效，选择会记住
- **按需诊断**：监听端口（仅面板/详情打开时按需读取）、磁盘占用扫描（用户显式触发、可取消）、电池信息、系统信息与诊断复制（一键复制版本/平台/采样栈信息）
- **应用聚合**：进程明细按应用合并同类进程（如浏览器辅助进程、Docker 相关进程），不额外采样
- **设置**：主题跟随系统 / 亮色 / 暗色，语言跟随系统 / 中文 / English，面板底色与透明度可调（亮暗两套底色分别记住），状态栏显示项、趋势窗口、告警配置、开机自启，设置持久化
- **低占用**：主视图不枚举进程；进程与网卡明细仅在详情视图打开时采样；端口查询、磁盘占用扫描等重操作按需触发，面板收起即释放

## 技术路线

UI 层用 GPUI（经 gpui-kit）渲染，跨平台复用；常驻图标与系统采样按平台分流：
macOS 走 objc2 / AppKit 状态栏 + host_statistics64 / IOKit / proc_pid_rusage / nettop，
Windows 走 tray-icon 托盘 + GetSystemTimes / GetPerformanceInfo / NtQuerySystemInformation（IO_COUNTERS 全盘与每核）/ GetProcessIoCounters。
两条路径在同一进程中运行：GPUI 接管主循环，常驻图标在其 run 回调中创建，
点击事件经 async-channel 桥接到 GPUI，空闲时零轮询。

实测（release，vmmap Physical footprint）：

| 状态 | 私有占用 | 启动 |
|---|---|---|
| 面板关闭（常态） | 约 16 MB | 状态栏就绪约 160 ms |
| 面板打开 | 约 31 MB（shader 加载瞬时峰值约 64 MB） | 首次打开约 390 ms（一次性） |

## 安装

**macOS**：从 [Releases](https://github.com/nova-fable/stat-bar/releases) 下载最新的 `StatBar-vX.Y.Z-macos-arm64.dmg`（当前为 `v0.6.0`），打开后将 StatBar 拖入 Applications。

当前版本仅做 ad-hoc 签名、未经 Apple 公证，首次打开时 macOS 会提示无法验证开发者。可以在 Finder 中右键 StatBar 选择「打开」；若仍被拦截，前往「系统设置 → 隐私与安全性」，点击「仍要打开」。

**Windows**：暂无预编译安装包，可自行构建；安装器脚本在 `scripts/windows/statbar.iss`（Inno Setup 6，默认版本 0.6.0），产物为 `target\installer\StatBar-0.6.0-setup.exe`。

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

macOS 左键点击状态栏图标开关面板，右键（或 control-click）弹出菜单；Windows 左键点击托盘图标开关面板，右键弹出菜单（托盘图标默认在溢出区，可在任务栏设置中固定显示）。两个平台的右键菜单都提供显示/隐藏面板、CPU / 内存 / 网络 / 磁盘详情、设置与退出。

打包 `.app` 与 DMG（需先将图标与背景图放入 `assets/`）：

```sh
scripts/bundle.sh                        # 生成 target/bundle/StatBar.app
scripts/make-dmg.sh StatBar.dmg          # 生成拖拽安装的 DMG
```

Windows 安装器（在 Windows 上，先构建 `.exe`）：

```bat
cargo build --release --locked
ISCC.exe /DMyAppVersion=0.6.0 scripts\windows\statbar.iss
```

调试参数（启动即进入指定视图 / 无界面导出 / 设置开机自启，便于开发与脚本化验证）：

| 参数 | 作用 |
|---|---|
| `--open-panel` | 启动即打开面板 |
| `--open-cpu` | 启动即进入 CPU 详情 |
| `--open-mem` | 启动即进入内存详情 |
| `--open-net` | 启动即进入网络详情 |
| `--open-disk` | 启动即进入磁盘详情 |
| `--open-speed` | 启动即进入测速（macOS 支持总带宽与站点测速，Windows 仅站点测速） |
| `--open-settings` | 启动即进入设置 |
| `--dump-json [--ticks N]` | 无界面采样 N 轮（默认 2）后输出 JSON 并退出 |
| `--autostart [on\|off]` | 查询或设置当前用户开机自启后退出 |

测试与检查（与 CI 一致）：

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked
cargo test --locked                            # 纯逻辑单测；温度传感器测试默认 ignored
cargo test --locked -- --skip thermal::tests   # CI 的 macOS job 过滤方式
```

## 项目结构

```text
src/
├── main.rs              入口装配（应用、主题、语言、平台图标、点击桥接、调试参数、无界面 CLI）
├── platform.rs          平台小门面：系统版本串 / 系统信息 / 打开链接 / 剪贴板 / 原生栈文案 / 刷新常驻图标
├── app.rs               面板窗口生命周期：打开 / 定位 / 按视图联动高度 / 失焦收起 / 退出清理
├── status_item.rs       【仅 macOS】菜单栏状态项：组合图标（CoreGraphics + CoreText）、左键与右键菜单桥接、tooltip、采样定时器
├── tray.rs              【仅 Windows】托盘：图标软件渲染、左键与右键菜单桥接、tooltip
├── ports.rs             本机 TCP 监听端口枚举（按需调用，无常驻轮询）
├── disk_scan.rs         磁盘大目录按需后台扫描（Top N，可取消）
├── alert.rs             阈值告警状态机（持续 / 去重 / 静默期）与系统通知派发
├── autostart.rs         开机自启（macOS LaunchAgent / Windows HKCU Run）
├── process_ctl.rs       结束进程后端（安全边界判定、温和退出与强制结束）
├── sampler.rs           采样编排与数据模型（快照 / 历史 / 明细发布）
├── sampler/mac_metrics.rs   【仅 macOS】host_statistics64 / host_processor_info / IOKit / proc_pid_rusage / nettop / sysctl
├── sampler/win_metrics.rs   【仅 Windows】GetSystemTimes / GetPerformanceInfo / NtQuerySystemInformation（IO_COUNTERS、每核）/ GetProcessIoCounters
├── nettest.rs           【仅 macOS】网速测试（系统测速 + 多站点 curl 测速 + 实时速率采样）
├── nettest_stub.rs      【非 macOS】测速同名实现桩（Windows 仅 curl 站点测速，总带宽测试不可用）
├── thermal.rs           【仅 macOS】温度读取（HID 温度传感器，仅 CPU / 磁盘详情页采样）
├── thermal_stub.rs      【非 macOS】温度同名空实现桩
├── i18n.rs              界面国际化：中文 / 英文，默认跟随系统语言
├── prefs.rs             设置持久化（macOS NSUserDefaults / Windows %APPDATA% 键值文件；含亮暗双槽底色）
├── fmt.rs               数值格式化与速率单位换算
├── icons.rs             进程应用图标提取（用于进程明细）
└── ui/                  面板视图：主页、资源详情、进程明细交互、测速、设置与主题三态（跨平台复用）
```

`scripts/` 为打包脚本（`bundle.sh` 生成 `.app`，`make-dmg.sh` 生成 DMG，`windows/statbar.iss` 为 Windows 安装器脚本），`assets/` 存放应用图标与 DMG 背景图。

## 贡献

欢迎提交 Issue 与 Pull Request。开发约定、代码分层与平台注意事项见 [CONTRIBUTING.md](CONTRIBUTING.md) 与 [AGENTS.md](AGENTS.md)。

## 路线图

- 签名与公证分发、`SMAppService` 迁移评估
- Windows 预编译安装包发布（当前提供 Inno Setup 脚本自行打包）
- 打磨：鼠标按下即开、状态栏迷你图增强

## 许可证

[MIT](LICENSE) © 2026 dsjerry
