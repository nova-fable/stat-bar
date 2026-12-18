//! 磁盘大目录按需扫描：后台线程统计某路径下一级子目录占用（Top N），可取消、状态可查询。
//!
//! - macOS：优先一次性执行 `/usr/bin/du -k -d 1 -x <dir>`（子进程排空输出 + 看门狗超时 +
//!   kill/wait）；du 启动失败时回退到 `std::fs` 递归统计。stderr 有不可读提示即 partial。
//! - Windows / 其他平台：`std::fs::read_dir` 后台线程递归统计（跳过符号链接 / 重解析点，
//!   限制深度与条目总数，不可读目录记 partial）。
//!
//! 线程完成后即退出，不常驻；同一时刻只保留一个有效任务，新 `start` 通过生成号
//! 使旧任务失效（旧任务在下次检查时自行退出 / 杀掉子进程）。`clear` 用于离开磁盘
//! 详情视图或收起面板时复位状态。

#![allow(dead_code)] // 跨 worker 接口，UI 下一波接入

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

/// 结果保留的子目录条数上限
const SCAN_TOP_N: usize = 20;
/// `du` 看门狗超时（秒）
#[cfg(target_os = "macos")]
const DU_TIMEOUT_SECS: u64 = 30;
/// 取消检查 / 子进程状态轮询间隔（毫秒）
const POLL_MS: u64 = 20;
/// `std::fs` 扫描最大递归深度（防异常挂载 / 深层目录拖垮扫描）
const FS_MAX_DEPTH: u32 = 32;
/// `std::fs` 扫描单个任务最多检查的目录项数
const FS_MAX_ENTRIES: usize = 200_000;

/// 单个一级子目录的占用
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirUsage {
    /// 目录名（路径最后一段）
    pub name: String,
    /// 完整路径
    pub path: String,
    /// 占用字节数（已按 1024 换算；不可读目录不伪造 0，由 `partial` 标记）
    pub bytes: u64,
}

/// 扫描状态机
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanState {
    /// 未开始 / 已清空
    Idle,
    /// 扫描进行中
    Running,
    /// 扫描完成：`path` 为被扫描根目录，`entries` 按占用从大到小排序（最多 Top N），
    /// `partial` 表示存在不可读项 / 条目上限截断 / 部分失败
    Ready {
        path: String,
        entries: Vec<DirUsage>,
        partial: bool,
    },
    /// 扫描失败（错误说明可直接展示）
    Failed(String),
}

struct Inner {
    /// 生成号：每次 start / cancel / clear 递增，用于隔离旧任务
    gen: u64,
    state: ScanState,
}

impl Inner {
    fn new() -> Self {
        Self {
            gen: 0,
            state: ScanState::Idle,
        }
    }

    /// 开始新任务：取消旧任务（生成号变化），状态置 Running
    fn start(&mut self) -> u64 {
        self.gen = self.gen.wrapping_add(1);
        self.state = ScanState::Running;
        self.gen
    }

    /// 取消进行中的任务：生成号变化使旧线程失效；Running → Idle，已完成结果保留
    fn cancel(&mut self) {
        self.gen = self.gen.wrapping_add(1);
        if matches!(self.state, ScanState::Running) {
            self.state = ScanState::Idle;
        }
    }

    /// 清空：取消进行中的任务并回到 Idle
    fn clear(&mut self) {
        self.gen = self.gen.wrapping_add(1);
        self.state = ScanState::Idle;
    }

    /// 发布扫描结果：仅当生成号仍有效且仍处于 Running 时写入
    fn finish(&mut self, gen: u64, result: Result<(String, Vec<DirUsage>, bool), String>) {
        if self.gen != gen || !matches!(self.state, ScanState::Running) {
            return;
        }
        self.state = match result {
            Ok((path, entries, partial)) => ScanState::Ready {
                path,
                entries,
                partial,
            },
            Err(e) => ScanState::Failed(e),
        };
    }
}

static INNER: Mutex<Inner> = Mutex::new(Inner {
    gen: 0,
    state: ScanState::Idle,
});

fn is_current(gen: u64) -> bool {
    INNER.lock().unwrap().gen == gen
}

/// 开始扫描 `path` 下一级子目录：取消旧任务并在后台线程执行，不阻塞主线程。
pub fn start(path: String) {
    let (gen, root) = {
        let mut inner = INNER.lock().unwrap();
        let gen = inner.start();
        (gen, PathBuf::from(path))
    };
    std::thread::spawn(move || {
        let result = run_scan(&root, gen);
        INNER.lock().unwrap().finish(gen, result);
    });
}

/// 取消进行中的扫描（已完成的结果保留）
pub fn cancel() {
    INNER.lock().unwrap().cancel();
}

/// 清空状态并取消进行中的扫描（离开磁盘详情 / 面板收起时调用）
pub fn clear() {
    INNER.lock().unwrap().clear();
}

/// 当前扫描状态（克隆）
pub fn state() -> ScanState {
    INNER.lock().unwrap().state.clone()
}

// ---------- 纯解析 / 排序逻辑 ----------

/// 把路径规范化为比较用形式（只去掉末尾斜杠，根路径 `/` 与 Windows 盘符根保持原样）
fn trim_dir(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        path
    } else {
        trimmed
    }
}

/// 解析 `/usr/bin/du -k -d 1 -x <root>` 的输出：
/// 每行 `<KiB>\t<path>`；跳过根目录汇总行，只保留一级子目录，字节数 = KiB × 1024。
pub(crate) fn parse_du_output(text: &str, root: &str) -> Vec<DirUsage> {
    let root_norm = trim_dir(root);
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((size_str, raw_path)) = line.split_once('\t') else {
            continue;
        };
        let Ok(kib) = size_str.trim().parse::<u64>() else {
            continue;
        };
        let path = trim_dir(raw_path.trim());
        if path.is_empty() || path == root_norm {
            continue;
        }
        let Some(name) = Path::new(path).file_name().map(|n| n.to_string_lossy()) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        out.push(DirUsage {
            name: name.into_owned(),
            path: path.to_string(),
            bytes: kib.saturating_mul(1024),
        });
    }
    sort_top(out, SCAN_TOP_N)
}

/// 按字节数从大到小排序（同值按名称升序）并截断到 `top_n`
pub(crate) fn sort_top(mut entries: Vec<DirUsage>, top_n: usize) -> Vec<DirUsage> {
    entries.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
    entries.truncate(top_n);
    entries
}

// ---------- macOS：du 子进程（看门狗 + 可取消） ----------

#[cfg(target_os = "macos")]
fn run_scan(root: &Path, gen: u64) -> Result<(String, Vec<DirUsage>, bool), String> {
    match run_du(root, gen) {
        Ok(v) => Ok(v),
        Err(DuError::Cancelled) => Err("已取消".to_string()),
        Err(DuError::Failed(msg)) => Err(msg),
        Err(DuError::Unavailable) => run_fs(root, gen),
    }
}

#[cfg(target_os = "macos")]
enum DuError {
    /// 被新任务 / cancel / clear 取代
    Cancelled,
    /// 扫描失败（超时 / 目录不可读等）
    Failed(String),
    /// du 无法启动：回退 std::fs
    Unavailable,
}

#[cfg(target_os = "macos")]
fn run_du(root: &Path, gen: u64) -> Result<(String, Vec<DirUsage>, bool), DuError> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let root_str = root.to_string_lossy().into_owned();
    let mut child = Command::new("/usr/bin/du")
        .args(["-k", "-d", "1", "-x"])
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| DuError::Unavailable)?;
    let out_pipe = child
        .stdout
        .take()
        .ok_or_else(|| DuError::Failed("无法获取 du 标准输出".into()))?;
    let err_pipe = child
        .stderr
        .take()
        .ok_or_else(|| DuError::Failed("无法获取 du 标准错误".into()))?;
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut r = out_pipe;
        let _ = r.read_to_end(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut r = err_pipe;
        let _ = r.read_to_end(&mut buf);
        buf
    });

    let start = Instant::now();
    let mut cancelled = false;
    let mut timed_out = false;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {
                if !is_current(gen) {
                    cancelled = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                if start.elapsed() >= Duration::from_secs(DU_TIMEOUT_SECS) {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(POLL_MS));
            }
            Err(_) => {
                let _ = child.kill();
                break child.wait().ok().and_then(|s| s.code());
            }
        }
    };
    let out = out_thread.join().unwrap_or_default();
    let err = err_thread.join().unwrap_or_default();
    if cancelled {
        return Err(DuError::Cancelled);
    }
    if timed_out {
        return Err(DuError::Failed("目录扫描超时".to_string()));
    }
    let stdout = String::from_utf8_lossy(&out);
    let stderr = String::from_utf8_lossy(&err).trim().to_string();
    let entries = parse_du_output(&stdout, &root_str);
    if entries.is_empty() && !stderr.is_empty() && code != Some(0) {
        return Err(DuError::Failed(format!("目录扫描失败: {stderr}")));
    }
    let partial = !stderr.is_empty() || code != Some(0);
    Ok((root_str, entries, partial))
}

// ---------- 非 macOS / 回退：std::fs 递归统计 ----------

#[cfg(not(target_os = "macos"))]
fn run_scan(root: &Path, gen: u64) -> Result<(String, Vec<DirUsage>, bool), String> {
    run_fs(root, gen)
}

/// 扫描根目录下的一级子目录大小（跨平台实现，macOS 单测也会直接调用验证纯逻辑）
fn run_fs(root: &Path, gen: u64) -> Result<(String, Vec<DirUsage>, bool), String> {
    run_fs_with(root, gen, &is_current)
}

fn run_fs_with(
    root: &Path,
    gen: u64,
    current: &dyn Fn(u64) -> bool,
) -> Result<(String, Vec<DirUsage>, bool), String> {
    let root_str = root.to_string_lossy().into_owned();
    let rd = fs::read_dir(root).map_err(|e| format!("无法读取目录 {root_str}: {e}"))?;
    let mut scan = FsScan {
        entries_seen: 0,
        partial: false,
        cancelled: false,
        limit_hit: false,
    };
    let mut dirs: Vec<DirUsage> = Vec::new();
    for entry in rd {
        if !current(gen) {
            return Err("已取消".to_string());
        }
        scan.entries_seen += 1;
        if scan.entries_seen > FS_MAX_ENTRIES {
            scan.partial = true;
            scan.limit_hit = true;
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                scan.partial = true;
                continue;
            }
        };
        let path = entry.path();
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => {
                scan.partial = true;
                continue;
            }
        };
        if ft.is_symlink() || is_reparse_point(&entry) {
            continue;
        }
        if !ft.is_dir() {
            continue; // 只统计一级子目录占用
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let bytes = scan_dir_tree(&path, 1, &mut scan, gen, current);
        if scan.cancelled {
            return Err("已取消".to_string());
        }
        dirs.push(DirUsage {
            name,
            path: path.to_string_lossy().into_owned(),
            bytes,
        });
        if scan.limit_hit {
            break;
        }
    }
    if !current(gen) {
        return Err("已取消".to_string());
    }
    Ok((root_str, sort_top(dirs, SCAN_TOP_N), scan.partial))
}

struct FsScan {
    entries_seen: usize,
    partial: bool,
    cancelled: bool,
    limit_hit: bool,
}

/// 目录项是否为 Windows 重解析点（junction / mount point 等，避免循环）
fn is_reparse_point(entry: &fs::DirEntry) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        entry
            .metadata()
            .map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = entry;
        false
    }
}

/// 递归累计目录内文件字节数；不可读项 / 超限只记 partial，不伪造 0 成功
fn scan_dir_tree(
    dir: &Path,
    depth: u32,
    scan: &mut FsScan,
    gen: u64,
    current: &dyn Fn(u64) -> bool,
) -> u64 {
    if scan.cancelled || scan.limit_hit {
        return 0;
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => {
            scan.partial = true;
            return 0;
        }
    };
    let mut total = 0u64;
    for entry in rd {
        if scan.limit_hit {
            break;
        }
        if scan.entries_seen % 512 == 0 && !current(gen) {
            scan.cancelled = true;
            break;
        }
        scan.entries_seen += 1;
        if scan.entries_seen > FS_MAX_ENTRIES {
            scan.partial = true;
            scan.limit_hit = true;
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                scan.partial = true;
                continue;
            }
        };
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => {
                scan.partial = true;
                continue;
            }
        };
        if ft.is_symlink() || is_reparse_point(&entry) {
            continue;
        }
        if ft.is_dir() {
            if depth < FS_MAX_DEPTH {
                total = total.saturating_add(scan_dir_tree(
                    &entry.path(),
                    depth + 1,
                    scan,
                    gen,
                    current,
                ));
            } else {
                scan.partial = true;
            }
        } else if ft.is_file() {
            match entry.metadata() {
                Ok(m) => total = total.saturating_add(m.len()),
                Err(_) => scan.partial = true,
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn du_output_parsing_skips_root_and_converts_kib() {
        let root = "/Users/me/work/proj/";
        let text = "8\t/Users/me/work/proj/.git\n\
2516\t/Users/me/work/proj/assets\n\
388\t/Users/me/work/proj/src\n\
3204\t/Users/me/work/proj\n";
        let got = parse_du_output(text, root);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].name, "assets");
        assert_eq!(got[0].bytes, 2516 * 1024);
        assert_eq!(got[1].name, "src");
        assert_eq!(got[2].name, ".git");
        assert!(got.iter().all(|e| e.path != "/Users/me/work/proj"));
    }

    #[test]
    fn parse_du_tolerates_garbage_and_root_slash() {
        let text = "12\t/a\nnot-a-line\nNaN\t/b\n34\t/\n";
        let got = parse_du_output(text, "/");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "a");
        assert_eq!(got[0].bytes, 12 * 1024);
    }

    #[test]
    fn sort_top_orders_by_bytes_desc_then_name_and_truncates() {
        let entries = vec![
            DirUsage {
                name: "b".into(),
                path: "/r/b".into(),
                bytes: 10,
            },
            DirUsage {
                name: "a".into(),
                path: "/r/a".into(),
                bytes: 10,
            },
            DirUsage {
                name: "c".into(),
                path: "/r/c".into(),
                bytes: 99,
            },
        ];
        let got = sort_top(entries, 2);
        assert_eq!(
            got.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["c", "a"]
        );
    }

    #[test]
    fn state_machine_generation_isolation_and_cancel() {
        let mut inner = Inner::new();
        assert_eq!(inner.state, ScanState::Idle);

        let g1 = inner.start();
        assert_eq!(inner.state, ScanState::Running);
        // 新 start 让旧生成号失效
        let g2 = inner.start();
        inner.finish(g1, Ok(("/tmp/a".into(), vec![], false)));
        assert_eq!(inner.state, ScanState::Running, "旧结果不得覆盖新任务");

        inner.finish(
            g2,
            Ok((
                "/tmp/b".into(),
                vec![DirUsage {
                    name: "x".into(),
                    path: "/tmp/b/x".into(),
                    bytes: 5,
                }],
                true,
            )),
        );
        match inner.state.clone() {
            ScanState::Ready {
                path,
                entries,
                partial,
            } => {
                assert_eq!(path, "/tmp/b");
                assert_eq!(entries.len(), 1);
                assert!(partial);
            }
            other => panic!("unexpected state {other:?}"),
        }

        // cancel 对已完成结果不覆盖，但会递增生成号
        let before = inner.gen;
        inner.cancel();
        assert_eq!(inner.gen, before + 1);
        assert!(matches!(inner.state, ScanState::Ready { .. }));

        // Running 时 cancel → Idle，随后迟到的结果被忽略
        let g3 = inner.start();
        inner.cancel();
        assert_eq!(inner.state, ScanState::Idle);
        inner.finish(g3, Err("late".into()));
        assert_eq!(inner.state, ScanState::Idle);

        let g4 = inner.start();
        inner.clear();
        assert_eq!(inner.state, ScanState::Idle);
        inner.finish(g4, Err("late".into()));
        assert_eq!(inner.state, ScanState::Idle);

        let g5 = inner.start();
        inner.finish(g5, Err("boom".into()));
        assert_eq!(inner.state, ScanState::Failed("boom".into()));
    }

    #[test]
    fn fs_scan_counts_files_and_marks_missing_root_failed() {
        let base = std::env::temp_dir().join(format!("statbar-drive-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sub = base.join("alpha");
        let nested = sub.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(sub.join("a.bin"), vec![0u8; 1024]).unwrap();
        fs::write(nested.join("b.bin"), vec![0u8; 2048]).unwrap();
        fs::write(base.join("root-file"), vec![0u8; 4096]).unwrap();

        let current = |_: u64| true;
        let (path, entries, partial) = run_fs_with(&base, 1, &current).unwrap();
        assert_eq!(path, base.to_string_lossy());
        assert!(!partial);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "alpha");
        assert_eq!(entries[0].bytes, 3072);
        assert_eq!(entries[0].path, sub.to_string_lossy());

        let missing = base.join("does-not-exist");
        assert!(run_fs_with(&missing, 2, &current).is_err());

        // 取消标记已失效时直接返回取消错误
        let cancelled = |_: u64| false;
        assert!(run_fs_with(&base, 3, &cancelled).is_err());

        let _ = fs::remove_dir_all(&base);
    }
}
