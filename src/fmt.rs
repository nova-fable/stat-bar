/// 数值格式化工具。
use std::sync::Mutex;

/// 速率单位族：字节每秒（B/s、MB/s）或比特每秒（bps、Mbps）。
/// 测速结果两种口径都常见——运营商与测速工具用比特，下载工具用字节，故可在测速视图切换。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SpeedUnit {
    Bytes,
    Bits,
}

impl SpeedUnit {
    /// 分段控件的展示顺序
    pub const ALL: [SpeedUnit; 2] = [Self::Bytes, Self::Bits];

    /// 分段控件标签（单位符号跨语言一致，无需翻译）
    pub fn label(self) -> &'static str {
        match self {
            Self::Bytes => "MB/s",
            Self::Bits => "Mbps",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|u| *u == self).unwrap()
    }

    pub fn from_index(ix: usize) -> Self {
        Self::ALL.get(ix).copied().unwrap_or(Self::Bytes)
    }
}

static SPEED_UNIT: Mutex<SpeedUnit> = Mutex::new(SpeedUnit::Bytes);

/// 当前速率单位（默认字节每秒，与主视图/详情页的既有口径一致）
pub fn speed_unit() -> SpeedUnit {
    *SPEED_UNIT.lock().unwrap()
}

/// 切换速率单位并持久化
pub fn set_speed_unit(unit: SpeedUnit) {
    *SPEED_UNIT.lock().unwrap() = unit;
    crate::prefs::save_speed_unit(unit);
}

/// 启动装配：恢复持久化的速率单位
pub fn init_speed_unit() {
    if let Some(unit) = crate::prefs::load_speed_unit() {
        *SPEED_UNIT.lock().unwrap() = unit;
    }
}

/// 网速格式化：B/s / KB/s / MB/s 自适应
pub fn fmt_speed(bps: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    if bps >= MB {
        format!("{:.1} MB/s", bps / MB)
    } else if bps >= KB {
        format!("{:.0} KB/s", bps / KB)
    } else {
        format!("{:.0} B/s", bps)
    }
}

/// 速率换算到当前单位：返回 (数值, 单位符号, 除数)。
/// 除数把字节/秒换算到该符号的量纲——仪表盘必须用同一个除数换算当前值与量程，
/// 否则两者会落在不同量级（如值按 KB/s、量程按 MB/s），指针位置就错了。
/// 字节族按 1024 进制（文件尺寸惯例），比特族按 1000 进制（网络速率惯例）。
pub fn rate_parts(bytes_per_sec: f64, unit: SpeedUnit) -> (f64, &'static str, f64) {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    match unit {
        SpeedUnit::Bytes => {
            if bytes_per_sec >= GB {
                (bytes_per_sec / GB, "GB/s", GB)
            } else if bytes_per_sec >= MB {
                (bytes_per_sec / MB, "MB/s", MB)
            } else if bytes_per_sec >= KB {
                (bytes_per_sec / KB, "KB/s", KB)
            } else {
                (bytes_per_sec, "B/s", 1.0)
            }
        }
        SpeedUnit::Bits => {
            let bits = bytes_per_sec * 8.0;
            if bits >= 1e9 {
                (bits / 1e9, "Gbps", 1e9 / 8.0)
            } else if bits >= 1e6 {
                (bits / 1e6, "Mbps", 1e6 / 8.0)
            } else if bits >= 1e3 {
                (bits / 1e3, "Kbps", 1e3 / 8.0)
            } else {
                (bits, "bps", 1.0 / 8.0)
            }
        }
    }
}

/// 按当前单位格式化速率（入参为字节/秒）
pub fn fmt_rate(bytes_per_sec: f64) -> String {
    let (value, symbol, _) = rate_parts(bytes_per_sec, speed_unit());
    format!("{} {symbol}", fmt_quantity(value))
}

/// 数值缩写：≥100 取整，否则一位小数（仪表盘与列表上更整洁）
pub fn fmt_quantity(value: f64) -> String {
    if value >= 100.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

/// 仪表盘刻度上限：向上取 1 / 2 / 5 / 10 的整倍数，
/// 使指针在量程内留有余量、且量程本身是整齐可读的数值
pub fn nice_max(value: f64) -> f64 {
    if !(value > 0.0) {
        return 0.0;
    }
    let base = 10f64.powf(value.log10().floor());
    let mantissa = value / base;
    let step = if mantissa <= 1.0 {
        1.0
    } else if mantissa <= 2.0 {
        2.0
    } else if mantissa <= 5.0 {
        5.0
    } else {
        10.0
    };
    step * base
}

/// 延迟格式化：毫秒自适应（<1s 显示 ms，≥1s 显示 s）
pub fn fmt_delay(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{:.1} s", ms / 1000.0)
    } else {
        format!("{:.0} ms", ms)
    }
}

/// 进程运行时长：按量级取两段（如 3d 4h / 2h 15m / 15m 03s / 42s）
pub fn fmt_uptime(secs: u64) -> String {
    let (d, h, m, s) = (
        secs / 86_400,
        secs % 86_400 / 3600,
        secs % 3600 / 60,
        secs % 60,
    );
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_rate_scales_by_1024() {
        let (v, sym, div) = rate_parts(512.0, SpeedUnit::Bytes);
        assert_eq!((v, sym, div), (512.0, "B/s", 1.0));
        let (v, sym, div) = rate_parts(2048.0, SpeedUnit::Bytes);
        assert_eq!((v, sym, div), (2.0, "KB/s", 1024.0));
        let (v, sym, div) = rate_parts(5.0 * 1024.0 * 1024.0, SpeedUnit::Bytes);
        assert_eq!((v, sym, div), (5.0, "MB/s", 1024.0 * 1024.0));
    }

    #[test]
    fn bit_rate_scales_by_1000() {
        // 100 Mbps = 12.5 MB/s（比特取十进制、字节取二进制）
        let (v, sym, _) = rate_parts(12.5 * 1024.0 * 1024.0, SpeedUnit::Bits);
        assert_eq!(sym, "Mbps");
        assert!((v - 104.8576).abs() < 1e-3, "got {v}");
    }

    #[test]
    fn bitrate_matches_bytes_conversion() {
        // 8 Mbps == 1 MB/s
        let (v, sym, _) = rate_parts(1.0 * 1024.0 * 1024.0, SpeedUnit::Bits);
        assert_eq!(sym, "Mbps");
        assert!((v - 8.388608).abs() < 1e-3, "got {v}");
    }

    /// 回归：量程与当前值必须落在同一量纲。
    /// 峰值 50 MB/s、当前值 255 KB/s 时，按量程的符号换算当前值应得到 0.25 MB/s，
    /// 而不是把 255（KB/s 的数）直接和 50（MB/s 的量程）相比
    #[test]
    fn same_dial_shares_one_magnitude() {
        let (peak, symbol, div) = rate_parts(50.0 * 1048576.0, SpeedUnit::Bytes);
        assert_eq!(symbol, "MB/s");
        let scale = nice_max(peak);
        assert_eq!(scale, 50.0);
        let current = 255.0 * 1024.0 / div; // 当前值按量程的除数换算
        assert!((current - 0.249).abs() < 0.01, "got {current}");
        assert!(current / scale < 0.01);
    }

    #[test]
    fn nice_max_rounds_to_readable_steps() {
        assert_eq!(nice_max(64.0), 100.0);
        assert_eq!(nice_max(320.0), 500.0);
        assert_eq!(nice_max(7.0), 10.0);
        assert_eq!(nice_max(1.2), 2.0);
        assert_eq!(nice_max(0.0), 0.0);
        assert_eq!(nice_max(-5.0), 0.0);
    }

    #[test]
    fn uptime_keeps_two_most_significant_units() {
        assert_eq!(fmt_uptime(42), "42s");
        assert_eq!(fmt_uptime(3 * 60 + 3), "3m 03s");
        assert_eq!(fmt_uptime(2 * 3600 + 15 * 60), "2h 15m");
        assert_eq!(fmt_uptime(3 * 86_400 + 4 * 3600 + 59), "3d 4h");
    }

    #[test]
    fn quantity_switches_precision_at_100() {
        assert_eq!(fmt_quantity(9.876), "9.9");
        assert_eq!(fmt_quantity(321.4), "321");
    }
}
