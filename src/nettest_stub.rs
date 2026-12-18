//! 网速测试的非 macOS 实现（与 `nettest.rs` 同名同 API）。
//!
//! Windows 没有 `networkQuality`、也没有 `sysctl(NET_RT_IFLIST2)` 实时网卡计数，
//! 因此只保留 curl 多站点测速（延迟 / 吞吐）：整机总带宽测试不可用
//! （`BANDWIDTH_SUPPORTED == false`，UI 隐藏总网速卡；若仍调用 `start(Kind::Bandwidth)`，
//! 直接记录一条明确失败、不启动任何子进程）。站点测速的目标、curl 参数、输出解析、
//! 子进程排空与看门狗、`abort()` 语义与 macOS 实现保持一致。
//!
//! 子进程统一寄存在 `CHILD` 槽里：注册时在锁内复核生成号（防止迟到的旧线程误杀
//! 新一轮测试的子进程），中止时取出处决。curl 自带 `--max-time` 兜底，另有本模块的
//! 看门狗超时。全程只用 std（不引用任何 macOS 专属 crate），空闲时零子进程零线程。

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 单目标下载上限（秒）：连接 + 传输总时长，慢链路截断后仍保留已下载段的样本
const TARGET_TIMEOUT_SECS: u64 = 8;
/// 单目标看门狗上限（秒）：curl 自身 `--max-time` 之上的兜底
const TARGET_WATCHDOG_SECS: u64 = 15;
/// 创建子进程时不弹控制台窗口（CREATE_NO_WINDOW）：托盘应用拉起 curl 不应闪黑框
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// curl 丢弃正文的目标：Windows 的 NUL 设备（macOS 桩不编译，这里只服务非 macOS）
#[cfg(target_os = "windows")]
const NULL_DEVICE: &str = "NUL";
/// curl 丢弃正文的目标（非 Windows 平台回退）
#[cfg(not(target_os = "windows"))]
const NULL_DEVICE: &str = "/dev/null";

/// 本平台是否支持测速（UI 据此决定是否显示入口）：Windows 支持站点测速
pub const SUPPORTED: bool = true;

/// 本平台是否支持整机总带宽测试（networkQuality 仅 macOS 可用）：
/// UI 下一波据此隐藏总网速卡；当前仍可在窄卡片里看到失败提示
#[allow(dead_code)]
pub const BANDWIDTH_SUPPORTED: bool = false;

/// 测速目标：中英文显示名 / 下载地址（与 macOS 实现同表，保证两边口径一致）
/// 地址均为不可变的固定版本资源（发布 tag / 固定版本号），不用可变分支。
pub struct Target {
    pub zh: &'static str,
    pub en: &'static str,
    pub url: &'static str,
}

pub const TARGETS: [Target; 5] = [
    Target {
        zh: "GitHub",
        en: "GitHub",
        url: "https://github.com/jqlang/jq/archive/refs/tags/jq-1.7.1.tar.gz",
    },
    Target {
        zh: "GitHub Raw",
        en: "GitHub Raw",
        url: "https://raw.githubusercontent.com/torvalds/linux/v6.12/MAINTAINERS",
    },
    Target {
        zh: "npm 官方源",
        en: "npm registry",
        url: "https://registry.npmjs.org/typescript/-/typescript-5.6.3.tgz",
    },
    Target {
        zh: "npmmirror 镜像",
        en: "npmmirror",
        url: "https://registry.npmmirror.com/typescript/-/typescript-5.6.3.tgz",
    },
    Target {
        zh: "crates.io",
        en: "crates.io",
        url: "https://static.crates.io/crates/tokio/tokio-1.40.0.crate",
    },
];

/// 当前在跑的测试（同一时刻至多一个）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Bandwidth,
    Targets,
}

/// 失败原因（渲染时按当前语言本地化，与 macOS 实现同形）
#[derive(Clone, Copy, Debug)]
pub enum Fail {
    Timeout,
    Dns,
    Connect,
    Tls,
    Reset,
    Http(u16),
    Parse,
    Tool,
    Other(i32),
}

/// 单目标测量结果
#[derive(Clone, Copy, Debug)]
pub struct Metric {
    /// 首字节时间（ms，含 DNS / TCP / TLS / 服务端处理）
    pub ttfb_ms: f64,
    /// 正文吞吐（字节/秒，正文时长 = 总时长 − 首字节）
    pub bps: f64,
}

/// 单目标行状态
#[derive(Clone, Copy, Debug)]
pub enum RowState {
    Pending,
    Running,
    Done(Metric),
    Failed(Fail),
}

/// 整机测速结果（Windows 不产出，仅保持 State 结构一致）
#[derive(Clone, Copy, Debug)]
pub struct BandResult {
    pub down_bps: f64,
    pub up_bps: f64,
    pub rtt_ms: f64,
    pub rpm: f64,
}

#[derive(Clone)]
pub struct State {
    pub running: Option<Kind>,
    pub band: Option<BandResult>,
    pub band_fail: Option<Fail>,
    /// 与 `TARGETS` 等长；未开始测速时为空，渲染按 Pending 兜底
    pub rows: Vec<RowState>,
    /// 本轮开始时刻（显示已用秒数）
    pub started: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State {
    running: None,
    band: None,
    band_fail: None,
    rows: Vec::new(),
    started: None,
});

/// 实时速率（仪表盘数据源）：Windows 没有整机带宽测试，也不做网卡实时采样，
/// 恒为零；保留同名结构与 `live()` 让 UI 代码原样编译
#[derive(Clone, Copy, Debug, Default)]
pub struct Live {
    pub down_bps: f64,
    pub up_bps: f64,
    pub peak_down: f64,
}

static LIVE: Mutex<Live> = Mutex::new(Live {
    down_bps: 0.0,
    up_bps: 0.0,
    peak_down: 0.0,
});

/// 当前实时速率快照（本平台恒为零）
pub fn live() -> Live {
    *LIVE.lock().unwrap()
}

/// 生成号：start / abort 各递增一次，旧线程凭它识别自己已过期
static GEN: AtomicU64 = AtomicU64::new(0);

/// 当前受管子进程（供 abort 处决）
static CHILD: Mutex<Option<Child>> = Mutex::new(None);

/// 当前状态快照（克隆后返回，锁内不留引用）
pub fn state() -> State {
    STATE.lock().unwrap().clone()
}

/// 是否有测试在跑（测速视图据此加快刷新、面板重开时回到测速视图）
pub fn is_running() -> bool {
    STATE.lock().unwrap().running.is_some()
}

/// 启动一轮测试；已有测试在跑时忽略（UI 侧同时禁用按钮）。
/// `Kind::Bandwidth` 在 Windows 不可用：不启动任何子进程，直接记录明确失败
/// （复用 `Fail::Tool` 以免新增枚举变体破坏 UI 的穷尽 match，同时 stderr 记录真实原因）
pub fn start(kind: Kind) {
    let gen = {
        let mut st = STATE.lock().unwrap();
        if st.running.is_some() {
            return;
        }
        match kind {
            Kind::Bandwidth => {
                eprintln!("[statbar] Windows 不支持总带宽测试（networkQuality 仅 macOS 可用）");
                st.running = None;
                st.started = None;
                st.band = None;
                st.band_fail = Some(Fail::Tool);
                return;
            }
            Kind::Targets => {
                st.running = Some(kind);
                st.started = Some(Instant::now());
                st.band_fail = None;
                st.rows = vec![RowState::Pending; TARGETS.len()];
                GEN.fetch_add(1, Ordering::SeqCst) + 1
            }
        }
    };
    std::thread::spawn(move || run_targets(gen));
}

/// 中止当前测试：提升生成号（旧线程全部作废）、杀掉子进程、复位运行状态。
/// 只在两处调用——界面上的「停止」按钮与退出应用；切换视图 / 关闭面板不中止，
/// 测试会继续在后台跑完（见模块文档）。
pub fn abort() {
    GEN.fetch_add(1, Ordering::SeqCst);
    // 先取出处决，锁在语句结束即释放，随后才碰 STATE（避免嵌套持锁）
    let child = CHILD.lock().unwrap().take();
    if let Some(mut child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }
    *LIVE.lock().unwrap() = Live::default();
    let mut st = STATE.lock().unwrap();
    st.running = None;
    st.started = None;
    // 中止时停留在 Running 的行退回 Pending，避免界面卡在「测速中」
    for row in st.rows.iter_mut() {
        if matches!(row, RowState::Running) {
            *row = RowState::Pending;
        }
    }
}

/// 本轮线程是否仍然有效（生成号未变 = 没被中止 / 没被新一轮取代）
fn current(gen: u64) -> bool {
    GEN.load(Ordering::SeqCst) == gen
}

/// 注册子进程供 abort 处决；入槽前在锁内复核生成号——
/// 迟到的旧线程到此已过期，子进程就地杀掉、不入槽，避免误杀新一轮测试
fn register(child: Child, gen: u64) -> Option<u32> {
    let mut slot = CHILD.lock().unwrap();
    if GEN.load(Ordering::SeqCst) != gen {
        drop(slot);
        let mut child = child;
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    // 正常情况下槽应为空；残留的旧子进程一并清掉
    if let Some(mut old) = slot.take() {
        let _ = old.kill();
        let _ = old.wait();
    }
    let pid = child.id();
    *slot = Some(child);
    Some(pid)
}

enum Wait {
    /// 进程已退出：stdout / stderr / 退出码
    Exited(String, String, Option<i32>),
    Timeout,
    /// 生成号变化或子进程被中止取走：调用方不要写任何状态
    Stale,
}

type Reader = std::thread::JoinHandle<String>;

/// 给管道起读线程立即排空——若等进程退出后才读，子进程输出超过管道缓冲
/// （Windows 匿名管道默认仅 4KB）会阻塞在写端永不退出
fn spawn_reader<R: Read + Send + 'static>(pipe: Option<R>) -> Reader {
    std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_string(&mut buf);
        }
        buf
    })
}

fn drain(mut child: Child) -> (Child, Reader, Reader) {
    let out = spawn_reader(child.stdout.take());
    let err = spawn_reader(child.stderr.take());
    (child, out, err)
}

/// 等待已注册的子进程：每 100ms 检查过期与超时；退出后 join 读线程取输出。
/// 输出由读线程在进程运行期间持续排空，不存在管道写满互等的死锁。
fn wait(pid: u32, gen: u64, timeout: Duration, out: Reader, err: Reader) -> Wait {
    let deadline = Instant::now() + timeout;
    loop {
        if !current(gen) {
            return Wait::Stale;
        }
        if Instant::now() >= deadline {
            kill_if(pid);
            return Wait::Timeout;
        }
        let done = {
            let mut slot = CHILD.lock().unwrap();
            match slot.as_mut() {
                Some(c) if c.id() == pid => matches!(c.try_wait(), Ok(Some(_)) | Err(_)),
                // 子进程已被 abort 取走，或已被新一轮替换
                _ => return Wait::Stale,
            }
        };
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let status = {
        let mut slot = CHILD.lock().unwrap();
        match slot.take() {
            Some(mut child) if child.id() == pid => {
                let st = child.try_wait().ok().flatten();
                st.and_then(|s| s.code())
            }
            other => {
                *slot = other;
                // 进程不归我们了，输出仍由读线程在 EOF 后自然结束
                return Wait::Stale;
            }
        }
    };
    // 进程已退出，管道写端关闭，join 必然很快返回
    Wait::Exited(
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
        status,
    )
}

/// 处决指定子进程（仅当槽里仍是它）
fn kill_if(pid: u32) {
    let mut slot = CHILD.lock().unwrap();
    if slot.as_ref().map(|c| c.id()) == Some(pid) {
        if let Some(mut child) = slot.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ---------- 多目标站点：curl ----------

/// curl 可执行文件：优先系统自带的 `%SystemRoot%\System32\curl.exe`（Win10 1803+），
/// 缺失时回退到 PATH 里的 `curl`
#[cfg(target_os = "windows")]
fn curl_exe() -> std::ffi::OsString {
    if let Some(root) = std::env::var_os("SystemRoot") {
        let p = std::path::PathBuf::from(root)
            .join("System32")
            .join("curl.exe");
        if p.is_file() {
            return p.into_os_string();
        }
    }
    std::ffi::OsString::from("curl")
}

/// curl 可执行文件（非 Windows 回退）
#[cfg(not(target_os = "windows"))]
fn curl_exe() -> std::ffi::OsString {
    std::ffi::OsString::from("curl")
}

fn run_targets(gen: u64) {
    for (i, t) in TARGETS.iter().enumerate() {
        if !current(gen) {
            return;
        }
        set_row(gen, i, RowState::Running);
        let res = curl_one(t.url, gen);
        if !current(gen) {
            return;
        }
        set_row(
            gen,
            i,
            match res {
                Ok(m) => RowState::Done(m),
                Err(f) => RowState::Failed(f),
            },
        );
    }
    finish(gen);
}

fn set_row(gen: u64, i: usize, state: RowState) {
    let mut st = STATE.lock().unwrap();
    if current(gen) {
        if let Some(slot) = st.rows.get_mut(i) {
            *slot = state;
        }
    }
}

fn curl_one(url: &str, gen: u64) -> Result<Metric, Fail> {
    let mut cmd = Command::new(curl_exe());
    cmd.args([
        "-sS",
        "-L",
        "--connect-timeout",
        "5",
        "-o",
        NULL_DEVICE,
        // 首字节 / 总时长 / 正文大小 / 最终状态码
        "-w",
        "%{time_starttransfer} %{time_total} %{size_download} %{http_code}",
    ])
    .arg("--max-time")
    .arg(TARGET_TIMEOUT_SECS.to_string())
    .arg(url)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let child = cmd.spawn();
    let child = match child {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[statbar] 无法启动 curl: {e}");
            return Err(Fail::Tool);
        }
    };
    let (child, out_r, err_r) = drain(child);
    if !current(gen) {
        // 尚未入槽，直接处决本地子进程（读线程随 EOF 自然结束）
        let mut child = child;
        let _ = child.kill();
        let _ = child.wait();
        return Err(Fail::Tool);
    }
    let Some(pid) = register(child, gen) else {
        return Err(Fail::Tool);
    };
    match wait(
        pid,
        gen,
        Duration::from_secs(TARGET_WATCHDOG_SECS),
        out_r,
        err_r,
    ) {
        Wait::Stale => Err(Fail::Tool), // 调用方检查生成号后不会写入
        Wait::Timeout => Err(Fail::Timeout),
        Wait::Exited(out, err, code) => {
            let res = parse_curl(&out, code);
            if res.is_err() && !err.trim().is_empty() {
                eprintln!("[statbar] curl 失败: {}", err.trim());
            }
            res
        }
    }
}

/// 解析 curl `-w` 输出（`首字节 总时长 正文大小 状态码`）与退出码
fn parse_curl(stdout: &str, code: Option<i32>) -> Result<Metric, Fail> {
    let mut it = stdout.split_whitespace();
    let ttfb: f64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(-1.0);
    let total: f64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(-1.0);
    let size: u64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let http: u16 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    if ttfb < 0.0 || total < 0.0 {
        return Err(Fail::Parse);
    }
    if !(200..400).contains(&http) || ttfb <= 0.0 {
        return Err(curl_fail(code, http));
    }
    // 到达 --max-time 被截断但已有有效样本：正文吞吐照常计入
    let truncated_ok = code == Some(28) && size > 0;
    if code != Some(0) && !truncated_ok {
        return Err(curl_fail(code, http));
    }
    let body_time = (total - ttfb).max(0.0005);
    Ok(Metric {
        ttfb_ms: ttfb * 1000.0,
        bps: size as f64 / body_time,
    })
}

/// curl 退出码 / HTTP 状态码 → 失败原因
fn curl_fail(code: Option<i32>, http: u16) -> Fail {
    if (400..600).contains(&http) {
        return Fail::Http(http);
    }
    match code {
        Some(6) => Fail::Dns,
        Some(7) => Fail::Connect,
        Some(28) => Fail::Timeout,
        // TLS 各阶段错误（握手 / 证书 / 对端重置等）
        Some(35) | Some(51) | Some(53) | Some(60) | Some(77) | Some(82) | Some(83) | Some(90)
        | Some(91) => Fail::Tls,
        // 空响应 / 发送接收失败 / 传输中断——常见于连接被重置
        Some(52) | Some(55) | Some(56) | Some(18) | Some(23) => Fail::Reset,
        Some(c) => Fail::Other(c),
        None => Fail::Timeout,
    }
}

/// 本轮正常收尾（仅当未被中止 / 未被取代）
fn finish(gen: u64) {
    let mut st = STATE.lock().unwrap();
    if current(gen) {
        st.running = None;
        st.started = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全局测速状态串行锁：涉及 STATE 的用例不能并发
    fn serialize() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn parses_curl_metrics() {
        // 首字节 0.3s、总时长 1.3s、正文 1MB、HTTP 200 → 吞吐 = 1MB / 1.0s
        let m = parse_curl("0.3 1.3 1048576 200", Some(0)).unwrap();
        assert!((m.ttfb_ms - 300.0).abs() < 1e-6);
        assert!((m.bps - 1_048_576.0).abs() < 1.0);
    }

    #[test]
    fn curl_max_time_truncation_still_counts() {
        // code 28（到 --max-time）但已有正文样本 → 视为有效
        let m = parse_curl("0.2 8.0 2097152 200", Some(28)).unwrap();
        assert!(m.bps > 0.0);
    }

    #[test]
    fn curl_http_error_maps_status() {
        assert!(matches!(
            parse_curl("0.1 0.2 0 404", Some(0)),
            Err(Fail::Http(404))
        ));
    }

    #[test]
    fn curl_exit_codes_map_to_reasons() {
        assert!(matches!(curl_fail(Some(6), 0), Fail::Dns));
        assert!(matches!(curl_fail(Some(7), 0), Fail::Connect));
        assert!(matches!(curl_fail(Some(28), 0), Fail::Timeout));
        assert!(matches!(curl_fail(Some(35), 0), Fail::Tls));
        assert!(matches!(curl_fail(Some(56), 0), Fail::Reset));
        assert!(matches!(curl_fail(Some(99), 0), Fail::Other(99)));
        // HTTP 错误优先于退出码
        assert!(matches!(curl_fail(Some(0), 500), Fail::Http(500)));
    }

    #[test]
    fn curl_missing_fields_is_parse_error() {
        assert!(matches!(parse_curl("", Some(0)), Err(Fail::Parse)));
        assert!(matches!(parse_curl("garbage", Some(0)), Err(Fail::Parse)));
    }

    #[test]
    fn curl_executable_is_resolvable() {
        // Windows：System32\curl.exe 存在时用它，否则回退 PATH 的 curl；两者都非空
        let exe = curl_exe();
        assert!(!exe.is_empty());
        let text = exe.to_string_lossy();
        assert!(
            text == "curl" || text.to_ascii_lowercase().ends_with("curl.exe"),
            "意外的 curl 路径: {text}"
        );
    }

    #[test]
    fn bandwidth_is_reported_unsupported_without_spawning() {
        let _serial = serialize();
        abort();
        start(Kind::Bandwidth);
        let st = state();
        assert!(st.running.is_none(), "总带宽测试不应进入运行态");
        assert!(st.band.is_none());
        assert!(matches!(st.band_fail, Some(Fail::Tool)));
        // 再次启动站点测速不受影响（状态已复位）
        abort();
    }

    /// 真实网络端到端（Windows 手动触发：cargo test -- --ignored）：
    /// 跑完一轮站点测速，断言每行都有终态
    #[test]
    #[ignore = "hits the network; run manually on Windows"]
    fn targets_run_to_completion() {
        let _serial = serialize();
        abort();
        start(Kind::Targets);
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let st = state();
            if st.running.is_none() {
                assert_eq!(st.rows.len(), TARGETS.len());
                for (i, row) in st.rows.iter().enumerate() {
                    assert!(
                        matches!(row, RowState::Done(_) | RowState::Failed(_)),
                        "row {i} 未达终态: {:?}",
                        std::mem::discriminant(row)
                    );
                }
                return;
            }
            assert!(Instant::now() < deadline, "90s 未完成");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}
