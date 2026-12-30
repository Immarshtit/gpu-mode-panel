//! 컴퓨터 자원 관리 · 프로그램 강제종료 (user 12-20): every process — windowless
//! background ones and services included — with its memory, CPU and VRAM, and a
//! force-kill.
//!
//! Read straight from Windows every 2 seconds (no PowerShell: the refresh must not
//! itself show up as the CPU hog). The window runs elevated, so it sees and can
//! end almost everything; what would take the session, the remote desktop or the
//! Korean input down with it is refused (`blocked`). A kill checks the process's
//! creation time first, so a PID Windows has handed to a new process in the
//! meantime is never hit.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::llm::{button, section_title, small, small_trunc, tone, Tone};
use crate::theme;

// ---------------------------------------------------------------- data

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProcRow {
    pub pid: u32,
    pub ppid: u32,
    /// The image name without `.exe` (what Task Manager calls the name).
    pub name: String,
    pub path: Option<String>,
    pub session: Option<u32>,
    pub threads: u32,
    /// Private working set — Task Manager's "메모리" column; the whole working set
    /// where Windows would not say.
    pub mem: u64,
    pub ws: u64,
    pub commit: u64,
    /// % of the whole machine (all logical CPUs). `None`: first look, or no access.
    pub cpu: Option<f32>,
    /// GPU memory it has in VRAM now ("Local Usage"), summed over adapters.
    pub vram: u64,
    /// Has a visible top-level window in this session.
    pub window: bool,
    pub services: Vec<String>,
    pub ports: Vec<u16>,
    /// Could be opened for reading. When false the numbers are unknown, not zero.
    pub access: bool,
    /// Creation time (FILETIME) — tells a reused PID apart.
    pub created: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub ram_total: u64,
    pub ram_avail: u64,
    pub commit: u64,
    pub commit_limit: u64,
    pub kernel_paged: u64,
    pub kernel_nonpaged: u64,
    pub cache: u64,
    pub cpu: Option<f32>,
    pub cpus: u32,
    pub vram_used: Option<u64>,
    pub vram_total: Option<u64>,
    /// Graphics adapters using any VRAM: over one, the card's size is not shown
    /// against the use (which card is which is not known from the counters).
    pub vram_adapters: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ProcSnap {
    pub rows: Vec<ProcRow>,
    pub totals: Totals,
    pub at: Option<Instant>,
    pub took_ms: u64,
    pub vram_error: Option<String>,
    /// This window's own integrity level (0x1000 Low … 0x3000 High). A Low one is
    /// shown only part of the machine: a folder can carry an inherited Low label,
    /// and an exe started from there can come up Low (observed: a test binary saw
    /// 56 of ~490 processes, the same file copied elsewhere saw all).
    pub integrity: Option<u32>,
}

/// "낮음(Low)" …
pub fn integrity_label(v: u32) -> &'static str {
    match v {
        v if v >= 0x4000 => "시스템(System)",
        v if v >= 0x3000 => "관리자(High)",
        v if v >= 0x2000 => "보통(Medium)",
        _ => "낮음(Low)",
    }
}

// ---------------------------------------------------------------- what may be ended

/// Never ended from here: the system, the logon/remote-desktop session, the
/// screen, the Korean input, the shell, the virus guard.
const BLOCKED: &[(&str, &str)] = &[
    ("System", "Windows 커널"),
    ("Idle", "CPU 가 쉬는 시간 (프로그램 아님)"),
    ("Secure System", "Windows 보안 커널"),
    ("Registry", "Windows 레지스트리"),
    ("smss", "세션 관리자 — 끄면 Windows 가 멈춤"),
    ("csrss", "끄면 Windows 가 멈춤 (블루스크린)"),
    ("wininit", "끄면 Windows 가 멈춤 (블루스크린)"),
    ("winlogon", "로그온·원격 접속 세션"),
    ("userinit", "로그온 초기화"),
    ("LockApp", "잠금 화면"),
    ("consent", "UAC 확인 창"),
    ("services", "서비스 관리자 — 끄면 Windows 가 멈춤"),
    ("lsass", "로그인·보안 — 끄면 재부팅"),
    ("LsaIso", "로그인·보안"),
    ("Memory Compression", "메모리 압축 저장소 — 줄이려면 LLM 모드 (메모리 압축 끔)"),
    ("svchost", "Windows 서비스 묶음 (원격 접속도 여기) — 서비스는 '중지할 서비스' 목록이나 services.msc 로"),
    ("dwm", "화면 그리기 — 원격 화면이 끊김"),
    ("fontdrvhost", "글꼴 — 화면이 깨짐"),
    ("LogonUI", "로그온 화면"),
    ("sihost", "셸 기반 — 작업 표시줄·알림이 멈춤"),
    ("ctfmon", "한글 입력기"),
    ("rdpclip", "원격 접속 클립보드"),
    ("rdpinput", "원격 접속 입력"),
    ("mstsc", "원격 데스크톱 연결 — 이 PC 에서 연 원격 화면이 끊김"),
    ("msrdc", "원격 데스크톱 클라이언트 — 원격 화면이 끊김"),
    ("explorer", "작업 표시줄·바탕 화면"),
    ("MsMpEng", "Microsoft Defender (보호됨)"),
    ("NisSrv", "Microsoft Defender (보호됨)"),
    ("SecurityHealthService", "Windows 보안"),
    ("SecurityHealthSystray", "Windows 보안 알림"),
];

/// "ctfmon.Exe" → "ctfmon": the extension in any case (a raw
/// "ctfmon.Exe" kept its extension and slipped past the protected list).
pub fn strip_exe(name: &str) -> &str {
    match name.len().checked_sub(4).and_then(|i| name.get(i..).map(|t| (i, t))) {
        Some((i, t)) if t.eq_ignore_ascii_case(".exe") => &name[..i],
        _ => name,
    }
}

/// Ports from the config file: every engine (`services[].port`) and every
/// always-on item (`resident[].ports`). A process listening on one is one of ours.
/// The flag is true for an item whose card sits at the bottom of the '로컬 AI 모델'
/// tab (`resident[]` with `tab: "local"`), not on '시스템 웹'.
fn our_ports() -> &'static [(u16, &'static str, bool)] {
    static PORTS: std::sync::OnceLock<Vec<(u16, &'static str, bool)>> = std::sync::OnceLock::new();
    PORTS.get_or_init(|| {
        let mut v: Vec<(u16, &'static str, bool)> = crate::model::services()
            .iter()
            .filter_map(|s| s.port.map(|p| (p, s.name, false)))
            .collect();
        for r in crate::resident::items() {
            if r.kind != crate::resident::Kind::Process {
                continue;
            }
            let local = r.tab == crate::resident::TabPlacement::Local;
            for p in &r.ports {
                v.push((*p, r.name, local));
            }
        }
        v
    })
}

fn our_port(port: u16) -> Option<(&'static str, bool)> {
    our_ports().iter().find(|(p, _, _)| *p == port).map(|(_, what, local)| (*what, *local))
}
/// Why this one may not be ended here, if so.
pub fn blocked(row: &ProcRow, self_pid: u32) -> Option<&'static str> {
    if row.pid == self_pid {
        return Some("이 창 (GPU 모드)");
    }
    if row.pid == 0 || row.pid == 4 {
        return Some("Windows 커널");
    }
    let name = strip_exe(row.name.trim());
    BLOCKED.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, why)| *why)
}

/// What to know before ending it (allowed, but say so first).
pub fn warnings(row: &ProcRow) -> Vec<String> {
    let mut w = Vec::new();
    for port in &row.ports {
        if let Some((what, local)) = our_port(*port) {
            w.push(if local {
                format!(
                    "설정된 {what} (포트 {port}) — '로컬 AI 모델' 탭 맨 아래 상주 서버 카드에서 끄는 것이 안전합니다"
                )
            } else {
                format!(
                    "설정된 {what} (포트 {port}) — 엔진은 GPU 모드 탭, 상시 서비스는 '시스템 웹' 탭에서 끄는 것이 안전합니다"
                )
            });
        }
    }
    let n = row.name.to_ascii_lowercase();
    if n == "berth" || n == "berthd" {
        w.push("GPU 임대 데몬(berth) — 엔진을 관리합니다. 끄면 엔진 정리가 안 될 수 있습니다".into());
    }
    if !row.services.is_empty() {
        w.push(format!(
            "서비스 {} — Windows 가 다시 켤 수 있습니다. 계속 끄려면 LLM 모드 '중지할 서비스' 목록에",
            row.services.join(", ")
        ));
    }
    if n.starts_with("vmmem") {
        w.push("WSL·가상 머신 메모리 — 보통은 'wsl --shutdown' 으로 끕니다 (이 버튼은 VM 을 갑자기 끔)".into());
    }
    let shells = ["powershell", "pwsh", "cmd", "conhost", "openconsole", "windowsterminal", "node", "python", "pythonw", "bash"];
    if row.ports.is_empty() && shells.contains(&n.as_str()) {
        w.push("셸·스크립트 — 다른 작업 중인 세션일 수 있습니다. 경로·상위 프로세스를 확인하세요".into());
    }
    if row.session == Some(0) && row.services.is_empty() {
        w.push("시스템 세션(0)에서 도는 프로그램".into());
    }
    w
}

/// Its children, grandchildren … (a child is younger than its parent — an older
/// process with the parent's PID is someone else's).
pub fn descendants(rows: &[ProcRow], root: &ProcRow) -> Vec<ProcRow> {
    let mut out: Vec<ProcRow> = Vec::new();
    let mut seen: HashSet<u32> = HashSet::from([root.pid]);
    let mut queue = vec![(root.pid, root.created)];
    while let Some((pid, created)) = queue.pop() {
        for r in rows.iter().filter(|r| r.ppid == pid && r.pid != pid && r.created >= created) {
            if seen.insert(r.pid) {
                queue.push((r.pid, r.created));
                out.push(r.clone());
            }
        }
    }
    out
}

pub fn fmt_bytes(b: u64) -> String {
    let gb = b as f64 / 1_073_741_824.0;
    if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else {
        format!("{} MB", b / 1_048_576)
    }
}

// ---------------------------------------------------------------- reading Windows

mod win {
    use std::collections::{HashMap, HashSet};
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, FILETIME, HWND, LPARAM, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6TABLE_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Wdk::System::SystemInformation::NtQuerySystemInformation;
    use windows_sys::Win32::System::Performance::{
        PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
        PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_LARGE, PDH_HCOUNTER,
        PDH_HQUERY, PDH_MORE_DATA,
    };
    use windows_sys::Win32::System::ProcessStatus::{K32GetPerformanceInfo, PERFORMANCE_INFORMATION};
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel, TOKEN_MANDATORY_LABEL,
        TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_ANY};
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, EnumServicesStatusExW, OpenSCManagerW, ENUM_SERVICE_STATUS_PROCESSW,
        SC_ENUM_PROCESS_INFO, SC_MANAGER_ENUMERATE_SERVICE, SERVICE_ACTIVE, SERVICE_WIN32,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, GetSystemTimes, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, TerminateProcess,
        WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindow, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible, GW_OWNER,
    };

    pub fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn from_pwstr(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }

    fn ft(f: &FILETIME) -> u64 {
        ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
    }

    /// One process as the kernel lists it (what Task Manager reads): numbers for
    /// every process, protected ones included, without opening any of them.
    pub struct Raw {
        pub pid: u32,
        pub ppid: u32,
        pub exe: String,
        pub threads: u32,
        pub session: u32,
        pub created: u64,
        /// Kernel + user time, 100 ns.
        pub cpu: u64,
        /// Private working set (Task Manager's "메모리").
        pub mem: u64,
        pub ws: u64,
        pub commit: u64,
    }

    /// SYSTEM_PROCESS_INFORMATION up to PrivatePageCount, with the fields the SDK
    /// header hides in Reserved1 named (the layout every process viewer uses).
    #[repr(C)]
    struct Spi {
        next: u32,
        threads: u32,
        ws_private: i64,
        hard_faults: u32,
        threads_high: u32,
        cycle_time: u64,
        create_time: i64,
        user_time: i64,
        kernel_time: i64,
        image_len: u16,
        image_max: u16,
        image_buf: *const u16,
        base_priority: i32,
        pid: usize,
        ppid: usize,
        handles: u32,
        session: u32,
        key: usize,
        peak_virtual: usize,
        virtual_size: usize,
        page_faults: u32,
        peak_ws: usize,
        ws: usize,
        quota_peak_paged: usize,
        quota_paged: usize,
        quota_peak_nonpaged: usize,
        quota_nonpaged: usize,
        pagefile: usize,
        peak_pagefile: usize,
        private_pages: usize,
    }

    const SYSTEM_PROCESS_INFORMATION: i32 = 5;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

    /// Every process. (CreateToolhelp32Snapshot showed this user's 57 of ~490 here.)
    pub fn snapshot() -> Vec<Raw> {
        let mut out = Vec::new();
        let mut buf: Vec<u64> = vec![0; 256 * 1024];
        unsafe {
            let mut ok = false;
            for _ in 0..6 {
                let mut need = 0u32;
                let st = NtQuerySystemInformation(SYSTEM_PROCESS_INFORMATION, buf.as_mut_ptr() as *mut c_void, (buf.len() * 8) as u32, &mut need);
                if st == STATUS_INFO_LENGTH_MISMATCH {
                    buf = vec![0; (need as usize).max(buf.len() * 8) / 8 + 64 * 1024];
                    continue;
                }
                ok = st >= 0;
                break;
            }
            if !ok {
                return out;
            }
            let base = buf.as_ptr() as *const u8;
            let len = buf.len() * 8;
            let mut off = 0usize;
            loop {
                if off + size_of::<Spi>() > len {
                    break;
                }
                let e = &*(base.add(off) as *const Spi);
                let pid = e.pid as u32;
                let exe = if e.image_buf.is_null() || e.image_len == 0 {
                    if pid == 0 { "Idle".to_string() } else { String::new() }
                } else {
                    String::from_utf16_lossy(std::slice::from_raw_parts(e.image_buf, e.image_len as usize / 2))
                };
                out.push(Raw {
                    pid,
                    ppid: e.ppid as u32,
                    exe,
                    threads: e.threads,
                    session: e.session,
                    created: e.create_time.max(0) as u64,
                    cpu: (e.user_time.max(0) + e.kernel_time.max(0)) as u64,
                    mem: if e.ws_private > 0 { e.ws_private as u64 } else { e.ws as u64 },
                    ws: e.ws as u64,
                    commit: e.private_pages as u64,
                });
                if e.next == 0 {
                    break;
                }
                off += e.next as usize;
            }
        }
        out
    }

    /// This process's integrity level (the last sub-authority of its label SID).
    pub fn own_integrity() -> Option<u32> {
        unsafe {
            let mut tok = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
                return None;
            }
            let mut need = 0u32;
            GetTokenInformation(tok, TokenIntegrityLevel, null_mut(), 0, &mut need);
            let mut buf: Vec<u64> = vec![0; need as usize / 8 + 1];
            let ok = need > 0 && GetTokenInformation(tok, TokenIntegrityLevel, buf.as_mut_ptr() as *mut c_void, (buf.len() * 8) as u32, &mut need) != 0;
            CloseHandle(tok);
            if !ok {
                return None;
            }
            let sid = (*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
            let n = *GetSidSubAuthorityCount(sid);
            (n > 0).then(|| *GetSidSubAuthority(sid, (n - 1) as u32))
        }
    }

    /// The program file — the one thing the kernel list does not give.
    pub fn path_of(pid: u32) -> Option<String> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut n = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut n) != 0;
            CloseHandle(h);
            ok.then(|| String::from_utf16_lossy(&buf[..n as usize]))
        }
    }

    unsafe extern "system" fn window_cb(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
        let set = &mut *(lparam as *mut HashSet<u32>);
        if IsWindowVisible(hwnd) != 0 && GetWindow(hwnd, GW_OWNER).is_null() && GetWindowTextLengthW(hwnd) > 0 {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            set.insert(pid);
        }
        1
    }

    /// PIDs with a visible, unowned, titled top-level window on this desktop.
    pub fn window_pids() -> HashSet<u32> {
        let mut set: HashSet<u32> = HashSet::new();
        unsafe {
            EnumWindows(Some(window_cb), &mut set as *mut _ as LPARAM);
        }
        set
    }

    /// Running Win32 services by their process.
    pub fn services() -> HashMap<u32, Vec<String>> {
        let mut out: HashMap<u32, Vec<String>> = HashMap::new();
        unsafe {
            let scm = OpenSCManagerW(null(), null(), SC_MANAGER_ENUMERATE_SERVICE);
            if scm.is_null() {
                return out;
            }
            // u64 words: the entries hold pointers and must be 8-byte aligned. 256 KB is
            // the most the call takes (more fails outright); the resume handle pages on.
            let mut buf: Vec<u64> = vec![0; 32 * 1024];
            let mut resume = 0u32;
            for _ in 0..16 {
                let (mut need, mut count) = (0u32, 0u32);
                let ok = EnumServicesStatusExW(
                    scm,
                    SC_ENUM_PROCESS_INFO,
                    SERVICE_WIN32,
                    SERVICE_ACTIVE,
                    buf.as_mut_ptr() as *mut u8,
                    (buf.len() * 8) as u32,
                    &mut need,
                    &mut count,
                    &mut resume,
                    null(),
                );
                let more = ok == 0 && GetLastError() == ERROR_MORE_DATA;
                let items = std::slice::from_raw_parts(buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW, count as usize);
                for it in items {
                    let pid = it.ServiceStatusProcess.dwProcessId;
                    if pid != 0 {
                        out.entry(pid).or_default().push(from_pwstr(it.lpServiceName));
                    }
                }
                if !more {
                    break;
                }
            }
            CloseServiceHandle(scm);
        }
        for v in out.values_mut() {
            v.sort();
        }
        out
    }

    /// Listening TCP ports by process (IPv4 and IPv6).
    pub fn listeners() -> HashMap<u32, Vec<u16>> {
        let mut out: HashMap<u32, Vec<u16>> = HashMap::new();
        for af in [AF_INET, AF_INET6] {
            unsafe {
                let mut size = 0u32;
                GetExtendedTcpTable(null_mut(), &mut size, 0, af as u32, TCP_TABLE_OWNER_PID_LISTENER, 0);
                if size == 0 {
                    continue;
                }
                let mut buf: Vec<u64> = vec![0; size as usize / 8 + 64];
                size = (buf.len() * 8) as u32;
                if GetExtendedTcpTable(buf.as_mut_ptr() as *mut c_void, &mut size, 0, af as u32, TCP_TABLE_OWNER_PID_LISTENER, 0) != 0 {
                    continue;
                }
                if af == AF_INET {
                    let t = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
                    for r in std::slice::from_raw_parts(t.table.as_ptr(), t.dwNumEntries as usize) {
                        out.entry(r.dwOwningPid).or_default().push(u16::from_be((r.dwLocalPort & 0xffff) as u16));
                    }
                } else {
                    let t = &*(buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID);
                    for r in std::slice::from_raw_parts(t.table.as_ptr(), t.dwNumEntries as usize) {
                        out.entry(r.dwOwningPid).or_default().push(u16::from_be((r.dwLocalPort & 0xffff) as u16));
                    }
                }
            }
        }
        for v in out.values_mut() {
            v.sort_unstable();
            v.dedup();
        }
        out
    }

    pub struct Mem {
        pub total: u64,
        pub avail: u64,
        pub commit: u64,
        pub commit_limit: u64,
        pub kernel_paged: u64,
        pub kernel_nonpaged: u64,
        pub cache: u64,
    }

    pub fn memory() -> Option<Mem> {
        unsafe {
            let mut ms: MEMORYSTATUSEX = zeroed();
            ms.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut ms) == 0 {
                return None;
            }
            let mut pi: PERFORMANCE_INFORMATION = zeroed();
            pi.cb = size_of::<PERFORMANCE_INFORMATION>() as u32;
            let ok = K32GetPerformanceInfo(&mut pi, pi.cb) != 0;
            let pg = pi.PageSize as u64;
            Some(Mem {
                total: ms.ullTotalPhys,
                avail: ms.ullAvailPhys,
                commit: if ok { pi.CommitTotal as u64 * pg } else { 0 },
                commit_limit: if ok { pi.CommitLimit as u64 * pg } else { 0 },
                kernel_paged: if ok { pi.KernelPaged as u64 * pg } else { 0 },
                kernel_nonpaged: if ok { pi.KernelNonpaged as u64 * pg } else { 0 },
                cache: if ok { pi.SystemCache as u64 * pg } else { 0 },
            })
        }
    }

    /// (idle, kernel+user) in 100 ns — kernel time includes idle.
    pub fn system_times() -> Option<(u64, u64)> {
        unsafe {
            let (mut i, mut k, mut u): (FILETIME, FILETIME, FILETIME) = (zeroed(), zeroed(), zeroed());
            (GetSystemTimes(&mut i, &mut k, &mut u) != 0).then(|| (ft(&i), ft(&k) + ft(&u)))
        }
    }

    /// The largest graphics adapter's memory (the RTX, not the iGPU).
    pub fn vram_total() -> Option<u64> {
        let class = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
        let value = wide("HardwareInformation.qwMemorySize");
        let mut best: Option<u64> = None;
        for i in 0..16 {
            let sub = wide(&format!("{class}\\{i:04}"));
            let mut v = 0u64;
            let mut cb = 8u32;
            let r = unsafe {
                RegGetValueW(HKEY_LOCAL_MACHINE, sub.as_ptr(), value.as_ptr(), RRF_RT_ANY, null_mut(), &mut v as *mut u64 as *mut c_void, &mut cb)
            };
            if r == 0 && cb == 8 && v > 0 {
                best = Some(best.map_or(v, |b: u64| b.max(v)));
            }
        }
        best
    }

    /// GPU memory counters (Windows "GPU Process Memory" / "GPU Adapter Memory").
    pub struct Pdh {
        q: PDH_HQUERY,
        per_proc: PDH_HCOUNTER,
        adapter: PDH_HCOUNTER,
    }

    impl Pdh {
        pub fn open() -> Result<Pdh, String> {
            unsafe {
                let mut q: PDH_HQUERY = null_mut();
                let r = PdhOpenQueryW(null(), 0, &mut q);
                if r != 0 {
                    return Err(format!("PdhOpenQuery 0x{r:08X}"));
                }
                let mut a: PDH_HCOUNTER = null_mut();
                let mut b: PDH_HCOUNTER = null_mut();
                // Per process "Local Usage" (what sits in VRAM now), not "Dedicated Usage":
                // here dwm reported 59 GB "dedicated" on a 16 GB card (12-20) while its
                // local use was 1.6 GB and the processes' local uses add up to the adapter's.
                let r1 = PdhAddEnglishCounterW(q, wide(r"\GPU Process Memory(*)\Local Usage").as_ptr(), 0, &mut a);
                let r2 = PdhAddEnglishCounterW(q, wide(r"\GPU Adapter Memory(*)\Dedicated Usage").as_ptr(), 0, &mut b);
                if r1 != 0 || r2 != 0 {
                    PdhCloseQuery(q);
                    return Err(format!("GPU 카운터를 열지 못함 (0x{r1:08X} / 0x{r2:08X})"));
                }
                Ok(Pdh { q, per_proc: a, adapter: b })
            }
        }

        /// (VRAM bytes by PID, that adapter's dedicated use, adapters in use) — all on
        /// the one adapter using the most (the RTX, not the iGPU), so the sum, the
        /// total and the card's size speak of the same card (review 2-10).
        pub fn read(&self) -> Result<(HashMap<u32, u64>, u64, usize), String> {
            let r = unsafe { PdhCollectQueryData(self.q) };
            if r != 0 {
                return Err(format!("PdhCollectQueryData 0x{r:08X}"));
            }
            let adapters = array(self.adapter)?;
            let (main, used, in_use) = main_adapter(&adapters);
            let mut by_pid: HashMap<u32, u64> = HashMap::new();
            for (name, v) in array(self.per_proc)? {
                if luid_of(&name) != main {
                    continue;
                }
                if let Some(pid) = pid_of_instance(&name) {
                    *by_pid.entry(pid).or_default() += v.max(0) as u64;
                }
            }
            Ok((by_pid, used, in_use))
        }
    }

    impl Drop for Pdh {
        fn drop(&mut self) {
            unsafe {
                PdhCloseQuery(self.q);
            }
        }
    }

    fn array(c: PDH_HCOUNTER) -> Result<Vec<(String, i64)>, String> {
        unsafe {
            let (mut size, mut count) = (0u32, 0u32);
            let r = PdhGetFormattedCounterArrayW(c, PDH_FMT_LARGE, &mut size, &mut count, null_mut());
            if r == 0 {
                return Ok(Vec::new());
            }
            if r != PDH_MORE_DATA {
                return Err(format!("PdhGetFormattedCounterArray 0x{r:08X}"));
            }
            let mut buf: Vec<u64> = vec![0; size as usize / 8 + 1];
            let r = PdhGetFormattedCounterArrayW(c, PDH_FMT_LARGE, &mut size, &mut count, buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W);
            if r != 0 {
                return Err(format!("PdhGetFormattedCounterArray 0x{r:08X}"));
            }
            let items = std::slice::from_raw_parts(buf.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W, count as usize);
            Ok(items
                .iter()
                .filter(|it| it.FmtValue.CStatus == PDH_CSTATUS_VALID_DATA || it.FmtValue.CStatus == PDH_CSTATUS_NEW_DATA)
                .map(|it| (from_pwstr(it.szName), it.FmtValue.Anonymous.largeValue))
                .collect())
        }
    }

    /// "pid_1234_luid_0x00000000_0x0000D1F0_phys_0" and the adapter's own
    /// "luid_0x00000000_0x0000D1F0_phys_0" → "luid_0x00000000_0x0000D1F0_phys_0"
    pub fn luid_of(name: &str) -> &str {
        name.find("luid_").map_or(name, |i| &name[i..])
    }

    /// The adapter using the most dedicated memory: (its luid, its use, how many
    /// adapters use any).
    pub fn main_adapter(adapters: &[(String, i64)]) -> (String, u64, usize) {
        let mut by: HashMap<&str, u64> = HashMap::new();
        for (n, v) in adapters {
            *by.entry(luid_of(n)).or_default() += (*v).max(0) as u64;
        }
        let in_use = by.values().filter(|v| **v > 0).count();
        let (main, used) = by.into_iter().max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(a.0))).map(|(k, v)| (k.to_string(), v)).unwrap_or_default();
        (main, used, in_use)
    }

    /// "pid_1234_luid_0x00000000_0x0000D1F0_phys_0" → 1234
    pub fn pid_of_instance(name: &str) -> Option<u32> {
        let rest = name.strip_prefix("pid_")?;
        rest.split('_').next()?.parse().ok()
    }

    /// End one process — only if it is still the one that was shown (same creation time).
    pub fn terminate(pid: u32, created: u64) -> Result<(), String> {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
            if h.is_null() {
                return Err(err_text(GetLastError()));
            }
            let (mut c, mut e, mut k, mut u): (FILETIME, FILETIME, FILETIME, FILETIME) = (zeroed(), zeroed(), zeroed(), zeroed());
            if GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) == 0 || ft(&c) != created {
                CloseHandle(h);
                return Err("그 사이 끝나고 다른 프로그램이 같은 PID 를 받았습니다 — 건드리지 않음".into());
            }
            // Already exited (someone still holds a handle, so the PID is not free yet).
            // The process handle is signalled once it has ended — unlike the exit code,
            // a process that really returned 259 (STILL_ACTIVE) reads right (review 2-11).
            if WaitForSingleObject(h, 0) == WAIT_OBJECT_0 {
                CloseHandle(h);
                return Err("이미 끝났습니다".into());
            }
            let ok = TerminateProcess(h, 1) != 0;
            let err = GetLastError();
            CloseHandle(h);
            if ok {
                Ok(())
            } else {
                Err(err_text(err))
            }
        }
    }

    fn err_text(code: u32) -> String {
        match code {
            ERROR_ACCESS_DENIED => "접근 거부 — 보호된 프로세스이거나 이 창의 권한 밖".into(),
            ERROR_INVALID_PARAMETER => "이미 끝났습니다".into(),
            c => format!("Windows 오류 {c}"),
        }
    }
}

/// Keeps what a CPU % needs between looks (and the GPU counters, which must be
/// opened once and read from the same thread).
pub struct Sampler {
    prev: HashMap<u32, (u64, u64)>,
    /// Program file by (PID, creation time) — opened once per process, not every look.
    paths: HashMap<(u32, u64), Option<String>>,
    prev_at: Option<Instant>,
    prev_sys: Option<(u64, u64)>,
    pdh: Option<Result<win::Pdh, String>>,
    vram_total: Option<Option<u64>>,
    cpus: u32,
    integrity: Option<u32>,
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sampler {
    pub fn new() -> Self {
        let cpus = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1).max(1);
        Self { prev: HashMap::new(), paths: HashMap::new(), prev_at: None, prev_sys: None, pdh: None, vram_total: None, cpus, integrity: win::own_integrity() }
    }

    pub fn sample(&mut self) -> ProcSnap {
        let t0 = Instant::now();
        let raws = win::snapshot();
        let wins = win::window_pids();
        let svcs = win::services();
        let ports = win::listeners();
        let pdh = self.pdh.get_or_insert_with(win::Pdh::open);
        let (vram, vram_used, vram_adapters, vram_error) = match pdh {
            Ok(q) => match q.read() {
                Ok((m, used, n)) => (m, Some(used), n, None),
                Err(e) => (HashMap::new(), None, 0, Some(e)),
            },
            Err(e) => (HashMap::new(), None, 0, Some(e.clone())),
        };
        let vram_total = *self.vram_total.get_or_insert_with(win::vram_total);
        let now = Instant::now();
        let wall = self.prev_at.map(|t| now.duration_since(t).as_secs_f64() * 1e7 * self.cpus as f64);
        let mut next: HashMap<u32, (u64, u64)> = HashMap::new();
        let mut rows = Vec::with_capacity(raws.len());
        let mut paths: HashMap<(u32, u64), Option<String>> = HashMap::new();
        for r in raws {
            let name = strip_exe(&r.exe).to_string();
            let key = (r.pid, r.created);
            let path = match self.paths.remove(&key) {
                Some(p) => p,
                None if r.pid > 4 => win::path_of(r.pid),
                None => None,
            };
            paths.insert(key, path.clone());
            let mut row = ProcRow {
                pid: r.pid,
                ppid: r.ppid,
                name,
                path,
                session: Some(r.session),
                threads: r.threads,
                mem: r.mem,
                ws: r.ws,
                commit: r.commit,
                vram: vram.get(&r.pid).copied().unwrap_or(0),
                window: wins.contains(&r.pid),
                services: svcs.get(&r.pid).cloned().unwrap_or_default(),
                ports: ports.get(&r.pid).cloned().unwrap_or_default(),
                access: true,
                created: r.created,
                cpu: None,
            };
            if let (Some(w), Some(&(c0, t0))) = (wall, self.prev.get(&r.pid)) {
                if c0 == r.created && w > 0.0 && r.cpu >= t0 {
                    row.cpu = Some(((r.cpu - t0) as f64 / w * 100.0).min(100.0) as f32);
                }
            }
            next.insert(r.pid, (r.created, r.cpu));
            rows.push(row);
        }
        self.paths = paths;
        let sys = win::system_times();
        let cpu = match (self.prev_sys, sys) {
            (Some((i0, b0)), Some((i1, b1))) if b1 > b0 => Some((1.0 - (i1.saturating_sub(i0)) as f64 / (b1 - b0) as f64).clamp(0.0, 1.0) as f32 * 100.0),
            _ => None,
        };
        self.prev = next;
        self.prev_at = Some(now);
        self.prev_sys = sys;
        let mut totals = Totals { cpu, cpus: self.cpus, vram_used, vram_total, vram_adapters, ..Default::default() };
        if let Some(m) = win::memory() {
            totals.ram_total = m.total;
            totals.ram_avail = m.avail;
            totals.commit = m.commit;
            totals.commit_limit = m.commit_limit;
            totals.kernel_paged = m.kernel_paged;
            totals.kernel_nonpaged = m.kernel_nonpaged;
            totals.cache = m.cache;
        }
        ProcSnap {
            rows,
            totals,
            at: Some(Instant::now()),
            took_ms: t0.elapsed().as_millis() as u64,
            vram_error,
            integrity: self.integrity,
        }
    }

    /// Whether the next look should come soon (no CPU % yet).
    pub fn warming(&self) -> bool {
        self.prev_at.is_none()
    }
}

fn sampler_loop(snap: Arc<Mutex<ProcSnap>>, active: Arc<AtomicBool>, wake: Receiver<()>) {
    let mut s = Sampler::new();
    loop {
        if active.load(Ordering::Relaxed) {
            let shot = s.sample();
            if let Ok(mut g) = snap.lock() {
                *g = shot;
            }
        }
        // The first look has no CPU % — the second comes quickly.
        let wait = if active.load(Ordering::Relaxed) && s.warming() { Duration::from_millis(700) } else { Duration::from_secs(2) };
        match wake.recv_timeout(wait) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

// ---------------------------------------------------------------- page state

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Mem,
    Cpu,
    Vram,
    Name,
}

impl Sort {
    pub const ALL: [Sort; 4] = [Sort::Mem, Sort::Cpu, Sort::Vram, Sort::Name];
    pub fn label(self) -> &'static str {
        match self {
            Sort::Mem => "메모리",
            Sort::Cpu => "CPU",
            Sort::Vram => "VRAM",
            Sort::Name => "이름",
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Sort::Mem => "mem",
            Sort::Cpu => "cpu",
            Sort::Vram => "vram",
            Sort::Name => "name",
        }
    }
}

/// The kill dialog: what was on screen when [강제 종료] was clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KidMark {
    Plain,
    Warn,
    Skip,
}

/// One line per child for the dialog: the ones with warnings first, then plain
/// ones, then the protected ones that [하위까지] skips.
pub fn kid_lines(kids: &[ProcRow], self_pid: u32) -> Vec<(String, KidMark)> {
    let mut out: Vec<(String, KidMark)> = kids
        .iter()
        .map(|k| match blocked(k, self_pid) {
            Some(why) => (format!("{} {} — 보호라 건너뜀: {why}", k.name, k.pid), KidMark::Skip),
            None => {
                let w = warnings(k);
                if w.is_empty() {
                    (format!("{} {} · {}", k.name, k.pid, fmt_bytes(k.mem)), KidMark::Plain)
                } else {
                    (format!("{} {} · {} — 주의: {}", k.name, k.pid, fmt_bytes(k.mem), w.join(" / ")), KidMark::Warn)
                }
            }
        })
        .collect();
    out.sort_by_key(|(_, m)| match m {
        KidMark::Warn => 0,
        KidMark::Plain => 1,
        KidMark::Skip => 2,
    });
    out
}

#[derive(Debug, Clone)]
pub struct KillAsk {
    pub row: ProcRow,
    pub kids: Vec<ProcRow>,
    pub warnings: Vec<String>,
}

pub type KillFn = Box<dyn FnMut(u32, u64) -> Result<(), String>>;

pub struct ProcsUi {
    pub snap: Arc<Mutex<ProcSnap>>,
    active: Arc<AtomicBool>,
    wake: Sender<()>,
    pub sort: Sort,
    pub filter: String,
    pub only_bg: bool,
    pub show: usize,
    pub ask: Option<KillAsk>,
    pub result: Option<(bool, String)>,
    pub self_pid: u32,
    /// Tests end nothing: they record what would have been ended.
    pub kill_fn: Option<KillFn>,
}

pub const PAGE: usize = 50;

impl ProcsUi {
    fn with(snap: Arc<Mutex<ProcSnap>>, active: Arc<AtomicBool>, wake: Sender<()>) -> Self {
        Self {
            snap,
            active,
            wake,
            sort: Sort::Mem,
            filter: String::new(),
            only_bg: false,
            show: PAGE,
            ask: None,
            result: None,
            self_pid: std::process::id(),
            kill_fn: None,
        }
    }

    pub fn spawn() -> Self {
        let snap = Arc::new(Mutex::new(ProcSnap::default()));
        let active = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let (s2, a2) = (snap.clone(), active.clone());
        std::thread::spawn(move || sampler_loop(s2, a2, rx));
        Self::with(snap, active, tx)
    }

    #[cfg(test)]
    pub fn detached() -> Self {
        Self::with(Arc::new(Mutex::new(ProcSnap::default())), Arc::new(AtomicBool::new(false)), channel().0)
    }

    pub fn set_active(&self, on: bool) {
        let was = self.active.swap(on, Ordering::Relaxed);
        if on && !was {
            let _ = self.wake.send(());
        }
    }

    pub fn refresh(&self) {
        let _ = self.wake.send(());
    }

    fn end(&mut self, pid: u32, created: u64) -> Result<(), String> {
        match self.kill_fn.as_mut() {
            Some(f) => f(pid, created),
            None => win::terminate(pid, created),
        }
    }

    /// End the asked one (and its children when `tree`): parent first, so it
    /// does not start them again. Says what happened in one line.
    pub fn run_kill(&mut self, ask: KillAsk, tree: bool) {
        let label = format!("{} (PID {})", ask.row.name, ask.row.pid);
        let first = self.end(ask.row.pid, ask.row.created);
        let mut msg = match &first {
            Ok(()) => format!("{label} 을(를) 끝냈습니다"),
            Err(e) => format!("{label} 을(를) 끝내지 못했습니다: {e}"),
        };
        let mut ok = first.is_ok();
        if tree && !ask.kids.is_empty() {
            let (mut done, mut skipped, mut failed) = (0usize, 0usize, Vec::new());
            for k in &ask.kids {
                if blocked(k, self.self_pid).is_some() {
                    skipped += 1;
                    continue;
                }
                match self.end(k.pid, k.created) {
                    Ok(()) => done += 1,
                    // Ended with its parent already.
                    Err(e) if e == "이미 끝났습니다" => done += 1,
                    Err(e) => failed.push(format!("{} {}: {e}", k.name, k.pid)),
                }
            }
            msg.push_str(&format!(" · 하위 {}개 중 {done}개 끝냄", ask.kids.len()));
            if skipped > 0 {
                msg.push_str(&format!(" · 보호라 건너뜀 {skipped}개"));
            }
            if !failed.is_empty() {
                ok = false;
                msg.push_str(&format!(" · 실패 {}개 ({})", failed.len(), failed.join(", ")));
            }
        }
        self.result = Some((ok, msg));
        self.refresh();
    }
}

/// The rows to show, in order, after the filter.
pub fn visible<'a>(rows: &'a [ProcRow], sort: Sort, filter: &str, only_bg: bool) -> Vec<&'a ProcRow> {
    let f = filter.trim().to_lowercase();
    let mut v: Vec<&ProcRow> = rows
        .iter()
        .filter(|r| r.pid != 0)
        .filter(|r| !only_bg || !r.window)
        .filter(|r| {
            f.is_empty()
                || r.name.to_lowercase().contains(&f)
                || r.pid.to_string() == f
                || r.path.as_deref().is_some_and(|p| p.to_lowercase().contains(&f))
                || r.services.iter().any(|s| s.to_lowercase().contains(&f))
                || r.ports.iter().any(|p| p.to_string() == f)
        })
        .collect();
    match sort {
        Sort::Mem => v.sort_by(|a, b| b.mem.cmp(&a.mem).then(a.pid.cmp(&b.pid))),
        Sort::Cpu => v.sort_by(|a, b| {
            b.cpu.unwrap_or(-1.0).partial_cmp(&a.cpu.unwrap_or(-1.0)).unwrap_or(std::cmp::Ordering::Equal).then(b.mem.cmp(&a.mem))
        }),
        Sort::Vram => v.sort_by(|a, b| b.vram.cmp(&a.vram).then(b.mem.cmp(&a.mem))),
        Sort::Name => v.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.pid.cmp(&b.pid))),
    }
    v
}

/// The second line of a row: what it is.
pub fn describe(r: &ProcRow) -> String {
    let mut parts = vec![format!("PID {}", r.pid)];
    if !r.window {
        parts.push("창 없음".into());
    }
    if !r.services.is_empty() {
        let s = if r.services.len() > 3 {
            format!("{} 외 {}개", r.services[..3].join(", "), r.services.len() - 3)
        } else {
            r.services.join(", ")
        };
        parts.push(format!("서비스 {s}"));
    }
    if !r.ports.is_empty() {
        let ours: Vec<String> = r
            .ports
            .iter()
            .map(|p| match our_port(*p) {
                Some((what, _)) => format!("{p}({what})"),
                None => p.to_string(),
            })
            .collect();
        parts.push(format!("포트 {}", ours.join(", ")));
    }
    if r.session == Some(0) {
        parts.push("세션 0".into());
    }
    if !r.access {
        parts.push("권한 밖 — 수치 모름".into());
    }
    if let Some(p) = &r.path {
        parts.push(p.clone());
    }
    parts.join(" · ")
}

// ---------------------------------------------------------------- page

const COL_MEM: f32 = 76.0;
const COL_CPU: f32 = 52.0;
const COL_VRAM: f32 = 70.0;
const COL_BTN: f32 = 84.0;

/// A column of fixed width (right-aligned), so every row's numbers line up
/// whatever the button or the number next to it is.
fn cell<R>(ui: &mut egui::Ui, w: f32, h: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.allocate_ui_with_layout(egui::vec2(w, h), egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.set_min_width(w);
        add(ui)
    })
    .inner
}

fn num(ui: &mut egui::Ui, w: f32, text: String, color: egui::Color32) -> egui::Response {
    cell(ui, w, theme::Metrics::BTN_MIN_H, |ui| {
        ui.label(egui::RichText::new(text).size(theme::Metrics::FONT_SMALL).color(color).monospace())
    })
}

impl crate::App {
    pub(crate) fn render_procs(
        &mut self,
        ui: &mut egui::Ui,
        layout: crate::LayoutSpec,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
    ) {
        let snap = self.procs.snap.lock().map(|g| g.clone()).unwrap_or_default();
        let preview = crate::resident::preview();
        let gap = if layout.compact_h { 6.0 } else { 10.0 };
        let t = &snap.totals;

        ui.horizontal_wrapped(|ui| {
            section_title(ui, p, "프로그램 강제종료");
            let (bg, fg, label) = match snap.at {
                Some(_) => (p.neutral_bg, p.neutral_fg, format!("2초마다 · {}개 · 읽기 {}ms", snap.rows.len(), snap.took_ms)),
                None => (p.neutral_bg, p.neutral_fg, "읽는 중…".to_string()),
            };
            theme::pill_frame(bg).show(ui, |ui| {
                ui.label(egui::RichText::new(label).size(theme::Metrics::FONT_TINY).color(fg).strong());
            });
        });
        ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });
        theme::card_frame(p, layout.compact_h).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if snap.at.is_none() {
                small(ui, "프로세스 목록을 읽는 중… (1초 안팎)", p.text_muted);
            } else {
                let used = t.ram_total.saturating_sub(t.ram_avail);
                let mut line = format!("RAM 사용 {} / {}", fmt_bytes(used), fmt_bytes(t.ram_total));
                if t.commit_limit > 0 {
                    line.push_str(&format!(" · 커밋 {} / {}", fmt_bytes(t.commit), fmt_bytes(t.commit_limit)));
                }
                match t.cpu {
                    Some(c) => line.push_str(&format!(" · CPU {c:.0}% ({}스레드)", t.cpus)),
                    None => line.push_str(" · CPU 재는 중"),
                }
                small(ui, line, p.text);
                // What no process row shows: the kernel's and drivers' own memory.
                let np_hot = t.kernel_nonpaged > 2 * 1_073_741_824;
                small(
                    ui,
                    format!(
                        "목록에 안 잡히는 메모리 — 커널 비페이지 풀 {} · 페이지 풀 {} · 시스템 캐시 {}{}",
                        fmt_bytes(t.kernel_nonpaged),
                        fmt_bytes(t.kernel_paged),
                        fmt_bytes(t.cache),
                        if np_hot { " — 비페이지 풀이 큽니다: 드라이버 누수 의심 (tools\\Check-PoolTags.ps1, 관리자)" } else { "" }
                    ),
                    if np_hot { p.warn_fg } else { p.text_muted },
                );
                let vsum: u64 = snap.rows.iter().map(|r| r.vram).sum();
                match (t.vram_used, &snap.vram_error) {
                    (Some(u), _) => {
                        // One card in use: its size next to its use. More: the use is the
                        // busiest card's and no size is claimed for it (review 2-10).
                        let total = match (t.vram_total, t.vram_adapters) {
                            (Some(v), 0 | 1) => format!(" / {}", fmt_bytes(v)),
                            (_, n) if n > 1 => " (가장 많이 쓰는 GPU)".into(),
                            _ => String::new(),
                        };
                        small(
                            ui,
                            format!(
                                "VRAM 사용 {}{total} · 목록의 프로세스 합 {} · 목록에 안 잡힌 것 {} (드라이버·커널·이 창 권한 밖)",
                                fmt_bytes(u),
                                fmt_bytes(vsum),
                                fmt_bytes(u.saturating_sub(vsum))
                            ),
                            p.text_muted,
                        );
                    }
                    (None, Some(e)) => small_trunc(ui, &format!("VRAM 을 읽지 못했습니다: {e}"), p.warn_fg),
                    (None, None) => {}
                }
            }
            match snap.integrity {
                Some(v) if v < 0x2000 => {
                    small(
                        ui,
                        format!(
                            "이 창 권한 {} — Windows 가 일부 프로세스만 보여 주고 끄기도 막힐 수 있습니다 (지금 {}개). exe 가 있는 폴더의 Low 무결성 표시가 상속된 탓일 수 있습니다.",
                            integrity_label(v),
                            snap.rows.len()
                        ),
                        p.error_fg,
                    );
                }
                Some(v) if v < 0x3000 => {
                    small(ui, format!("이 창 권한 {} — 관리자 권한 프로그램은 끌 수 없습니다 ('GPU 모드.bat' 로 열면 관리자)", integrity_label(v)), p.warn_fg);
                }
                Some(v) => {
                    small(ui, format!("이 창 권한 {}", integrity_label(v)), p.text_muted);
                }
                None => {}
            }
            if preview {
                small(ui, format!("미리보기({}) — 보기만 하고 강제 종료를 잠갔습니다.", crate::resident::root()), p.warn_fg);
            }

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                small(ui, "정렬", p.text_muted);
                for s in Sort::ALL {
                    let colors = if self.procs.sort == s { (p.primary_bg, p.primary_fg, p.primary_bg) } else { tone(p, Tone::Plain) };
                    if button(ui, p, buttons, || format!("procs:sort:{}", s.key()), s.label(), true, colors).clicked() {
                        self.procs.sort = s;
                        self.procs.show = PAGE;
                    }
                }
                let bg_colors = if self.procs.only_bg { (p.primary_bg, p.primary_fg, p.primary_bg) } else { tone(p, Tone::Plain) };
                if button(ui, p, buttons, || "procs:only_bg".into(), "창 없는 것만", true, bg_colors)
                    .on_hover_text("작업 표시줄에 창이 없는 백그라운드 프로그램만")
                    .clicked()
                {
                    self.procs.only_bg = !self.procs.only_bg;
                    self.procs.show = PAGE;
                }
                if button(ui, p, buttons, || "procs:refresh".into(), "새로 고침", true, tone(p, Tone::Plain)).clicked() {
                    self.procs.refresh();
                }
            });
            ui.horizontal(|ui| {
                small(ui, "찾기", p.text_muted);
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.procs.filter)
                        .hint_text("이름 · PID · 경로 · 서비스 · 포트")
                        .desired_width((ui.available_width() - 8.0).clamp(80.0, 320.0)),
                );
                crate::push_metric_rect(buttons, "procs:box:filter", r.rect);
                if r.changed() {
                    self.procs.show = PAGE;
                }
            });
            small(
                ui,
                "창 없음 = 이 화면에 창이 없는 백그라운드 프로그램 · 회색 [보호] = 끄면 Windows·원격 접속·한글 입력이 멈추는 것이라 막음",
                p.text_muted,
            );
            if let Some((ok, msg)) = &self.procs.result {
                small(ui, msg.clone(), if *ok { p.success_fg } else { p.error_fg });
            }
        });
        ui.add_space(gap);

        let rows = visible(&snap.rows, self.procs.sort, &self.procs.filter, self.procs.only_bg);
        let total = rows.len();
        section_title(ui, p, &format!("프로세스 ({total}{})", if total > self.procs.show { format!(" 중 {}", self.procs.show) } else { String::new() }));
        ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });
        let mut ask: Option<KillAsk> = None;
        let card = theme::card_frame(p, layout.compact_h).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let wide = ui.available_width() >= 560.0;
            if wide {
                // Column heads, aligned with the numbers below.
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), 18.0),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.add_space(6.0);
                        cell(ui, COL_BTN, 18.0, |_| {});
                        for (w, h) in [(COL_VRAM, "VRAM"), (COL_CPU, "CPU"), (COL_MEM, "메모리")] {
                            cell(ui, w, 18.0, |ui| small(ui, h, p.text_muted));
                        }
                        ui.allocate_ui_with_layout(egui::vec2(ui.available_width().max(1.0), 18.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add_space(6.0);
                            small(ui, "이름", p.text_muted);
                        });
                    },
                );
                ui.painter().hline(ui.min_rect().x_range(), ui.min_rect().bottom(), egui::Stroke::new(1.0, p.border));
            }
            if snap.at.is_some() && rows.is_empty() {
                small(ui, "없음 — 찾기·'창 없는 것만'을 바꿔 보세요", p.text_muted);
            }
            for r in rows.iter().take(self.procs.show) {
                // The row's widgets are keyed by the process, not by their place in the
                // list: the list re-sorts every 2 s, and a press on one row and release
                // after two rows swapped must not open another process's dialog (review 2-9).
                if let Some(a) = ui.push_id(("proc", r.pid, r.created), |ui| self.proc_row(ui, p, buttons, r, &snap.rows, wide, preview)).inner {
                    ask = Some(a);
                }
            }
            if total > self.procs.show {
                ui.add_space(4.0);
                let more = (total - self.procs.show).min(PAGE);
                if button(ui, p, buttons, || "procs:more".into(), &format!("더 보기 (+{more})"), true, tone(p, Tone::Plain)).clicked() {
                    self.procs.show += PAGE;
                }
            }
        });
        crate::push_metric_rect(buttons, "procs:box:list", card.response.rect);
        if ask.is_some() {
            self.procs.ask = ask;
        }

        if let Some(a) = self.procs.ask.clone() {
            self.render_kill_confirm(ui.ctx(), a, p, buttons);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn proc_row(
        &mut self,
        ui: &mut egui::Ui,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
        r: &ProcRow,
        all: &[ProcRow],
        wide: bool,
        preview: bool,
    ) -> Option<KillAsk> {
        let mut ask = None;
        let why = blocked(r, self.procs.self_pid);
        let mem = if r.access { fmt_bytes(r.mem) } else { "?".into() };
        let cpu = match r.cpu {
            Some(c) => format!("{c:.1}%"),
            None if r.access => "…".into(),
            None => "?".into(),
        };
        let vram = if r.vram > 0 { fmt_bytes(r.vram) } else { "-".into() };
        let hot = |v: bool| if v { p.warn_fg } else { p.text };
        let bg = ui.painter().add(egui::Shape::Noop);
        let inner = egui::Frame::new().inner_margin(egui::Margin::symmetric(6, 3)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            let w = ui.available_width();
            ui.allocate_ui_with_layout(egui::vec2(w, theme::Metrics::BTN_MIN_H), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (key, label, enabled, colors, hover) = match why {
                    Some(w) => (format!("procs:locked:{}", r.pid), "보호", false, tone(p, Tone::Plain), format!("막음 — {w}")),
                    None => (
                        format!("procs:kill:{}", r.pid),
                        "강제 종료",
                        !preview,
                        tone(p, Tone::Stop),
                        "확인 창이 뜹니다 (하위 프로세스까지 끌지도 고를 수 있음)".to_string(),
                    ),
                };
                let b = cell(ui, COL_BTN, theme::Metrics::BTN_MIN_H, |ui| button(ui, p, buttons, || key, label, enabled, colors)).on_hover_text(hover);
                if b.clicked() {
                    ask = Some(KillAsk { row: r.clone(), kids: descendants(all, r), warnings: warnings(r) });
                }
                if wide {
                    num(ui, COL_VRAM, vram.clone(), hot(r.vram >= 1_073_741_824));
                    num(ui, COL_CPU, cpu.clone(), hot(r.cpu.unwrap_or(0.0) >= 25.0));
                    num(ui, COL_MEM, mem.clone(), hot(r.mem >= 2 * 1_073_741_824)).on_hover_text(format!(
                        "개인 작업 집합 {} · 작업 집합 {} · 개인 커밋 {} · 스레드 {}",
                        fmt_bytes(r.mem),
                        fmt_bytes(r.ws),
                        fmt_bytes(r.commit),
                        r.threads
                    ));
                }
                let lw = ui.available_width().max(1.0);
                ui.allocate_ui_with_layout(egui::vec2(lw, theme::Metrics::BTN_MIN_H), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let color = if why.is_some() { p.text_muted } else { p.text };
                    ui.add(egui::Label::new(egui::RichText::new(&r.name).color(color).strong()).truncate()).on_hover_text(&r.name);
                });
            });
            let mut sub = describe(r);
            if !wide {
                sub = format!("메모리 {mem} · CPU {cpu} · VRAM {vram} · {sub}");
            }
            small_trunc(ui, &sub, p.text_muted);
        });
        let rect = inner.response.rect;
        if ui.rect_contains_pointer(rect) {
            ui.painter().set(bg, egui::Shape::rect_filled(rect, egui::CornerRadius::same(4), p.neutral_bg));
        }
        ui.painter().hline(rect.x_range(), rect.bottom(), egui::Stroke::new(1.0, p.border));
        ask
    }

    fn render_kill_confirm(&mut self, ctx: &egui::Context, a: KillAsk, p: &theme::Palette, buttons: &mut Vec<(String, egui::Rect)>) {
        let killable_kids = a.kids.iter().filter(|k| blocked(k, self.procs.self_pid).is_none()).count();
        let modal = egui::Modal::new(egui::Id::unique("procs_kill")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(1.0, 460.0));
            ui.heading(format!("{} 강제 종료", a.row.name));
            ui.label(format!(
                "PID {} · 메모리 {} · VRAM {}{}",
                a.row.pid,
                fmt_bytes(a.row.mem),
                if a.row.vram > 0 { fmt_bytes(a.row.vram) } else { "-".into() },
                a.row.path.as_deref().map(|p| format!("\n{p}")).unwrap_or_default()
            ));
            ui.label("저장하지 않은 작업은 사라집니다. 바로 끝내며 되돌릴 수 없습니다.");
            for w in &a.warnings {
                ui.label(egui::RichText::new(format!("주의: {w}")).color(p.warn_fg));
            }
            if !a.kids.is_empty() {
                // Every child, with what to know before [하위까지] ends it (review 2-8):
                // an engine or a service under a plain-looking parent must not hide
                // behind "…". Protected ones are listed apart, as skipped.
                let lines = kid_lines(&a.kids, self.procs.self_pid);
                let flagged = lines.iter().filter(|l| l.1 == KidMark::Warn).count();
                let skipped = lines.iter().filter(|l| l.1 == KidMark::Skip).count();
                let mut head = format!("하위 프로세스 {}개 — [하위까지] 끄는 것 {killable_kids}개", a.kids.len());
                if skipped > 0 {
                    head.push_str(&format!(" · 보호라 건너뜀 {skipped}개"));
                }
                if flagged > 0 {
                    head.push_str(&format!(" · 주의 {flagged}개"));
                }
                ui.label(egui::RichText::new(head).color(if flagged > 0 { p.warn_fg } else { p.text_muted }));
                egui::ScrollArea::vertical().id_salt("procs_kill_kids").max_height(160.0).auto_shrink([false, true]).show(ui, |ui| {
                    for (text, mark) in &lines {
                        let color = match mark {
                            KidMark::Warn => p.warn_fg,
                            KidMark::Skip | KidMark::Plain => p.text_muted,
                        };
                        ui.add(egui::Label::new(egui::RichText::new(text).size(theme::Metrics::FONT_SMALL).color(color)).wrap());
                    }
                });
            }
            ui.horizontal_wrapped(|ui| {
                let size = egui::vec2(56.0, theme::Metrics::BTN_MIN_H);
                let one = ui.add(theme::styled_button("이것만 종료", theme::Metrics::FONT_SMALL, true, size, true, p.danger_bg, p.danger_fg, p.danger_bg, p));
                crate::push_metric_rect(buttons, "procs:confirm:one", one.rect);
                let mut choice = None;
                if one.clicked() {
                    choice = Some(false);
                }
                if killable_kids > 0 {
                    let all = ui.add(theme::styled_button(
                        &format!("하위 {killable_kids}개까지 종료"),
                        theme::Metrics::FONT_SMALL,
                        true,
                        size,
                        true,
                        p.danger_bg,
                        p.danger_fg,
                        p.danger_bg,
                        p,
                    ));
                    crate::push_metric_rect(buttons, "procs:confirm:tree", all.rect);
                    if all.clicked() {
                        choice = Some(true);
                    }
                }
                let cancel = ui.add(egui::Button::new("취소").min_size(size));
                crate::push_metric_rect(buttons, "procs:cancel", cancel.rect);
                if cancel.clicked() {
                    ui.close();
                }
                choice
            })
            .inner
        });
        if modal.should_close() {
            self.procs.ask = None;
        } else if let Some(tree) = modal.inner {
            self.procs.ask = None;
            self.procs.run_kill(a, tree);
        }
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn row(pid: u32, ppid: u32, name: &str, mem_mb: u64) -> ProcRow {
        ProcRow {
            pid,
            ppid,
            name: name.into(),
            path: Some(format!(r"C:\Apps\{name}.exe")),
            session: Some(1),
            mem: mem_mb * 1_048_576,
            ws: mem_mb * 1_048_576,
            access: true,
            created: 1000 + pid as u64,
            cpu: Some(0.0),
            ..Default::default()
        }
    }

    pub(crate) fn sample_rows() -> Vec<ProcRow> {
        let mut v = vec![
            row(4, 0, "System", 1),
            row(900, 4, "svchost", 300),
            row(1200, 900, "chrome", 900),
            row(1300, 1200, "chrome", 400),
            row(1301, 1200, "chrome", 200),
            row(2000, 900, "Everything", 80),
            row(3000, 900, "python", 2500),
            row(3100, 900, "Hidden Updater", 1500),
        ];
        v[2].window = true;
        v[5].services = vec!["Everything".into()];
        v[6].ports = vec![8188];
        v[6].vram = 6 * 1_073_741_824;
        v[7].cpu = Some(37.5);
        // An older process that only shares a parent PID: not a child.
        let mut stranger = row(1400, 1200, "stranger", 10);
        stranger.created = 1;
        v.push(stranger);
        v
    }

    #[test]
    fn system_and_session_critical_processes_are_never_offered() {
        let me = 777;
        for n in ["System", "csrss", "svchost", "dwm", "ctfmon", "rdpclip", "explorer", "lsass", "Memory Compression", "SVCHOST"] {
            assert!(blocked(&row(10, 1, n, 1), me).is_some(), "{n} must be blocked");
        }
        assert!(blocked(&row(me, 1, "gpu-mode-panel", 1), me).is_some(), "the window itself");
        // Remote desktop client and logon/lock (review 2-4), and a raw name whose
        // extension is in another case.
        for n in ["mstsc", "msrdc", "userinit", "LockApp", "consent", "ctfmon.Exe", "MSTSC.EXE", "explorer.exe"] {
            assert!(blocked(&row(10, 1, n, 1), me).is_some(), "{n} must be blocked");
        }
        assert_eq!(strip_exe("ctfmon.Exe"), "ctfmon");
        assert_eq!(strip_exe("a.exe.exe"), "a.exe");
        assert_eq!(strip_exe("exe"), "exe");
        assert_eq!(strip_exe("한글.EXE"), "한글");
        assert_eq!(strip_exe("Code.exeX"), "Code.exeX");
        for n in ["chrome", "python", "node", "Everything", "steamwebhelper"] {
            assert!(blocked(&row(10, 1, n, 1), me).is_none(), "{n} may be ended");
        }
    }

    #[test]
    fn our_servers_services_and_shells_come_with_a_warning() {
        let rows = sample_rows();
        let py = rows.iter().find(|r| r.pid == 3000).unwrap();
        assert!(warnings(py).iter().any(|w| w.contains("ComfyUI") && w.contains("8188")));
        let ev = rows.iter().find(|r| r.pid == 2000).unwrap();
        assert!(warnings(ev).iter().any(|w| w.contains("서비스 Everything")));
        assert!(warnings(&row(5, 1, "pwsh", 30)).iter().any(|w| w.contains("셸")));
        assert!(warnings(&row(5, 1, "VmmemWSL", 30)).iter().any(|w| w.contains("wsl --shutdown")));
        assert!(warnings(&row(5, 1, "chrome", 30)).is_empty());
        // The NPU assistant (8585) lives at the bottom of '로컬 AI 모델', not '시스템 웹'.
        let mut npu = row(6, 1, "ovms", 30);
        npu.ports = vec![8585];
        let w = warnings(&npu);
        assert!(w.iter().any(|w| w.contains("NPU assistant") && w.contains("8585") && w.contains("'로컬 AI 모델'")), "{w:?}");
        assert!(!w.iter().any(|w| w.contains("시스템 웹")), "{w:?}");
        let mut board = row(7, 1, "node", 30);
        board.ports = vec![8790];
        assert!(warnings(&board).iter().any(|w| w.contains("'시스템 웹'")));
    }

    #[test]
    fn children_are_found_but_an_older_process_with_the_same_parent_pid_is_not() {
        let rows = sample_rows();
        let chrome = rows.iter().find(|r| r.pid == 1200).unwrap();
        let mut kids: Vec<u32> = descendants(&rows, chrome).iter().map(|r| r.pid).collect();
        kids.sort();
        assert_eq!(kids, vec![1300, 1301]);
        let svchost = rows.iter().find(|r| r.pid == 900).unwrap();
        assert_eq!(descendants(&rows, svchost).len(), 6, "grandchildren too");
    }

    #[test]
    fn sorting_filtering_and_the_background_switch() {
        let rows = sample_rows();
        let by_mem: Vec<u32> = visible(&rows, Sort::Mem, "", false).iter().map(|r| r.pid).collect();
        assert_eq!(by_mem[0], 3000);
        assert_eq!(visible(&rows, Sort::Vram, "", false)[0].pid, 3000);
        assert_eq!(visible(&rows, Sort::Cpu, "", false)[0].pid, 3100);
        assert_eq!(visible(&rows, Sort::Name, "", false)[0].name, "chrome");
        assert!(visible(&rows, Sort::Mem, "", true).iter().all(|r| r.pid != 1200), "a windowed app is not background");
        assert_eq!(visible(&rows, Sort::Mem, "everything", false).len(), 1);
        assert_eq!(visible(&rows, Sort::Mem, "8188", false)[0].pid, 3000, "by port");
        assert_eq!(visible(&rows, Sort::Mem, "1301", false)[0].pid, 1301, "by PID");
        let d = describe(&rows[6]);
        assert!(d.contains("창 없음") && d.contains("8188(ComfyUI)"), "{d}");
    }

    #[test]
    fn a_kill_ends_the_parent_first_skips_protected_children_and_says_what_happened() {
        let mut ui = ProcsUi::detached();
        let log = Arc::new(Mutex::new(Vec::new()));
        let l2 = log.clone();
        ui.kill_fn = Some(Box::new(move |pid, _| {
            l2.lock().unwrap().push(pid);
            if pid == 1301 {
                Err("접근 거부".into())
            } else {
                Ok(())
            }
        }));
        let rows = sample_rows();
        let chrome = rows.iter().find(|r| r.pid == 1200).unwrap().clone();
        let mut kids = descendants(&rows, &chrome);
        kids.push(row(5555, 1200, "csrss", 1));
        ui.run_kill(KillAsk { row: chrome.clone(), kids, warnings: vec![] }, true);
        let ended = log.lock().unwrap().clone();
        assert_eq!(ended[0], 1200, "parent first");
        assert!(!ended.contains(&5555), "a protected child is skipped");
        let (ok, msg) = ui.result.clone().unwrap();
        assert!(!ok && msg.contains("실패 1개") && msg.contains("보호라 건너뜀 1개"), "{msg}");
        ui.run_kill(KillAsk { row: chrome, kids: vec![], warnings: vec![] }, false);
        assert!(ui.result.clone().unwrap().0);
    }

    #[test]
    fn instance_names_give_the_pid() {
        assert_eq!(win::pid_of_instance("pid_1234_luid_0x00000000_0x0000D1F0_phys_0"), Some(1234));
        assert_eq!(win::pid_of_instance("luid_0x00000000"), None);
    }

    /// VRAM speaks of one card (review 2-10): the busiest adapter's use, and the
    /// processes counted on that adapter only — never the iGPU's added in.
    #[test]
    fn vram_is_read_from_the_busiest_adapter_only() {
        let rtx = "luid_0x00000000_0x0000D1F0_phys_0";
        let igpu = "luid_0x00000000_0x0000A001_phys_0";
        assert_eq!(win::luid_of(&format!("pid_42_{rtx}")), rtx);
        assert_eq!(win::luid_of(rtx), rtx);
        let (main, used, n) = win::main_adapter(&[(rtx.into(), 5 << 30), (igpu.into(), 300 << 20)]);
        assert_eq!((main.as_str(), used, n), (rtx, 5u64 << 30, 2));
        let (main, used, n) = win::main_adapter(&[(rtx.into(), 5 << 30), (igpu.into(), 0)]);
        assert_eq!((main.as_str(), used, n), (rtx, 5u64 << 30, 1));
        let (_, used, n) = win::main_adapter(&[]);
        assert_eq!((used, n), (0, 0));
    }

    /// The kill dialog lists every child (review 2-8): an engine seven deep is
    /// shown with its warning, first; protected ones are marked as skipped.
    #[test]
    fn the_dialog_lists_every_child_with_its_warning() {
        let mut kids: Vec<ProcRow> = (0..7).map(|i| row(5000 + i, 1200, "helper", 10)).collect();
        let mut comfy = row(5100, 1200, "python", 4000);
        comfy.ports = vec![8188];
        kids.push(comfy);
        kids.push(row(5200, 1200, "conhost.exe", 1));
        kids.push(row(5300, 1200, "csrss", 1));
        let lines = kid_lines(&kids, 777);
        assert_eq!(lines.len(), 10, "none left out");
        assert_eq!(lines[0].1, KidMark::Warn);
        assert!(lines[0].0.contains("5100") && lines[0].0.contains("ComfyUI"), "{:?}", lines[0]);
        let last = lines.last().unwrap();
        assert!(last.1 == KidMark::Skip && last.0.contains("5300") && last.0.contains("보호라 건너뜀"), "{last:?}");
    }

    /// Real Windows: reads this machine, then ends a child it started itself.
    #[test]
    fn reads_this_machine_and_ends_only_the_process_it_was_shown() {
        let mut s = Sampler::new();
        let first = s.sample();
        std::thread::sleep(Duration::from_millis(300));
        let snap = s.sample();
        let il = snap.integrity.expect("own integrity level");
        if il >= 0x2000 {
            assert!(snap.rows.len() > 100, "the whole machine, not just this user's apps: {}", snap.rows.len());
            assert!(snap.rows.iter().any(|r| r.pid == 4 && r.name == "System"));
            assert!(snap.rows.iter().any(|r| !r.services.is_empty()), "services are seen");
        } else {
            // Started from a Low-labelled folder: Windows shows only part of the machine.
            eprintln!("(Low integrity: {} processes visible — whole-machine checks skipped; copy the test exe elsewhere to run them)", snap.rows.len());
        }
        let me = snap.rows.iter().find(|r| r.pid == std::process::id()).expect("this test's own process");
        assert!(me.access && me.mem > 0 && me.created > 0);
        assert!(me.cpu.is_some(), "CPU % on the second look");
        assert!(first.rows.len() > 20 && snap.totals.ram_total > 0 && snap.totals.ram_avail > 0);

        let mut child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let snap = s.sample();
        let c = snap.rows.iter().find(|r| r.pid == child.id()).expect("child seen").clone();
        assert!(win::terminate(c.pid, c.created + 1).is_err(), "a different creation time is someone else");
        assert!(child.try_wait().unwrap().is_none(), "still running");
        win::terminate(c.pid, c.created).unwrap();
        let st = child.wait().unwrap();
        assert!(!st.success());
        drop(child);
        assert_eq!(win::terminate(c.pid, c.created).unwrap_err(), "이미 끝났습니다");
    }
}
