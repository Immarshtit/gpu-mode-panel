//! Windows helpers: port probing, PID lookup, detached spawn, killing.

use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Environment variable that sets the working root (config, scripts, logs).
pub const ENV_ROOT: &str = "GPU_MODE_PANEL_ROOT";
/// Environment variable with the full path of the optional `berth` CLI.
pub const ENV_BERTH: &str = "GPU_MODE_PANEL_BERTH";

static ROOT_ARG: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Record `--root <dir>` from the command line. Call before anything reads `root()`.
pub fn set_root_arg(dir: &str) {
    let _ = ROOT_ARG.set(dir.trim_end_matches(['\\', '/']).to_string());
}

/// Pick the root: `--root` > `GPU_MODE_PANEL_ROOT` > the folder that holds the
/// exe. When the exe sits in `<repo>\target\<profile>\` (a cargo build), the repo
/// folder is used instead so `cargo run` finds `config\` and `scripts\`.
fn resolve_root(arg: Option<&str>, env: Option<String>, exe: Option<PathBuf>) -> String {
    if let Some(a) = arg.filter(|a| !a.trim().is_empty()) {
        return a.to_string();
    }
    if let Some(e) = env.filter(|e| !e.trim().is_empty()) {
        return e.trim_end_matches(['\\', '/']).to_string();
    }
    let dir = exe.as_deref().and_then(Path::parent).map(Path::to_path_buf);
    let Some(dir) = dir else {
        return ".".into();
    };
    // <repo>\target\debug\gpu-mode-panel.exe  or  <repo>\target\debug\deps\<test>.exe
    let mut cur = dir.as_path();
    for _ in 0..3 {
        if cur.file_name().is_some_and(|n| n.eq_ignore_ascii_case("target")) {
            if let Some(repo) = cur.parent() {
                return repo.to_string_lossy().into_owned();
            }
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => break,
        }
    }
    dir.to_string_lossy().into_owned()
}

/// The working root: `config\stack.json`, `scripts\*.ps1` and `logs\` live under it.
pub fn root() -> &'static str {
    static ROOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        // Unit tests never touch a real install: they get a scratch root under target\.
        if cfg!(test) {
            return format!(r"{}\target\test-root", env!("CARGO_MANIFEST_DIR"));
        }
        resolve_root(
            ROOT_ARG.get().map(String::as_str),
            std::env::var(ENV_ROOT).ok(),
            std::env::current_exe().ok(),
        )
    })
}

/// `<root>\<relative>`.
pub fn under_root(relative: &str) -> String {
    format!(r"{}\{}", root(), relative)
}

/// The optional GPU lease daemon CLI (`berth`): `GPU_MODE_PANEL_BERTH`, else
/// `<root>\berth\berth.exe`. Only used for status text and diagnostics; all
/// process work is done by the action script.
pub fn berth() -> &'static str {
    static BERTH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BERTH.get_or_init(|| {
        std::env::var(ENV_BERTH)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| under_root(r"berth\berth.exe"))
    })
}

/// `<root>\logs`.
pub fn logs() -> &'static str {
    static LOGS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LOGS.get_or_init(|| under_root("logs"))
}

/// True when something accepts a TCP connection on 127.0.0.1:port.
pub fn port_open(port: u16) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(350)).is_ok()
}

/// Open `url` in the user's default browser.
///
/// Deliberately not `egui::Hyperlink`: that raises OpenUrl, which eframe forwards
/// to egui-winit's `links` feature -- and this crate builds eframe with
/// `default-features = false`, so `links` is off and the request is dropped
/// without an error. Pressing the port then did nothing at all, which is exactly
/// what was reported ("포트 누르면 ... 무반응", 2026-11-11).
#[cfg(windows)]
pub fn open_url(url: &str) -> bool {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    let target: Vec<u16> = url.encode_utf16().chain([0]).collect();
    // SAFETY: target is NUL-terminated and lives through the call.
    let result = unsafe {
        ShellExecuteW(null_mut(), null(), target.as_ptr(), null(), null(), SW_SHOWNORMAL)
    };
    result as isize > 32
}

#[cfg(not(windows))]
pub fn open_url(_: &str) -> bool {
    false
}

/// PID listening on `port`, or None.
///
/// Parses `netstat -ano` instead of calling PowerShell: it is one fast process
/// and the output shape is stable. A listening row has a remote address ending
/// in `:0`, which is how the state column is identified without depending on the
/// OS display language (a Korean Windows prints "수신 대기", not "LISTENING").
pub fn pid_on_port(port: u16) -> Option<u32> {
    let out = Command::new("netstat")
        .args(["-ano", "-p", "TCP"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let want = format!(":{}", port);
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 || !cols[0].eq_ignore_ascii_case("TCP") {
            continue;
        }
        let local = cols[1];
        let remote = cols[2];
        if local.ends_with(&want) && remote.ends_with(":0") {
            if let Ok(pid) = cols[4].parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

/// Run a short command and capture its combined output.
pub fn run_capture(program: &str, args: &[&str]) -> (bool, String) {
    match Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).to_string();
            s.push_str(&String::from_utf8_lossy(&o.stderr));
            (o.status.success(), s)
        }
        Err(e) => (false, format!("{e}")),
    }
}

/// Does the `berth` CLI work from this process?
///
/// It can fail with WSAEACCES on berthd's AF_UNIX socket when the process runs
/// under a restricted token (an agent harness, a sandboxed launcher). The daemon
/// is fine in that case; only this process cannot reach it.
pub fn berth_cli_ok() -> bool {
    run_capture(berth(), &["status"]).0
}

/// Is the Berth daemon running?
///
/// Three signals, weakest last. The CLI is authoritative but can fail with
/// WSAEACCES on berthd's AF_UNIX socket when this process runs under a
/// restricted token (an agent harness, a sandboxed launcher); the daemon is
/// fine in that case, only this process cannot reach it. The socket file is
/// created by the daemon on start, so its presence is a reasonable fallback.
pub fn berthd_up() -> bool {
    if berth_cli_ok() {
        return true;
    }
    // The daemon creates its socket under %LOCALAPPDATA%\berth on start.
    std::env::var_os("LOCALAPPDATA")
        .map(|d| Path::new(&d).join("berth").join("berth.sock").exists())
        .unwrap_or(false)
}

/// Full `berth status` text, for the detail pane.
pub fn berth_status_text() -> String {
    run_capture(berth(), &["status"]).1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_prefers_argument_then_environment_then_exe_folder() {
        let exe = Some(PathBuf::from(r"C:\Apps\gpu-mode-panel\gpu-mode-panel.exe"));
        assert_eq!(resolve_root(Some(r"D:\panel"), Some(r"E:\env".into()), exe.clone()), r"D:\panel");
        assert_eq!(resolve_root(None, Some(r"E:\env\".into()), exe.clone()), r"E:\env");
        assert_eq!(resolve_root(Some("  "), Some(" ".into()), exe.clone()), r"C:\Apps\gpu-mode-panel");
        assert_eq!(resolve_root(None, None, None), ".");
    }

    #[test]
    fn a_cargo_build_uses_the_repo_folder() {
        let built = Some(PathBuf::from(r"C:\src\gpu-mode-panel\target\release\gpu-mode-panel.exe"));
        assert_eq!(resolve_root(None, None, built), r"C:\src\gpu-mode-panel");
        let test_bin = Some(PathBuf::from(r"C:\src\gpu-mode-panel\target\debug\deps\gpu_mode_panel-0123.exe"));
        assert_eq!(resolve_root(None, None, test_bin), r"C:\src\gpu-mode-panel");
    }

    #[test]
    fn paths_hang_off_the_root() {
        assert!(under_root(r"scripts\gui-action.ps1").ends_with(r"\scripts\gui-action.ps1"));
        assert!(logs().ends_with(r"\logs"));
        assert!(root().ends_with(r"target\test-root"), "tests use a scratch root: {}", root());
    }
}
