//! 本机 TCP 监听端口枚举（跨平台，纯按需调用，无常驻轮询）。
//!
//! - macOS：一次性执行 `/usr/sbin/lsof -nP -iTCP -sTCP:LISTEN` 解析输出（无 sudo，
//!   只能看到当前用户有权限查看的进程；子进程排空输出 + 看门狗超时 + kill/wait）。
//! - Windows：`GetExtendedTcpTable`（TCP_TABLE_OWNER_PID_LISTENER，IPv4 + IPv6）
//!   + Toolhelp 进程快照映射 pid → 进程名，全程无子进程。
//! - 其他平台：返回 Err（UI 展示通用失败提示）。
//!
//! 所有解析逻辑均为纯函数，便于在 macOS 上直接单测 Windows 表格解析。

#![allow(dead_code)] // 跨 worker 接口，UI 下一波接入

/// 一条 TCP 监听记录
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    /// 协议名（当前只枚举 TCP 监听，固定为 "TCP"）
    pub proto: &'static str,
    /// 监听地址（IPv6 保留方括号，例如 `[::1]`；`*` 表示全部网卡）
    pub addr: String,
    /// 监听端口（主机字节序）
    pub port: u16,
    /// 拥有该监听的进程 pid；系统读不到时为 None
    pub pid: Option<u32>,
    /// 进程名（可执行文件名；读不到时为 "unknown" 或空串）
    pub process: String,
}

/// 枚举本机 TCP 监听端口：按端口升序排序并去重。
/// 失败返回中文错误说明（UI 展示通用失败即可）。
pub fn list() -> Result<Vec<Listener>, String> {
    #[cfg(target_os = "macos")]
    {
        list_macos()
    }
    #[cfg(target_os = "windows")]
    {
        list_windows()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Err("监听端口查询仅支持 macOS 与 Windows".to_string())
    }
}

// ---------- 纯解析 / 排序去重（跨平台可测） ----------

/// 按端口升序排序（同端口按地址、pid 排），并去掉完全重复的记录
fn normalize(mut items: Vec<Listener>) -> Vec<Listener> {
    items.sort_by(|a, b| {
        (a.port, a.proto, a.addr.as_str(), a.pid, a.process.as_str()).cmp(&(
            b.port,
            b.proto,
            b.addr.as_str(),
            b.pid,
            b.process.as_str(),
        ))
    });
    items.dedup_by(|a, b| {
        a.proto == b.proto
            && a.addr == b.addr
            && a.port == b.port
            && a.pid == b.pid
            && a.process == b.process
    });
    items
}

/// 解析监听端点：`*:7000` / `127.0.0.1:9277` / `[::1]:8080` → (地址, 端口)。
/// IPv6 地址保留方括号；端口非数字或格式异常返回 None。
fn parse_endpoint(raw: &str) -> Option<(String, u16)> {
    let mut name = raw.trim();
    if let Some(stripped) = name.strip_suffix(" (LISTEN)") {
        name = stripped.trim();
    }
    if let Some(rest) = name.strip_prefix('[') {
        // IPv6：[host]:port；host 内部可能含多个冒号与 zone id（%lo0）
        let idx = rest.rfind("]:")?;
        let host = &rest[..idx];
        let port = rest[idx + 2..].parse::<u16>().ok()?;
        Some((format!("[{host}]"), port))
    } else {
        let (host, port) = name.rsplit_once(':')?;
        Some((host.to_string(), port.parse::<u16>().ok()?))
    }
}

/// 解析 `lsof -nP -iTCP -sTCP:LISTEN` 的文本输出。
///
/// lsof 各列按内容宽度对齐（表头列偏移与数据行不一致），且 COMMAND 名可能含空格：
/// 从右往左定位 `TCP`/`UDP` 标记列，其左侧固定第 6 列为 PID、再往左整段为 COMMAND；
/// 仅保留能解析出端口、pid 的行（表头行自动跳过）。
pub(crate) fn parse_lsof_output(text: &str) -> Vec<Listener> {
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(l) = parse_lsof_row(line) {
            out.push(l);
        }
    }
    normalize(out)
}

fn parse_lsof_row(line: &str) -> Option<Listener> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    // 至少需要 COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME
    if tokens.len() < 9 {
        return None;
    }
    // 从右往左找 NODE 列（TCP/UDP），避免 NAME 中偶发同名单词干扰
    let proto_idx = tokens.iter().rposition(|t| *t == "TCP" || *t == "UDP")?;
    if proto_idx < 7 {
        return None;
    }
    let proto = if tokens[proto_idx] == "UDP" {
        "UDP"
    } else {
        "TCP"
    };
    let pid = tokens[proto_idx - 6].parse::<u32>().ok()?;
    let name = tokens.get(proto_idx + 1)?;
    let (addr, port) = parse_endpoint(name)?;
    let process = tokens[..proto_idx - 6].join(" ");
    Some(Listener {
        proto,
        addr,
        port,
        pid: Some(pid),
        process,
    })
}

// ---------- 子进程看门狗：排空输出 + 超时 kill/wait（macOS） ----------

#[cfg(target_os = "macos")]
struct Captured {
    stdout: String,
    stderr: String,
    code: Option<i32>,
}

#[cfg(target_os = "macos")]
fn run_with_timeout(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
) -> Result<Captured, String> {
    use std::io::Read;
    use std::process::Stdio;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("启动子进程失败: {e}"))?;
    let out_pipe = child.stdout.take().ok_or("无法获取子进程标准输出")?;
    let err_pipe = child.stderr.take().ok_or("无法获取子进程标准错误")?;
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

    let start = std::time::Instant::now();
    let mut timed_out = false;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok().and_then(|s| s.code());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                break child.wait().ok().and_then(|s| s.code());
            }
        }
    };
    let out = out_thread.join().unwrap_or_default();
    let err = err_thread.join().unwrap_or_default();
    if timed_out {
        return Err("lsof 执行超时".to_string());
    }
    Ok(Captured {
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
        code,
    })
}

#[cfg(target_os = "macos")]
fn list_macos() -> Result<Vec<Listener>, String> {
    use std::path::Path;
    use std::process::Command;

    let bin = if Path::new("/usr/sbin/lsof").exists() {
        "/usr/sbin/lsof"
    } else {
        "lsof"
    };
    let mut cmd = Command::new(bin);
    cmd.args(["-nP", "-iTCP", "-sTCP:LISTEN"]);
    let out = run_with_timeout(cmd, std::time::Duration::from_secs(4))?;
    if out.stdout.trim().is_empty() {
        // lsof 无匹配时退出码为 1；视为空列表而非失败
        if matches!(out.code, Some(0) | Some(1)) {
            return Ok(Vec::new());
        }
        let err = out.stderr.trim();
        return Err(if err.is_empty() {
            format!("lsof 执行失败（退出码 {:?}）", out.code)
        } else {
            format!("lsof 执行失败: {err}")
        });
    }
    Ok(parse_lsof_output(&out.stdout))
}

// ---------- Windows：GetExtendedTcpTable 原始表解析（纯函数，可在任意平台单测） ----------

/// GetExtendedTcpTable 解析出的原始监听项（尚未关联进程名）
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RawEntry {
    pub addr: String,
    pub port: u16,
    pub pid: u32,
}

const TCP_ROW_V4_LEN: usize = 24;
const TCP_ROW_V6_LEN: usize = 56;
/// MIB_TCP_STATE_LISTEN
const TCP_STATE_LISTEN: u32 = 2;

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let b = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// 解析 `MIB_TCPTABLE_OWNER_PID`（IPv4）字节：头部 u32 条目数，随后每行 24 字节。
/// dwLocalAddr / dwLocalPort 在表中为网络字节序（内存字节即 IPv4 octets / 端口大端）。
pub(crate) fn parse_tcp_v4_table(buf: &[u8]) -> Vec<RawEntry> {
    let Some(count) = read_u32_le(buf, 0) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in 0..count as usize {
        let base = match 4usize.checked_add(i.saturating_mul(TCP_ROW_V4_LEN)) {
            Some(b) => b,
            None => break,
        };
        let Some(state) = read_u32_le(buf, base) else {
            break;
        };
        if state != TCP_STATE_LISTEN {
            continue;
        }
        let Some(row) = buf.get(base..base + TCP_ROW_V4_LEN) else {
            break;
        };
        let addr = std::net::Ipv4Addr::new(row[4], row[5], row[6], row[7]).to_string();
        let port = u16::from_be_bytes([row[8], row[9]]);
        let pid = u32::from_le_bytes([row[20], row[21], row[22], row[23]]);
        out.push(RawEntry { addr, port, pid });
    }
    out
}

/// 解析 `MIB_TCP6TABLE_OWNER_PID`（IPv6）字节：头部 u32 条目数，随后每行 56 字节。
/// 本地地址在偏移 0..16（网络字节序），本地端口在偏移 20，状态偏移 48，pid 偏移 52。
pub(crate) fn parse_tcp_v6_table(buf: &[u8]) -> Vec<RawEntry> {
    let Some(count) = read_u32_le(buf, 0) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in 0..count as usize {
        let base = match 4usize.checked_add(i.saturating_mul(TCP_ROW_V6_LEN)) {
            Some(b) => b,
            None => break,
        };
        let Some(state) = read_u32_le(buf, base + 48) else {
            break;
        };
        let Some(row) = buf.get(base..base + TCP_ROW_V6_LEN) else {
            break;
        };
        if state != TCP_STATE_LISTEN {
            continue;
        }
        let mut octets = [0u8; 16];
        octets.copy_from_slice(&row[0..16]);
        let addr = format!("[{}]", std::net::Ipv6Addr::from(octets));
        let port = u16::from_be_bytes([row[20], row[21]]);
        let pid = u32::from_le_bytes([row[52], row[53], row[54], row[55]]);
        out.push(RawEntry { addr, port, pid });
    }
    out
}

#[cfg(target_os = "windows")]
fn fetch_tcp_table(af: u32) -> Result<Vec<u8>, u32> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
    };
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    let mut size: u32 = 0;
    // SAFETY: 首次调用只取所需缓冲区大小；ptcptable 传空
    let rc =
        unsafe { GetExtendedTcpTable(None, &mut size, false, af, TCP_TABLE_OWNER_PID_LISTENER, 0) };
    if rc != 0 && rc != ERROR_INSUFFICIENT_BUFFER {
        return Err(rc);
    }
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut buf = vec![0u8; size as usize];
    // SAFETY: buf 长度为内核要求的 size；size 由 API 回写实际写入字节数
    let rc = unsafe {
        GetExtendedTcpTable(
            Some(buf.as_mut_ptr().cast()),
            &mut size,
            false,
            af,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if rc != 0 {
        return Err(rc);
    }
    buf.truncate(size as usize);
    Ok(buf)
}

#[cfg(target_os = "windows")]
fn process_names() -> std::collections::HashMap<u32, String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut map = std::collections::HashMap::new();
    // SAFETY: 标准 Toolhelp 快照遍历，句柄在结束时关闭
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return map;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if !name.is_empty() {
                    map.insert(entry.th32ProcessID, name);
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    map
}

#[cfg(target_os = "windows")]
fn list_windows() -> Result<Vec<Listener>, String> {
    use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    let mut raws = Vec::new();
    let mut any_ok = false;
    let mut last_err = None;
    for (af, is_v6) in [(AF_INET.0 as u32, false), (AF_INET6.0 as u32, true)] {
        match fetch_tcp_table(af) {
            Ok(buf) => {
                any_ok = true;
                if is_v6 {
                    raws.extend(parse_tcp_v6_table(&buf));
                } else {
                    raws.extend(parse_tcp_v4_table(&buf));
                }
            }
            Err(code) => last_err = Some(code),
        }
    }
    if !any_ok {
        return Err(format!(
            "GetExtendedTcpTable 执行失败（错误码 {}）",
            last_err.unwrap_or(0)
        ));
    }
    let names = process_names();
    let items: Vec<Listener> = raws
        .into_iter()
        .map(|e| Listener {
            proto: "TCP",
            addr: e.addr,
            port: e.port,
            pid: Some(e.pid),
            process: names
                .get(&e.pid)
                .cloned()
                .unwrap_or_else(|| "unknown".to_string()),
        })
        .collect();
    Ok(normalize(items))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsof_parsing_handles_ipv4_ipv6_wildcard_and_listen_suffix() {
        let sample = "COMMAND     PID    USER   FD   TYPE             DEVICE SIZE/OFF NODE NAME\n\
ControlCe 18088 dsjerry   10u  IPv4 0x3d98267bf73d2c8a      0t0  TCP *:7000 (LISTEN)\n\
ControlCe 18088 dsjerry   11u  IPv6 0x8ed73fc72cb7eee1      0t0  TCP *:7000 (LISTEN)\n\
rapportd  18123 dsjerry   11u  IPv4 0xf2371d088f2a8fa0      0t0  TCP *:57369 (LISTEN)\n\
stable    18150 dsjerry   37u  IPv4 0x5bb5ebfeeb7fd89d      0t0  TCP 127.0.0.1:9277 (LISTEN)\n\
node      20001 dsjerry   20u  IPv6 0x0000000000000001      0t0  TCP [::1]:8080 (LISTEN)\n";
        let got = parse_lsof_output(sample);
        // IPv4/IPv6 同端口同 pid 的 `*` 监听归一为同一条记录 → 4 条唯一记录
        assert_eq!(got.len(), 4);
        // 按端口升序：7000 / 8080 / 9277 / 57369
        assert_eq!(got[0].port, 7000);
        assert_eq!(got[0].addr, "*");
        assert_eq!(got[0].pid, Some(18088));
        assert_eq!(got[0].process, "ControlCe");
        assert_eq!(got[1].addr, "[::1]");
        assert_eq!(got[1].port, 8080);
        assert_eq!(got[2].addr, "127.0.0.1");
        assert_eq!(got[2].port, 9277);
        assert_eq!(got[3].port, 57369);
    }

    #[test]
    fn lsof_parsing_dedups_and_sorts_by_port() {
        let sample = "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n\
a 2 u 3u IPv4 0x1 0t0 TCP *:9000 (LISTEN)\n\
a 2 u 4u IPv4 0x1 0t0 TCP *:9000 (LISTEN)\n\
b 3 u 5u IPv4 0x1 0t0 TCP 127.0.0.1:100 (LISTEN)\n";
        let got = parse_lsof_output(sample);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].port, 100);
        assert_eq!(got[1].port, 9000);
        assert_eq!(got[1].process, "a");
    }

    #[test]
    fn lsof_header_missing_falls_back_to_tokens() {
        let sample = "node 42 u 5u IPv4 0x1 0t0 TCP [fe80::1%lo0]:8443 (LISTEN)\n";
        let got = parse_lsof_output(sample);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].addr, "[fe80::1%lo0]");
        assert_eq!(got[0].port, 8443);
        assert_eq!(got[0].pid, Some(42));
    }

    #[test]
    fn endpoint_parser_rejects_malformed() {
        assert_eq!(parse_endpoint("*:7000"), Some(("*".into(), 7000)));
        assert_eq!(
            parse_endpoint("127.0.0.1:9277 (LISTEN)"),
            Some(("127.0.0.1".into(), 9277))
        );
        assert_eq!(parse_endpoint("nonsense"), None);
        assert_eq!(parse_endpoint("*:99999"), None);
    }

    fn v4_row(state: u32, addr: [u8; 4], port: u16, pid: u32) -> Vec<u8> {
        let mut r = vec![0u8; TCP_ROW_V4_LEN];
        r[0..4].copy_from_slice(&state.to_le_bytes());
        r[4..8].copy_from_slice(&addr);
        r[8..10].copy_from_slice(&port.to_be_bytes());
        r[20..24].copy_from_slice(&pid.to_le_bytes());
        r
    }

    #[test]
    fn windows_v4_table_parsing_formats_addr_port_pid() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend(v4_row(2, [127, 0, 0, 1], 8080, 1234));
        buf.extend(v4_row(2, [0, 0, 0, 0], 443, 4321));
        buf.extend(v4_row(5, [127, 0, 0, 1], 9999, 1)); // 非 LISTEN 状态忽略
        let got = parse_tcp_v4_table(&buf);
        assert_eq!(
            got,
            vec![
                RawEntry {
                    addr: "127.0.0.1".into(),
                    port: 8080,
                    pid: 1234
                },
                RawEntry {
                    addr: "0.0.0.0".into(),
                    port: 443,
                    pid: 4321
                }
            ]
        );
    }

    fn v6_row(state: u32, addr: [u8; 16], port: u16, pid: u32) -> Vec<u8> {
        let mut r = vec![0u8; TCP_ROW_V6_LEN];
        r[0..16].copy_from_slice(&addr);
        r[20..22].copy_from_slice(&port.to_be_bytes());
        r[48..52].copy_from_slice(&state.to_le_bytes());
        r[52..56].copy_from_slice(&pid.to_le_bytes());
        r
    }

    #[test]
    fn windows_v6_table_parsing_formats_bracketed_addr() {
        let mut addr = [0u8; 16];
        addr[15] = 1; // ::1
        let mut buf = Vec::new();
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend(v6_row(2, addr, 8443, 777));
        let got = parse_tcp_v6_table(&buf);
        assert_eq!(
            got,
            vec![RawEntry {
                addr: "[::1]".into(),
                port: 8443,
                pid: 777
            }]
        );
    }

    #[test]
    fn malformed_tables_do_not_panic() {
        assert!(parse_tcp_v4_table(&[]).is_empty());
        assert!(parse_tcp_v4_table(&[1, 0, 0, 0]).is_empty());
        assert!(parse_tcp_v6_table(&[0xff; 8]).is_empty());
    }
}
