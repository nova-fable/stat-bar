# AGENTS.md — StatBar 开发规范与约束

桌面常驻系统监视器：macOS 菜单栏 / Windows 托盘常驻图标，面板实时显示 CPU / 内存 / 网速。

## 技术栈

- **UI**：gpui-kit 0.10（GPUI 生态，`gpui_kit` 单一依赖门面），UI 层跨平台复用
- **macOS**：objc2 0.6（AppKit 绑定）；采样 sysinfo 0.33 + libc
  （host_statistics64：VM 分类内存 + CPU tick 差分；proc_pid_rusage：进程磁盘 IO；
  sysctl NET_RT_IFLIST2：测速实时网卡速率）
  + IOKit HID（IOHIDEventSystemClient：CPU / SSD 温度传感器，无需 root）
  + IOKit（块设备驱动注册表统计 → 磁盘读写速率，extern shim 同 CGBitmapContextCreate）
  + nettop 子进程（每进程网速）
- **Windows**：tray-icon 0.27（系统托盘，gpui 生态无托盘能力）+ windows 0.62
  （GetSystemTimes / GlobalMemoryStatusEx / GetPerformanceInfo /
  NtQuerySystemInformation(SystemProcessInformation) 汇总 IO_COUNTERS 作全盘磁盘 IO /
  GetProcessIoCounters 每进程 IO / NtQuerySystemInformation(SystemProcessorPerformanceInformation)
  每核 / SHGetFileInfo 进程图标）；毛玻璃为 gpui Blurred（DWM Acrylic）
- **目标**：macOS 27+ aarch64（HUD 应用，Accessory 无 Dock 图标）；
  Windows 10 1809+ x64（Acrylic 下限；托盘应用）

## 目录结构

```
src/
├── main.rs              入口装配（application/主题外观/平台图标/点击桥接/调试参数/无界面 CLI）
├── platform.rs          平台小门面：系统版本串/系统信息/打开链接/剪贴板/原生栈文案/刷新常驻图标
├── app.rs               面板窗口生命周期：打开/定位/按视图联动高度/失焦收起（内含平台分支）
├── status_item.rs       【仅 macOS】菜单栏状态项：组合图标绘制(CG+CoreText)/左键与右键菜单桥接/tooltip/采样定时器
├── tray.rs              【仅 Windows】托盘：图标软件渲染(image)/左键与右键菜单桥接/tooltip/失焦竞态记录
├── ports.rs             本机 TCP 监听端口枚举（按需调用，无常驻轮询）
├── disk_scan.rs         磁盘大目录按需后台扫描（Top N，可取消）
├── alert.rs             阈值告警状态机（持续时长/去重/静默期，纯逻辑）+ 平台通知派发
├── autostart.rs         开机自启（macOS LaunchAgent plist / Windows HKCU Run 值）
├── process_ctl.rs       结束进程后端（安全边界判定；macOS SIGTERM/SIGKILL / Windows WM_CLOSE/TerminateProcess）
├── sampler.rs           采样编排与数据模型（快照/历史/明细发布，平台无关）
├── sampler/
│   ├── mac_metrics.rs   【仅 macOS】host_statistics64/host_processor_info/IOKit/proc_pid_rusage/nettop/sysctl
│   └── win_metrics.rs   【仅 Windows】GetSystemTimes/GetPerformanceInfo/NtQuerySystemInformation(IO_COUNTERS、每核)/GetProcessIoCounters
├── nettest.rs           【仅 macOS】网速测试（networkQuality 总带宽 + curl 多站点 + 实时速率采样）
├── nettest_stub.rs      【非 macOS】测速同名实现桩（Windows 仅 curl 多站点测速，BANDWIDTH_SUPPORTED=false）
├── thermal.rs           【仅 macOS】温度读取（HID 传感器：CPU die / SSD NAND，后台线程发布）
├── thermal_stub.rs      【非 macOS】温度同名空实现桩（恒返回 None，不编造数值）
├── prefs.rs             设置持久化（macOS NSUserDefaults / Windows %APPDATA% 键值文件；含亮暗双槽底色）
├── i18n.rs              界面国际化：中文/英文（跟随系统语言，按平台读取）
├── icons.rs             进程应用图标提取（macOS NSWorkspace / Windows SHGetFileInfo）
├── fmt.rs               数值格式化与速率单位换算
└── ui/                  面板视图（跨平台，不 import 任何平台 crate）
    ├── mod.rs           PanelView 根视图 + View/Resource 状态机 + 主题三态/亮暗双槽底色 + 共享部件
    ├── home.rs          主视图（三张资源卡 + 累计流量 + 电池徽章）
    ├── detail.rs        资源详情视图（大图 + 明细列表 + 监听端口/磁盘扫描/温度趋势等）
    ├── procs.rs         进程明细交互（搜索/排序/应用聚合/关注置顶/二次确认结束，只消费已采样明细）
    ├── speedtest.rs     测速视图（半圆仪表盘 + 站点测速卡 + 单位切换；Windows 仅站点测速）
    └── settings.rs      设置视图（外观/语言/显示项/趋势窗口/告警配置与最近告警/开机自启/系统信息与诊断/版本与框架信息）
```

改动代码时遵守现有分层：**采样逻辑进 `sampler`（平台数据源进对应 `*_metrics`），
测速进 `nettest`，温度进 `thermal`，告警判定进 `alert`，开机自启进 `autostart`，
结束进程进 `process_ctl`，平台壳层进 `status_item`（macOS）/`tray`（Windows），
窗口管理进 `app`，视图进 `ui`。不要把逻辑塞回 main.rs；
`ui/` 里不允许出现 objc2/windows crate 的 import。**

平台差异统一走 `#[cfg(target_os = ...)]` 双轨：macOS 路径的行为尽量原样保留
（它是实测调校过的基线），Windows 分支对齐语义即可。数据口径差异通过
`sampler::mem_segments`（内存分类文案/配色）这类平台化发布函数吸收，
UI 层不做 cfg。**纯 macOS 能力的模块（`nettest` / `thermal`）整体在 `main.rs`
里按平台 cfg 挂载：非 macOS 提供同名空实现桩**，UI 层照常调用即可。

## 组件、样式、动画：优先使用 gpui-kit

**硬性约束：能用 gpui-kit 组件库实现的，必须用组件库，不要手搓近似品。**

- 主题色一律取主题令牌（`cx.theme().group_box / border / muted_foreground / popover / foreground`），
  禁止手写近似色值冒充主题色；品牌数据色（CPU 蓝 / 内存绿 / 收发青橙）例外，用 `rgb()`
- 动画优先用库内建：`Collapsible`（弹簧展开）、`Progress`（加载动画）、图表 `appear`；
  自己实现的动效需说明为什么库内没有
- 常用组件对照：开关 `Switch`、按钮 `Button` + `ButtonVariants`、图标 `Icon` +
  `assets::IconName`（Lucide 全目录）、图表 `chart::LineChart`、键帽 `Kbd`、
  分段选择 `TabBar::segmented()` + `Tab`（主题模式三态用）
- 视图切换用 `PanelView::apply_view` + `app::set_panel_frame`，不要在卡内原地展开
- 半圆仪表盘用手绘（`canvas` + `PathBuilder`）：`ProgressCircle` 是固定 360° 的 0–100
  环，没有刻度 / 指针 / 峰值标记、也表达不了按峰值自适应的量程；理由与磁盘蝶形图相同

## 资源占用约束（常驻应用，不可妥协）

- **进程/网卡明细枚举只在详情视图打开时进行**（`sampler::ACTIVE` 控制），
  主视图绝不枚举进程
- `System::new()` 而非 `new_all()`（后者枚举全部进程，内存翻倍）
- CPU 使用率是两次刷新的差分：详情页首帧全零，`ACTIVE_TICKS >= 2` 才发布列表
- 空闲行为目标：一个 2s 定时器 + 微秒级采样 + 零 GPU/额外进程
- Windows 网络明细是**网卡级速率**（sysinfo），无每进程口径——每进程网速需要
  ETW，常驻开销不可接受，不要轻意引入
- 测速是唯一例外：仅在用户点「开始测速」期间存在子进程 + 0.4s 采样线程，
  测试结束或被「停止」后立即消失；空闲时绝不驻留
- 温度采样线程同样按需：只在 **CPU / 磁盘详情页** 打开时运行，3s 一轮
- 磁盘卷容量检查不进 2s 高频路径：每 `alert::DISK_CHECK_TICKS`（30 轮 ≈ 60s）读一次
- 阈值告警状态机是纯逻辑（按采样轮次计时），不额外起线程；系统通知只在越线时发一次
- 进程搜索 / 排序 / 关注置顶只过滤已采样明细，不触发额外枚举；结束进程只在用户
  二次确认后调用 `process_ctl`
- 按需重功能（监听端口、磁盘占用扫描、电池 / 应用聚合等）同样必须遵守：仅在对应
  详情页或用户显式触发时运行、可取消，面板收起即释放，不常驻轮询
- **面板收起必须释放视图资源**：`ui::release_view_resources()`（复位 `sampler::ACTIVE`
  + 停温度线程）。`ACTIVE` 只由视图切换复位，面板收起若不显式复位，
  nettop 监视线程会一直轮询下去（进程明细也继续枚举）

## 平台陷阱（都是实测踩过的，别再踩）

**objc2 / AppKit**
- NSStatusBar 不保留 status item 强引用——`Retained<NSStatusItem>` 必须长期持有
- `setAttributedStringValue` 在状态栏按钮上静默不生效（macOS 27 实测）——
  菜单栏文字样式用 `button.setFont(monospacedDigit)` 实现
- 状态栏窗口在布局完成前 frame 退化（如 122x0）——定位前检查并回退
- 经典 `CGBitmapContextCreate` 不在 objc2-core-graphics 绑定里，用 extern "C" shim 声明
- 状态栏 tooltip 用 `button.setToolTip`（需缓存上次字符串，相同则跳过）；右键菜单用
  `button.sendActionOn(LeftMouseUp | RightMouseUp)` 把右键也送进 action，action 内用
  `NSApp.currentEvent` 的事件类型 / `Control` 修饰键区分左键 toggle 与右键菜单：每次弹出前
  按当前语言重建 `NSMenu`（需 Cargo.toml 的 `NSMenu` / `NSMenuItem` features）

**CoreText**
- macOS 27 的 CoreText.tbd 不导出 `CTLineGetWidth`——行宽用
  `CTLine::typographic_bounds` 拿
- 菜单栏百分比文字项与图形项共用缓存的 17px 等宽字体；宽度按实测 CTLine 宽度累加，
  单行基线 22（两行堆叠基线 30 / 10）

**测速（nettest）**
- `networkQuality -c` 只在结束时输出一次 JSON，过程内没有速率——仪表盘的实时值
  必须另起线程采样网卡计数
- **别用 sysinfo 的 `Networks` 做实时速率**：macOS 上读到的计数明显滞后，实测同一
  时刻只有 netstat 的 0.1~0.5 倍、甚至整秒不动。用 `sysctl(NET_RT_IFLIST2)` 自读
  `if_msghdr2`（64 位 `ifm_data.ifi_ibytes/obytes`，与 netstat 同源），
  消息体按 `ifm_msglen` 前进、字段用 `read_unaligned` 取
- 汇总网卡流量要**排除 lo0**：本机代理会让同一条流量在回环上再走一遍，计入会翻倍
- 仪表盘的值与量程必须用**同一个除数**换算：`rate_parts` 对每个数值各自挑单位，
  直接混用会出现「值按 KB/s、量程按 MB/s」，指针位置全错
- 子进程输出必须由读线程**持续排空**再等待退出：等进程退出才读管道，输出超过
  64KB 管道缓冲就会互等卡死（`networkQuality` 的 JSON 实测已超 20KB）
- 测速**不随面板关闭而中止**：只有界面「停止」与退出应用调 `abort()`；
  重开面板时 `app::initial_view()` 会回到仍在跑的测速视图

**温度（thermal）**
- Apple Silicon 的温度传感器以 HID 事件服务暴露（`Product` 名为 "PMU tdie3"、
  "NAND CH0 temp" 等），经未公开但免权限的 `IOHIDEventSystemClient*` 读取；
  读不到时返回 `None`，界面不显示温度——**绝不编造数值**
- 一次完整枚举实测约 60ms（逐个服务同步取事件），不能放渲染路径或主线程 tick，
  必须后台线程采样后发布
- `PMU tcal` 是校准参考值（实测恒定 51.8°C）、`tdev*` 非芯片温度，都不能当 CPU 温度；
  CPU 取 `tdie*` 的最大值（实测随负载 50.6 → 59.4°C 再回落，可验证有效性）
- **没有内存温度传感器**：Apple Silicon 的 LPDDR 在封装内，HID 与 SMC 都不暴露，
  内存详情页因此不显示温度
- 面板高度常量是固定像素（以 `src/app.rs` 顶部的 `VIEW_*_H` 为准，当前：
  主页 744、设置 1680、内存详情 910、网络详情 1000、CPU 详情 1100、磁盘详情 1100、测速 713）；
  内容超出时由滚动容器兜底，但改动卡片布局后仍需在真机复测并同步常量
- 面板底色按亮/暗各存一槽（`prefs::skinBaseDark` / `skinBaseLight`，旧单槽 `skinBase`
  按底色极性迁移）：切换主题只在两槽间切换、不覆盖另一极性槽；改底色只写当前极性槽，
  改透明度只写 `skinAlpha`
- 硬件相关的温度测试依赖真实 Apple Silicon 传感器（CI 机器可能读不到），
  这类测试须标 `#[ignore]`；CI 用 `-- --skip thermal::tests` 只跑纯逻辑与跨平台单测

**gpui / gpui-kit**
- 主题默认 **Light**：启动必须显式应用外观——走 `ui::init_theme(cx)`
  （三态：跟随系统 `Theme::sync_system_appearance` / 亮 / 暗 `Theme::change`，
  并同步 `window.observe_window_appearance` 监听系统切换）
- Blurred 窗口背景的模糊层（NSVisualEffectView，UnderWindowBackground 材质）自身
  alphaValue 恒为 1、近乎不透明：透明度调节必须同步设置模糊层 alphaValue
  （`app::sync_glass_alpha`）。注意它是 gpui 渲染视图（raw handle 的 ns_view）的
  **同层兄弟节点**，要从其 superview 开始遍历才能找到；磨砂强度映射为
  `(alpha - 0.3) / 0.7`（滑条下限时完全透明、100% 全磨砂）
- `application()` 默认不挂资产源——图标空白必须
  `application().with_assets(gpui_kit::assets::AllAssets)`
- `setContentSize` 锚定左上角：面板高度联动直接 `window.resize()` 即可，
  不要再做 origin 补偿（会双重偏移）
- Rust 死锁两种经典形态（都在本项目实测过）：
  1. render 巨型链式表达式中多处 `Mutex::lock()`——临时 guard 活到整条语句结束，
     同线程二次加锁即死锁 → 链式 UI 构建前先 clone 出数据
  2. `match *M.lock() { …分支内再 M.lock()… }`——scrutinee guard 活到 match 结束
     → 先取值绑定变量再 match
- `.id()` 来自 `InteractiveElement`、`.on_click()` 来自 `StatefulInteractiveElement`、
  `cx.new` 来自 `AppContext`——导入缺失时报"no method named"

**Windows / tray-icon / gpui Windows 后端**
- **退出模式**：非 macOS 平台 gpui 默认最后一个窗口关闭即退出进程
  （`QuitMode::Default`）——托盘常驻应用必须 `with_quit_mode(QuitMode::Explicit)`，
  退出走托盘菜单的显式 `App::quit()`（`PanelCmd::Quit` → `shutdown_runtime` → quit；
  macOS 右键菜单退出也走同一通道和清理路径）
- 托盘右键菜单项需长期持有 `MenuItem` 句柄：语言切换时逐项 `set_text` 原地刷新；
  菜单「打开某视图」发 `PanelCmd::Open(View)` 走 `app::open_view`，不走 `recent_deactivation`
  豁免（点菜单会导致面板先失焦收起，命令到达后仍须按目标视图重新打开）
- **高度联动**：`window.resize` 是异步 SetWindowPos 且锚定旧原点——需要同时
  改位置时（面板底边锚任务栏、向上生长）不要与它混用（会互相覆盖），
  绕过它用一次 SetWindowPos 设 (x, y, w, h)（`app::set_panel_frame_win`），
  gpui 经 WM_WINDOWPOSCHANGED / WM_SIZE 感知变化。
  **注意 gpui 客户区比外层窗口矩形小一圈**（不可见 resize 边框
  `WindowBorderOffset`，`window.resize` 内部经 `calculate_window_rect` 补偿）——
  自己 SetWindowPos 直设外层矩形时必须量出当前「客户区屏幕矩形 − 外层矩形」
  的边框宽度并外扩，否则客户区矮十几像素、视图底部被裁（实测踩过）
- **托盘句柄**必须长期持有（thread_local，主线程）：Windows 上 drop `TrayIcon`
  会立即移除图标（同 macOS 状态项强引用陷阱）；且 `TrayIcon` 非 Send（内部 Rc），
  只在主线程访问
- `SetWindowCompositionAttribute` 是未文档化 API，**不在 user32.lib 导入库内**——
  静态 extern 声明链接期报 LNK2019，必须 LoadLibrary + GetProcAddress 动态解析
  （`app::resolve_set_window_composition_attribute`）
- **PDH 不可依赖**：perflib 性能计数器数据库在部分机器上损坏
  （`PdhOpenQueryW` 直接失败，实测 0xC0000BBD）——全盘磁盘 IO 用
  `NtQuerySystemInformation(SystemProcessInformation)` 汇总 IO_COUNTERS
  （`win_metrics::system_io_counters`，单次内核调用，微秒级），
  按 `SYSTEM_PROCESS_INFORMATION` x64 布局偏移读取 IO 字节计数（读/写位于
  0xE8/0xF0，`NextEntryOffset` 在 0x00），字段用 `read_unaligned` 取；
  改偏移后必须在真机对比任务管理器磁盘读写验证
- **每核利用率**：`NtQuerySystemInformation(SystemProcessorPerformanceInformation)`
  每条 48 字节，IdleTime / KernelTime（含空闲）/ UserTime 在偏移 0/8/16；
  与总使用率同源校核（`core_mean_gap`）
- 托盘点击的竞态：点托盘图标会先让面板失焦（`WM_ACTIVATE` → 收起）、
  点击事件随后才送达——不豁免的话面板永远关不上。解法是失焦时记录时刻，
  300ms 内的 Toggle 视为那次点击（`tray::recent_deactivation`），
  语义对应 macOS 的 `pointer_on_button` 豁免
- 托盘事件矩形是**物理像素**，gpui 的显示器边界是**逻辑像素**（物理/缩放）；
  `PlatformDisplay` trait 不暴露缩放比——用 `MonitorFromPoint` +
  `GetDpiForMonitor` 自算（`app::dpi_scale_at`）
- `WindowKind::PopUp` 在 Windows 是无边框 + 不进任务栏 + 置顶
  （WS_EX_TOOLWINDOW|TOPMOST），面板窗口选项直接复用；置顶无运行时 API，
  需要时经 HWND 调 SetWindowPos
- 毛玻璃：`WindowBackgroundAppearance::Blurred` 在 Windows 上是 Acrylic
  （Win10 1809+）；透明度滑条映射进 AccentPolicy 渐变 tint alpha
  （同一 frost 公式）
- 图标提取：`SHGetFileInfoW` 拿 HICON 后 `GetIconInfo` + `GetDIBits`（负高度
  自顶向下）解 RGBA；无 alpha 通道的旧图标（全 0 alpha）回退为不透明

## 调试

```sh
cargo run --release                    # 正常运行
cargo run --release -- --open-panel    # 启动即开面板
cargo run --release -- --open-cpu      # 启动即进 CPU 详情
cargo run --release -- --open-mem      # 启动即进内存详情
cargo run --release -- --open-net      # 启动即进网络详情
cargo run --release -- --open-disk     # 启动即进磁盘详情
cargo run --release -- --open-speed    # 启动即进测速（非 macOS 仅站点测速）
cargo run --release -- --open-settings # 启动即进设置
cargo run --release -- --dump-json [--ticks N]  # 无界面采样 N 轮（默认 2）输出 JSON 后退出
cargo run --release -- --autostart [on|off]     # 查询/设置当前用户开机自启后退出
```

调试参数集中在 `src/main.rs` 解析；`--ticks` 只与 `--dump-json` 配合使用。

面板冻结/卡死用 `sample <pid> 2 -file out.txt` 采样定位
（主线程卡在 `Mutex::lock` = 我们的自死锁，见上）。

本地检查命令：

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked
cargo test --locked                            # 纯逻辑单测；温度传感器测试默认 ignored
cargo test --locked -- --skip thermal::tests   # 与 CI 的 macOS job 一致
```

macOS 路径无法在 Windows 上编译验证——本地改完 macOS 相关代码后，
编译正确性由 CI（`ci.yml` 的 macOS job）兜底；Windows 路径本地
`cargo build --release --locked` 直接验证，macOS 上也可交叉静态验证：
`RC=/opt/homebrew/bin/x86_64-w64-mingw32-windres cargo check --tests --target x86_64-pc-windows-msvc`。
CI 会跑 `cargo fmt --all -- --check`（阻断）、`cargo clippy --all-targets --locked`、
`cargo test --locked` 与打包/构建步骤。

## 速率单位、温度历史与告警配置（0.6）

- 速率单位（`fmt::SpeedUnit`）区分字节每秒（1024 进制）与比特每秒（1000 进制，Mbps）；
  格式化与仪表盘量程必须走同一换算（`fmt::rate_parts` 的除数一致），不能混用
- 温度历史与 CPU / 内存 / 磁盘历史共用 `sampler::Hist` 与趋势窗口设置（2/10/30 分钟），
  历史只保留采样点，不额外轮询硬件；读不到温度时历史为空、界面不显示
- 告警配置的阈值与确认轮数集中在 `alert.rs` 顶部常量；`prefs` 持久化开关
  （后续可配置项同样落在 `prefs` 白名单键），状态机纯逻辑可单测
- 新能力（监听端口、磁盘占用扫描、电池、应用聚合、累计流量 / 每网卡明细、系统信息与
  诊断复制）遵循统一原则：按需触发 / 面板打开才采样、读不到不编造、平台差异通过
  `sampler` 发布函数或同名桩吸收，UI 层不 import 平台 crate
- 菜单栏 / 托盘显示项由 `prefs::StatusKind`（`Cpu/Mem/Net/Disk/CpuText/MemText`，位掩码
  `StatusItems`，至少保留一项）驱动：默认仅 CPU 趋势 + 内存条 + 网速，磁盘 IO 与文字项
  默认关闭；tooltip 中文字项与对应图形项共用同一数值、只输出一次
- `--dump-json` 的字符串字段一律经 `sampler::json_string` 转义（`"` `\` 与控制字符），
  不得用 Rust `{:?}` 代替（`\u{...}` 不是合法 JSON 转义）

## 风格

- 注释与文档一律中文，描述软件自身的功能，**不出现竞品名**
- 常量集中在使用模块顶部；调试参数一律走 `--xxx` flag，不留死代码开关
- 界面文案一律用 `i18n::tr("中文", "English")` 包裹，新增文案必须同时给出两种语言
