//! 温度读取的非 macOS 空实现（与 `thermal.rs` 同名同 API）。
//!
//! 温度来自 Apple Silicon 的 HID 传感器，其他平台暂无对应实现；
//! 返回 `None` 时详情页不显示温度徽标（不编造数值）。

/// 一次采样得到的温度（摄氏度）；本平台恒为 `None`
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Temps {
    /// CPU（芯片 die 温度）
    pub cpu: Option<f64>,
    /// 内置 SSD 温度
    pub disk: Option<f64>,
}

/// 当前温度快照（本平台恒为空）
pub fn temps() -> Temps {
    Temps::default()
}

/// CPU 温度历史序列（本平台无传感器，恒为空）
#[allow(dead_code)] // 跨 worker 接口，UI 下一波接入
pub fn temps_history() -> Vec<f32> {
    Vec::new()
}

/// 启停温度采样：本平台无传感器，空实现
pub fn set_enabled(_on: bool) {}
