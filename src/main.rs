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
//!
//! 运行：cargo run --release
//! 调试：--open-panel / --open-settings / --open-cpu / --open-net / --open-disk / --open-speed

#[cfg(target_os = "macos")]
mod status_item;
#[cfg(target_os = "windows")]
mod tray;

mod app;
mod fmt;
mod i18n;
mod icons;
mod platform;
mod prefs;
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

fn main() {
    let t0 = Instant::now();
    let app = gpui_kit::application()
        // 托盘常驻应用：面板收起后不能退出进程（非 macOS 平台默认最后一个窗口
        // 关闭即退出，见 gpui 的 QuitMode::Default）；退出只走托盘菜单的显式 quit
        .with_quit_mode(gpui_kit::QuitMode::Explicit)
        .with_assets(gpui_kit::assets::AllAssets);
    eprintln!("[statbar] platform 初始化: {:?}", t0.elapsed());

    app.run(move |cx: &mut App| {
        eprintln!("[statbar] gpui run 回调: {:?}", t0.elapsed());
        gpui_kit::init(cx);
        // 主题外观：恢复持久化的选择并应用（默认跟随系统，亮 / 暗可在设置切换）
        i18n::init();
        fmt::init_speed_unit();
        ui::init_theme(cx);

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
                    PanelCmd::Toggle => {
                        let _ = cx.update(|app| app::toggle_panel(app));
                    }
                    PanelCmd::Quit => {
                        let _ = cx.update(|app| app.quit());
                    }
                }
            }
        })
        .detach();

        // 调试：延迟打开面板并可选切换到指定视图
        let args: Vec<String> = std::env::args().collect();
        let want = |name: &str| args.iter().any(|a| a == name);
        let target = if want("--open-cpu") {
            Some(View::Detail(Resource::Cpu))
        } else if want("--open-net") {
            Some(View::Detail(Resource::Network))
        } else if want("--open-speed") {
            Some(View::SpeedTest)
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
