//! 网速测试：总带宽（networkQuality 子进程）与多目标站点延迟 / 吞吐（curl 子进程）。
//!
//! 两个测试都按需触发（仅测速视图的按钮可启动）、互斥运行——带宽测试会占满链路，
//! 同时测站点速度没有意义。测试在后台进行：切换视图、关闭面板都不影响，只有显式
//! `abort`（界面上的「停止」或退出应用）才会中止。带宽测试期间另起一个采样线程
//! 读网卡累计字节，为仪表盘提供实时速率（`networkQuality` 只在结束时输出一次结果，
//! 自身不提供过程中数据）。后台线程写静态状态，主线程渲染克隆读取，与 nettop 监视
//! 线程同一套发布模式；生成号 `GEN` 保证被中止的旧线程无法覆盖新一轮结果。
//!
//! 子进程统一寄存在 `CHILD` 槽里：注册时在锁内复核生成号（防止迟到的旧线程误杀
//! 新一轮测试的子进程），中止时取出处决。curl 自带 `--max-time` 兜底，
//! networkQuality 另有本模块的看门狗超时。

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 单目标下载上限（秒）：连接 + 传输总时长，慢链路截断后仍保留已下载段的样本
const TARGET_TIMEOUT_SECS: u64 = 8;
/// 单目标看门狗上限（秒）：curl 自身 `--max-time` 之上的兜底
const TARGET_WATCHDOG_SECS: u64 = 15;
/// 整机测速看门狗上限（秒）：networkQuality 正常约 35s 完成
const BAND_WATCHDOG_SECS: u64 = 90;
/// 带宽测试期间的实时采样间隔（秒）：仪表盘指针需要跟手，0.4s 下刷新开销可忽略
const LIVE_SECS: f64 = 0.4;

/// 本平台是否支持测速（UI 据此决定是否显示入口）
pub const SUPPORTED: bool = true;

/// 本平台是否支持整机总带宽测试（networkQuality）：UI 据此显示 / 隐藏总网速卡。
/// macOS 支持；Windows 只有 curl 站点测速，总带宽不可用。UI 下一波接入前先允许未使用。
#[allow(dead_code)]
pub const BANDWIDTH_SUPPORTED: bool = true;

/// 测速目标：中英文显示名 / 下载地址。
/// 地址均为注册表或仓库中不可变的固定版本资源（发布 tag / 固定版本号，版本发布后不会变更；
/// 不用可变分支如 master/main），单文件 0.3–4 MB：既能测出吞吐，又受 `--max-time`
/// 约束不会久等。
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

/// 失败原因（渲染时按当前语言本地化）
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

/// 整机测速结果
#[derive(Clone, Copy, Debug)]
pub struct BandResult {
    /// 下行 / 上行（比特/秒，networkQuality 口径）
    pub down_bps: f64,
    pub up_bps: f64,
    /// 空闲往返延迟（ms）
    pub rtt_ms: f64,
    /// 响应性（往返/分钟）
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

/// 带宽测试期间的实时速率（仪表盘数据源）：后台采样线程写、主线程渲染读。
/// 与 `BandResult` 不同，这里是整机网卡速率——测速期间即测试本身占用的带宽，
/// 用于过程中的指针反馈；最终结果仍以 networkQuality 的实测值为准。
#[derive(Clone, Copy, Debug, Default)]
pub struct Live {
    /// 下行 / 上行（字节/秒，指数平滑后的瞬时值，避免指针抖动）
    pub down_bps: f64,
    pub up_bps: f64,
    /// 下行峰值（字节/秒）：取平滑后瞬时值的最大值，供仪表盘量程与峰值标记使用；
    /// 用平滑值而非原始尖峰，避免偶发抖动把量程撑大
    pub peak_down: f64,
}

static LIVE: Mutex<Live> = Mutex::new(Live {
    down_bps: 0.0,
    up_bps: 0.0,
    peak_down: 0.0,
});

/// 当前实时速率快照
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

/// 启动一轮测试；已有测试在跑时忽略（UI 侧同时禁用按钮）
pub fn start(kind: Kind) {
    {
        let mut st = STATE.lock().unwrap();
        if st.running.is_some() {
            return;
        }
        st.running = Some(kind);
        st.started = Some(Instant::now());
        st.band_fail = None;
        match kind {
            Kind::Bandwidth => st.band = None,
            Kind::Targets => st.rows = vec![RowState::Pending; TARGETS.len()],
        }
    }
    if kind == Kind::Bandwidth {
        *LIVE.lock().unwrap() = Live::default();
    }
    let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    match kind {
        Kind::Bandwidth => std::thread::spawn(move || run_bandwidth(gen)),
        Kind::Targets => std::thread::spawn(move || run_targets(gen)),
    };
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
/// （macOS 64KB，networkQuality 的 JSON 可能超）会阻塞在写端永不退出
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

// ---------- 带宽测试期间的实时速率采样 ----------

/// 全部网卡累计收发字节（64 位计数，与 netstat 同源：sysctl NET_RT_IFLIST2）。
///
/// 不用 sysinfo 的 `Networks`：它在 macOS 上读到的计数明显滞后（实测同一时刻
/// 只有 netstat 的 0.1~0.5 倍，甚至整秒不动），指针会持续偏低。
/// 排除回环：本机代理会把同一条流量在 lo0 上再走一遍（客户端 ↔ 代理进程），
/// 计入会翻倍；真实流量在物理 / 隧道网卡上已经统计到了。
fn iface_totals() -> Option<(u64, u64)> {
    // SAFETY: 标准 sysctl 两步调用（先取长度再取数据）；路由消息按 ifm_msglen
    // 逐条前进，用 read_unaligned 读取（消息体 4 字节对齐，结构体是 packed(4)）
    unsafe {
        let mut mib = [
            libc::CTL_NET,
            libc::PF_ROUTE,
            0,
            0,
            libc::NET_RT_IFLIST2,
            0,
        ];
        let mut len: libc::size_t = 0;
        if libc::sysctl(
            mib.as_mut_ptr(),
            6,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        let mut buf = vec![0u8; len];
        if libc::sysctl(
            mib.as_mut_ptr(),
            6,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        buf.truncate(len);

        let (mut rx, mut tx) = (0u64, 0u64);
        let mut off = 0usize;
        let hdr_len = std::mem::size_of::<libc::if_msghdr>();
        while off + hdr_len <= buf.len() {
            // 每条路由消息都以 if_msghdr 开头：msglen(2) / version(1) / type(1) …
            let hdr: libc::if_msghdr =
                std::ptr::read_unaligned(buf.as_ptr().add(off).cast());
            let msglen = hdr.ifm_msglen as usize;
            if msglen == 0 {
                break;
            }
            if u16::from(hdr.ifm_type) == libc::RTM_IFINFO2 as u16 {
                let msg: libc::if_msghdr2 =
                    std::ptr::read_unaligned(buf.as_ptr().add(off).cast());
                // 接口名：按索引反查（避免解析消息尾部的 sockaddr）
                let mut name = [0 as libc::c_char; 16];
                if libc::if_indextoname(msg.ifm_index.into(), name.as_mut_ptr()).is_null() {
                    off += msglen;
                    continue;
                }
                let name = std::ffi::CStr::from_ptr(name.as_ptr()).to_string_lossy();
                if !name.starts_with("lo") {
                    rx += msg.ifm_data.ifi_ibytes;
                    tx += msg.ifm_data.ifi_obytes;
                }
            }
            off += msglen;
        }
        Some((rx, tx))
    }
}

/// 带宽测试期间按 `LIVE_SECS` 采样网卡速率写入 `LIVE`，供仪表盘实时显示。
/// 线程随测试结束（`stop`）或被中止（生成号变化）退出。
fn spawn_live_sampler(gen: u64, stop: std::sync::Arc<AtomicBool>) {
    std::thread::spawn(move || {
        // 上一轮 (时刻, 累计接收, 累计发送)
        let mut prev: Option<(Instant, u64, u64)> = None;
        // 指数平滑系数：0.4s 采样的原始值抖动明显，指针需要跟手但不抽搐
        const ALPHA: f64 = 0.4;
        loop {
            if stop.load(Ordering::SeqCst) || !current(gen) {
                break;
            }
            let Some((rx, tx)) = iface_totals() else {
                std::thread::sleep(Duration::from_secs_f64(LIVE_SECS));
                continue;
            };
            let now = Instant::now();
            if let Some((t0, prev_rx, prev_tx)) = prev {
                let dt = now.duration_since(t0).as_secs_f64().max(0.001);
                let down_raw = rx.saturating_sub(prev_rx) as f64 / dt;
                let up_raw = tx.saturating_sub(prev_tx) as f64 / dt;
                let mut live = LIVE.lock().unwrap();
                // 首帧直接取原始值，之后平滑
                live.down_bps = if live.down_bps == 0.0 {
                    down_raw
                } else {
                    live.down_bps * (1.0 - ALPHA) + down_raw * ALPHA
                };
                live.up_bps = if live.up_bps == 0.0 {
                    up_raw
                } else {
                    live.up_bps * (1.0 - ALPHA) + up_raw * ALPHA
                };
                // 峰值用平滑值：瞬时尖峰会让刻度上限虚高
                live.peak_down = live.peak_down.max(live.down_bps);
            }
            prev = Some((now, rx, tx));
            std::thread::sleep(Duration::from_secs_f64(LIVE_SECS));
        }
    });
}

// ---------- 整机带宽：networkQuality -c ----------

fn run_bandwidth(gen: u64) {
    // 单一出口：无论成功、失败、超时还是被中止，实时采样线程都必须停下
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let outcome = sample_bandwidth(gen, stop.clone());
    stop.store(true, Ordering::SeqCst);
    match outcome {
        // 被中止 / 被新一轮取代：不写任何状态
        None => {}
        Some(Ok(b)) => {
            eprintln!(
                "[statbar] 测速完成: 下行 {:.1} Mbps · 上行 {:.1} Mbps",
                b.down_bps / 1e6,
                b.up_bps / 1e6
            );
            set_band(gen, b);
        }
        Some(Err(f)) => {
            eprintln!("[statbar] 测速失败: {f:?}");
            set_band_fail(gen, f);
        }
    }
    finish(gen);
}

/// 起来 networkQuality 并等它跑完；`None` 表示本轮已过期（被中止 / 被取代）
fn sample_bandwidth(
    gen: u64,
    stop: std::sync::Arc<AtomicBool>,
) -> Option<Result<BandResult, Fail>> {
    let child = Command::new("/usr/bin/networkQuality")
        .args(["-c"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let child = match child {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[statbar] 无法启动 networkQuality: {e}");
            return Some(Err(Fail::Tool));
        }
    };
    let (child, out_r, err_r) = drain(child);
    let pid = register(child, gen)?;
    // 子进程已在跑：起实时采样（仪表盘数据源）
    spawn_live_sampler(gen, stop);
    match wait(
        pid,
        gen,
        Duration::from_secs(BAND_WATCHDOG_SECS),
        out_r,
        err_r,
    ) {
        Wait::Stale => None,
        Wait::Timeout => {
            eprintln!("[statbar] networkQuality 超时未完成");
            Some(Err(Fail::Timeout))
        }
        Wait::Exited(out, err, code) => {
            if code != Some(0) {
                eprintln!("[statbar] networkQuality 退出 {code:?}: {}", err.trim());
                return Some(Err(Fail::Connect));
            }
            match parse_bandwidth(&out) {
                Ok(b) => Some(Ok(b)),
                Err(f) => {
                    let head: String = out.chars().take(160).collect();
                    eprintln!("[statbar] networkQuality 输出解析失败: {head}");
                    Some(Err(f))
                }
            }
        }
    }
}

fn set_band(gen: u64, b: BandResult) {
    let mut st = STATE.lock().unwrap();
    if current(gen) {
        st.band = Some(b);
        st.band_fail = None;
    }
}

fn set_band_fail(gen: u64, f: Fail) {
    let mut st = STATE.lock().unwrap();
    if current(gen) {
        st.band_fail = Some(f);
    }
}

/// 从 networkQuality 的 JSON 输出提取四个数值字段（无 serde，定点解析）
fn parse_bandwidth(json: &str) -> Result<BandResult, Fail> {
    Ok(BandResult {
        down_bps: json_num(json, "dl_throughput").ok_or(Fail::Parse)?,
        up_bps: json_num(json, "ul_throughput").ok_or(Fail::Parse)?,
        rtt_ms: json_num(json, "base_rtt").unwrap_or(0.0),
        rpm: json_num(json, "responsiveness").unwrap_or(0.0),
    })
}

/// 查找 `"key" : <数字>` 并解析数值（容忍冒号两侧空白）
fn json_num(json: &str, key: &str) -> Option<f64> {
    let pat = format!("\"{key}\"");
    let ix = json.find(&pat)? + pat.len();
    let rest = json[ix..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == 'E'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

// ---------- 多目标站点：curl ----------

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
    let child = Command::new("/usr/bin/curl")
        .args([
            "-sS",
            "-L",
            "--connect-timeout",
            "5",
            "-o",
            "/dev/null",
            // 首字节 / 总时长 / 正文大小 / 最终状态码
            "-w",
            "%{time_starttransfer} %{time_total} %{size_download} %{http_code}",
        ])
        .arg("--max-time")
        .arg(TARGET_TIMEOUT_SECS.to_string())
        .arg(url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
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
        Wait::Exited(out, _, code) => parse_curl(&out, code),
    }
}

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
        Some(35) | Some(51) | Some(53) | Some(60) | Some(77) | Some(82) | Some(83)
        | Some(90) | Some(91) => Fail::Tls,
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
    fn parses_networkquality_json_with_spacing() {
        // networkQuality 实际输出：冒号两侧带空格
        let json = r#"{ "base_rtt" : 161.17, "dl_throughput" : 319845920, "ul_throughput" : 54805960, "responsiveness" : 156.98 }"#;
        let b = parse_bandwidth(json).unwrap();
        assert_eq!(b.down_bps, 319845920.0);
        assert_eq!(b.up_bps, 54805960.0);
        assert!((b.rtt_ms - 161.17).abs() < 1e-9);
        assert!((b.rpm - 156.98).abs() < 1e-9);
    }

    #[test]
    fn missing_bandwidth_field_is_parse_error() {
        assert!(matches!(
            parse_bandwidth(r#"{ "base_rtt" : 42 }"#),
            Err(Fail::Parse)
        ));
    }
}

#[cfg(test)]
mod e2e {
    use super::*;

    /// 网络端到端测试串行锁：用例共享全局测速状态（同一时刻只能跑一轮），
    /// cargo test 默认并发执行，不加锁会互相 abort、结果互串
    pub(super) fn serialize() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 面板重开时的落点（手动触发）：测试在后台跑着就回测速视图，停了回主页
    #[test]
    #[ignore = "starts a real bandwidth test; ~3 s"]
    fn reopening_panel_targets_running_test() {
        let _serial = serialize();
        use crate::ui::View;
        assert!(matches!(crate::app::initial_view(), View::Home));
        start(Kind::Bandwidth);
        assert!(matches!(crate::app::initial_view(), View::SpeedTest));
        abort();
        assert!(matches!(crate::app::initial_view(), View::Home));
    }

    /// 实时采样端到端（手动触发：cargo test -- --ignored e2e::live_samples_are_plausible）：
    /// 起一轮带宽测试，验证仪表盘数据源在过程中给出非零速率，然后中止
    #[test]
    #[ignore = "hits the network; ~12 s"]
    fn live_samples_are_plausible() {
        let _serial = serialize();
        start(Kind::Bandwidth);
        let mut peak = 0.0f64;
        for _ in 0..24 {
            std::thread::sleep(Duration::from_millis(500));
            let l = live();
            peak = peak.max(l.down_bps);
            if l.down_bps > 0.0 {
                eprintln!(
                    "E2E live: down {:.2} MB/s, up {:.2} MB/s, peak {:.2} MB/s",
                    l.down_bps / 1048576.0,
                    l.up_bps / 1048576.0,
                    l.peak_down / 1048576.0
                );
            }
        }
        abort();
        assert!(peak > 0.0, "整轮测速期间实时采样始终为零");
    }

    /// 整机带宽端到端（手动触发：cargo test -- --ignored e2e::bandwidth_completes）：
    /// networkQuality 约 35s，断言拿到下行/上行或失败原因
    #[test]
    #[ignore = "hits the network; ~35 s"]
    fn bandwidth_completes() {
        let _serial = serialize();
        start(Kind::Bandwidth);
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let st = state();
            if st.running.is_none() {
                match (st.band, st.band_fail) {
                    (Some(b), _) => {
                        assert!(b.down_bps > 0.0 && b.up_bps > 0.0, "带宽为零: {b:?}");
                        eprintln!(
                            "E2E bandwidth: down {:.1} Mbps, up {:.1} Mbps, rtt {:.0} ms, rpm {:.0}",
                            b.down_bps / 1e6,
                            b.up_bps / 1e6,
                            b.rtt_ms,
                            b.rpm
                        );
                    }
                    (None, Some(f)) => panic!("带宽测试失败: {f:?}"),
                    (None, None) => panic!("既无结果也无失败原因"),
                }
                return;
            }
            assert!(Instant::now() < deadline, "120s 未完成");
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// 真实网络端到端（手动触发：cargo test -- --ignored）：
    /// 跑完一轮站点测速，断言每行都有终态
    #[test]
    #[ignore = "hits the network; run manually"]
    fn targets_run_to_completion() {
        let _serial = serialize();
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
                // 至少 github/raw 之一应成功（本机网络实测可达）
                let ok = st
                    .rows
                    .iter()
                    .filter(|r| matches!(r, RowState::Done(_)))
                    .count();
                assert!(ok >= 1, "无任何目标成功: {:?}", st.rows.len());
                return;
            }
            assert!(Instant::now() < deadline, "90s 未完成");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod diag {
    use super::*;

    /// 网卡累计接收字节（netstat -ibn 第一条地址行，字段 Ibytes）
    fn netstat_total_rx() -> Option<u64> {
        let out = std::process::Command::new("netstat")
            .args(["-ibn"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut seen = std::collections::HashSet::new();
        let mut total = 0u64;
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            // 每个接口有多行（不同地址族），只取首行
            if f.len() < 7 || !seen.insert(f[0].to_string()) {
                continue;
            }
            if !f[0].starts_with("lo") {
                total += f[6].parse::<u64>().unwrap_or(0);
            }
        }
        Some(total)
    }

    /// 真值对照（手动触发）：仪表盘实时速率应与 netstat 全接口汇总同量级。
    /// 用于回归"计数读取失真"——sysinfo 的 macOS 实现曾在此低 5~10 倍。
    #[test]
    #[ignore = "hits the network; ~12 s"]
    fn live_matches_netstat() {
        // 与其他网络用例串行（共享全局测速状态）
        let _serial = super::e2e::serialize();
        start(Kind::Bandwidth);
        let mut prev = netstat_total_rx().unwrap_or(0);
        let (mut live_peak, mut net_peak) = (0.0f64, 0.0f64);
        for _ in 0..12 {
            std::thread::sleep(Duration::from_secs(1));
            let cur = netstat_total_rx().unwrap_or(prev);
            let net_rate = cur.saturating_sub(prev) as f64 / 1048576.0;
            prev = cur;
            let live_rate = live().down_bps / 1048576.0;
            live_peak = live_peak.max(live_rate);
            net_peak = net_peak.max(net_rate);
            eprintln!("E2E live={live_rate:6.2} MB/s  netstat={net_rate:6.2} MB/s");
        }
        abort();
        eprintln!("E2E peak: live={live_peak:.2} netstat={net_peak:.2} MB/s");
        assert!(
            live_peak > net_peak * 0.6,
            "实时采样明显低于真值: live={live_peak:.2} net={net_peak:.2}"
        );
        assert!(
            live_peak < net_peak * 1.6,
            "实时采样明显高于真值: live={live_peak:.2} net={net_peak:.2}"
        );
    }
}
