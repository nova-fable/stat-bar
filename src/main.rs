//! StatBar — 桌面常驻系统监视器：macOS 菜单栏 / Windows 托盘，实时显示 CPU / 内存 / 网速。
//!
//! 模块划分：
//! - `status_item`（macOS）/ `tray`（Windows）：常驻图标（组合图标绘制、点击桥接、采样定时器）
//! - `platform`：平台小门面（系统版本 / 打开链接 / 原生栈文案）
//! - `sampler`：系统采样与明细数据发布（平台数据源在 `sampler/mac_metrics`、`sampler/win_metrics`）
//! - `app`：面板窗口生命周期（打开 / 定位 / 按视图联动高度）
//! - `ui`：面板视图（主页 / 资源详情 / 设置）与主题外观三态
//! - `prefs`：设置持久化（底色 / 透明度 / 主题外观 / 语言 / 速率单位选择）
//! - `nettest`（macOS）/ 同名空实现（其他平台）：测速（总带宽 + 多站点）
//! - `thermal`（macOS）/ 同名空实现（其他平台）：温度读取（HID 温度传感器）
//! - `ports`：本机 TCP 监听端口枚举（按需调用）
//! - `disk_scan`：磁盘大目录按需后台扫描（Top N，可取消）
//!
//! 运行：cargo run --release
//! 调试：--open-panel / --open-settings / --open-cpu / --open-mem / --open-net / --open-disk / --open-speed
//! 数据出口：--dump-json [--ticks N]（采 N 轮后把快照与历史以 JSON 打到 stdout 并退出，不启动界面）
//! 开机自启：--autostart [on|off]（设置或查询当前用户的开机自启，然后退出）

#[cfg(target_os = "macos")]
mod status_item;
#[cfg(target_os = "windows")]
mod tray;

mod alert;
mod app;
mod autostart;
mod disk_scan;
mod fmt;
mod i18n;
mod icons;
mod platform;
mod ports;
mod prefs;
mod process_ctl;
mod sampler;
// 测速 / 温度是 macOS 专有能力：其他平台挂同名空实现，UI 层照常调用、不写 cfg
#[cfg(target_os = "macos")]
#[path = "nettest.rs"]
mod nettest;
#[cfg(not(target_os = "macos"))]
#[path = "nettest_stub.rs"]
mod nettest;
#[cfg(target_os = "macos")]
#[path = "thermal.rs"]
mod thermal;
#[cfg(not(target_os = "macos"))]
#[path = "thermal_stub.rs"]
mod thermal;
mod ui;

use std::time::Instant;

use gpui_kit::App;

use app::PanelCmd;
use ui::{Resource, View};

/// `--dump-json [--ticks N]`：无界面采样 N 轮（默认 2 轮，首轮为 CPU 差分基线），打印 JSON 后退出
fn dump_json(args: &[String]) {
    // 读取持久化设置（告警等）；CLI 采样只输出数据，不允许弹出系统通知
    prefs::init_runtime();
    prefs::suppress_alert_delivery();
    let ticks = args
        .iter()
        .position(|a| a == "--ticks")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(2)
        .max(1);
    for i in 0..ticks {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(sampler::TICK_SECS));
        }
        sampler::tick();
    }
    println!(
        "{}",
        sampler::dump_json(
            &sampler::snapshot(),
            &sampler::hist(),
            &sampler::core_usage(),
            &sampler::volumes()
        )
    );
}

/// `--autostart [on|off]`：无参数打印开机自启状态，带参数设置后退出（不启动界面）
fn autostart_cli(args: &[String]) {
    let on = match args.get(1).map(String::as_str) {
        None => {
            // CLI 查询直接探测真实状态并刷新缓存（用户可能手动改过注册表 / plist）
            println!(
                "autostart: {}",
                if autostart::refresh_cache() {
                    "on"
                } else {
                    "off"
                }
            );
            return;
        }
        Some("on") => true,
        Some("off") => false,
        Some(_) => {
            eprintln!("用法 / usage: --autostart [on|off]");
            return;
        }
    };
    match autostart::set_enabled(on) {
        Ok(()) => println!("autostart: {}", if on { "on" } else { "off" }),
        Err(e) => eprintln!("autostart failed: {e}"),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--dump-json") {
        dump_json(&args);
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--autostart") {
        autostart_cli(&args[i..]);
        return;
    }
    let t0 = Instant::now();
    let app = gpui_kit::application()
        // 托盘常驻应用：面板收起后不能退出进程（非 macOS 平台默认最后一个窗口
        // 关闭即退出，见 gpui 的 QuitMode::Default）；退出只走托盘菜单的显式 quit
        .with_quit_mode(gpui_kit::QuitMode::Explicit)
        .with_assets(gpui_kit::assets::AllAssets);

    app.run(move |cx: &mut App| {
        gpui_kit::init(cx);
        // 主题外观：恢复持久化的选择并应用（默认跟随系统，亮 / 暗可在设置切换）
        i18n::init();
        fmt::init_speed_unit();
        ui::init_theme(cx);
        prefs::init_runtime();
        if let Some(i) = prefs::load_hist_window() {
            sampler::set_hist_window(i);
        }

        // 桥接循环：收到图标点击事件 → 在 GPUI 主线程切换面板。空闲时零唤醒。
        let (tx, rx) = async_channel::unbounded::<PanelCmd>();
        #[cfg(target_os = "macos")]
        {
            // macOS：NSStatusItem 内部启动 NSTimer 采样 + 图标重绘
            status_item::setup(t0);
            status_item::set_click_channel(tx);
        }
        #[cfg(target_os = "windows")]
        {
            // Windows：托盘 + gpui 前台任务采样循环（主线程语义与 NSTimer 等价）
            tray::setup(t0);
            tray::set_cmd_channel(tx);
            // 立即采样并刷新一次（与 macOS 对齐），避免托盘图标 / tooltip 前 2s 显示零值占位
            sampler::tick();
            tray::refresh();
            cx.spawn(async move |cx| loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs_f64(sampler::TICK_SECS))
                    .await;
                sampler::tick();
                tray::refresh();
            })
            .detach();
        }

        cx.spawn(async move |cx| {
            while let Ok(cmd) = rx.recv().await {
                match cmd {
                    PanelCmd::Toggle => cx.update(app::toggle_panel),
                    PanelCmd::Open(view) => cx.update(|app| app::open_view(app, view)),
                    PanelCmd::Quit => {
                        // 统一退出清理：中止测速子进程 + 释放视图资源（明细枚举 / 温度线程）
                        app::shutdown_runtime();
                        cx.update(|app| app.quit());
                    }
                }
            }
        })
        .detach();

        // 调试：延迟打开面板并可选切换到指定视图
        let want = |name: &str| args.iter().any(|a| a == name);
        let target = if want("--open-cpu") {
            Some(View::Detail(Resource::Cpu))
        } else if want("--open-mem") {
            Some(View::Detail(Resource::Memory))
        } else if want("--open-net") {
            Some(View::Detail(Resource::Network))
        } else if want("--open-speed") {
            if nettest::SUPPORTED {
                Some(View::SpeedTest)
            } else {
                eprintln!(
                    "--open-speed 仅 macOS 支持，已忽略 / --open-speed is only supported on macOS, ignored"
                );
                None
            }
        } else if want("--open-disk") {
            Some(View::Detail(Resource::Disk))
        } else if want("--open-settings") {
            Some(View::Settings)
        } else {
            None
        };
        if want("--open-panel") || target.is_some() {
            app::debug_open(cx, target);
        }
    });
}
