//! 상시 서비스: always-on programs (a reverse-proxy gateway, a status board, a
//! notes app, a scheduled maintenance task …) that would otherwise live in their
//! own terminal tab — started, stopped and watched from this window.
//!
//! They are NOT `services`: a mode switch must never touch them, and the minimal
//! mode's `"off": ["*"]` would otherwise demand them off. So they live in their own
//! `resident` array of `config\stack.json`, and their own script
//! `scripts\resident.ps1` does the process work (start without a console
//! and at medium integrity, stop only the item's own process tree, status by port
//! owner command line or scheduled-task state).
//!
//! An action script that validates the same file should apply the same checks;
//! `--check-config` lets a parity test feed both sides the same mutated files.

use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// The working root (`os::root()`), or `GPU_MODE_PANEL_RESIDENT_ROOT` for a checkout that is not merged yet
/// (a git worktree: its script, config and logs). Only this card follows it; the
/// engine side keeps its fixed paths, so in that case the config stamps differ
/// and the script refuses every start and stop — a preview can look, not act.
pub fn root() -> &'static str {
    static ROOT: OnceLock<String> = OnceLock::new();
    ROOT.get_or_init(|| {
        std::env::var("GPU_MODE_PANEL_RESIDENT_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| crate::os::root().to_string())
    })
}

fn overridden() -> bool {
    let norm = |p: &str| p.trim_end_matches('\\').to_ascii_lowercase();
    norm(root()) != norm(crate::os::root())
}

/// The window shows another checkout: it may look, never act.
pub fn preview() -> bool {
    overridden()
}

pub fn script_path() -> String {
    format!(r"{}\scripts\resident.ps1", root())
}

pub fn action_log() -> String {
    format!(r"{}\logs\gui-resident.log", root())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A server judged by its ports.
    Process,
    /// A scheduled task switched on and off.
    Task,
}

/// Which page shows an item (`tab` in the file).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabPlacement {
    /// '시스템 웹' (the default when `tab` is absent).
    Web,
    /// The bottom of '로컬 AI 모델' (NPU 상주 서버: no VRAM, no GPU mode).
    Local,
}

#[derive(Debug)]
#[allow(dead_code)] // kind/ports/task/health_url: the script acts on them; kept for tests and hover text
pub struct Resident {
    pub id: &'static str,
    pub name: &'static str,
    pub note: &'static str,
    pub kind: Kind,
    pub ports: Vec<u16>,
    /// Full task path (`\Maintenance\cleanup-tick`) for `Kind::Task`.
    pub task: Option<&'static str>,
    /// When set, stopping asks once more and shows this text (e.g. a remote-access gateway).
    pub confirm_stop: Option<&'static str>,
    pub tab: TabPlacement,
    /// `http://127.0.0.1:<one of ports>/path`: the script calls the item "on" only
    /// when this answers 200 (until then "starting").
    pub health_url: Option<&'static str>,
}

impl Resident {
    /// Where the script sends this item's console output.
    pub fn log_path(&self) -> String {
        format!(r"{}\logs\svc-{}.log", root(), self.id)
    }
}

// ---------------------------------------------------------------- raw file shape

#[derive(Deserialize)]
struct RawFile {
    #[serde(default)]
    services: Vec<RawServiceId>,
    #[serde(default)]
    resident: Vec<RawResident>,
}

#[derive(Deserialize)]
struct RawServiceId {
    id: String,
    /// Read only to keep `resident` ports off the engines' ports (model::parse
    /// checks the field itself; berthd has 0).
    #[serde(default)]
    port: i64,
}

/// An optional string that may be absent (`None`) but not JSON `null` — the same
/// as a strict optional-string field in the action script. Used with
/// `#[serde(default)]`, so a missing key never reaches this function.
fn de_opt_nonnull_str<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct RawResident {
    id: String,
    name: String,
    #[serde(default)]
    note: String,
    kind: String,
    #[serde(default)]
    launcher: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    ports: Option<Vec<i64>>,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    keep: Option<String>,
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    wait_secs: Option<i64>,
    #[serde(default)]
    confirm_stop: Option<String>,
    #[serde(default, deserialize_with = "de_opt_nonnull_str")]
    tab: Option<String>,
    #[serde(default, deserialize_with = "de_opt_nonnull_str")]
    health_url: Option<String>,
}

/// The port of a `health_url`, if the URL is one this file allows:
/// `^http://127\.0\.0\.1:([1-9][0-9]{0,4})(/[A-Za-z0-9._~/-]*)?\z` with the port
/// in 1..=65535 — the same pattern the action script should match. Only an explicit
/// IPv4 loopback over plain http; no query, fragment, user info, space or
/// control character, and nothing after the end (a trailing `\n` included).
pub fn health_port(url: &str) -> Option<u16> {
    let rest = url.strip_prefix("http://127.0.0.1:")?;
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 5 || rest.as_bytes()[0] == b'0' {
        return None;
    }
    let (num, path) = rest.split_at(digits);
    if !path.is_empty() {
        if !path.starts_with('/') {
            return None;
        }
        let ok = path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '/' | '-'));
        if !ok {
            return None;
        }
    }
    let port: u32 = num.parse().ok()?;
    (1..=65535).contains(&port).then_some(port as u16)
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn is_id(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn blank(v: &Option<String>) -> bool {
    v.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true)
}

/// The script builds a `cmd /c` line from launcher and args: a quote, a percent
/// sign or a control character there could break out of the quoting, and a
/// trailing backslash would escape the closing quote.
fn unsafe_for_cmd(s: &str) -> bool {
    s.chars().any(|c| c < ' ' || c == '"' || c == '%') || s.ends_with('\\')
}

/// Check the `resident` part of one config text. `services` is read only for its
/// ids (model::parse checks the rest). Same rules as the action script.
pub fn parse(text: &str) -> Result<Vec<Resident>, String> {
    let raw: RawFile = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("JSON 오류: {e}"))?;
    let svc_ids: HashSet<String> = raw.services.iter().map(|s| s.id.clone()).collect();
    // An engine's port held by an always-on item would make a mode switch (or
    // the round trip) stop or start the wrong program.
    let svc_ports: HashSet<i64> = raw
        .services
        .iter()
        .map(|s| s.port)
        .filter(|p| (1..=65535).contains(p))
        .collect();
    let mut ids = HashSet::new();
    let mut ports_seen = HashSet::new();
    let mut out = Vec::new();
    for r in raw.resident {
        if !is_id(&r.id) {
            return Err(format!("상시 서비스 id '{}' 는 소문자·숫자·_·- 만 됩니다", r.id));
        }
        if !ids.insert(r.id.clone()) || svc_ids.contains(&r.id) {
            return Err(format!("상시 서비스 id '{}' 가 두 번 있거나 services 와 겹칩니다", r.id));
        }
        if r.name.trim().is_empty() {
            return Err(format!("상시 서비스 '{}' 의 name 이 비었습니다", r.id));
        }
        if let Some(l) = r.launcher.as_deref() {
            if unsafe_for_cmd(l) {
                return Err(format!("상시 서비스 '{}' 의 launcher 에 \" · % · 제어 문자를 쓸 수 없습니다", r.id));
            }
        }
        if r.args.as_ref().map(|a| a.iter().any(|x| unsafe_for_cmd(x))).unwrap_or(false) {
            return Err(format!("상시 서비스 '{}' 의 args 에 \" · % · 제어 문자를 쓸 수 없습니다", r.id));
        }
        let kind = match r.kind.as_str() {
            "process" => {
                if blank(&r.launcher) || blank(&r.signature) {
                    return Err(format!("상시 서비스 '{}' (process) 에 launcher·signature 가 필요합니다", r.id));
                }
                let ports = r.ports.as_deref().unwrap_or(&[]);
                if ports.is_empty() {
                    return Err(format!("상시 서비스 '{}' (process) 에 ports 가 필요합니다", r.id));
                }
                for p in ports {
                    if !(1..=65535).contains(p) {
                        return Err(format!("상시 서비스 '{}' 의 port {p} 가 1~65535 가 아닙니다", r.id));
                    }
                    if !ports_seen.insert(*p) {
                        return Err(format!("상시 서비스 port {p} 가 두 번 있습니다"));
                    }
                    if svc_ports.contains(p) {
                        return Err(format!("상시 서비스 '{}' 의 port {p} 가 services 의 port 와 겹칩니다", r.id));
                    }
                }
                Kind::Process
            }
            "task" => {
                let t = r.task.as_deref().unwrap_or("");
                if t.trim().is_empty()
                    || !t.starts_with('\\')
                    || t.ends_with('\\')
                    || t.contains(['*', '?', '[', ']'])
                {
                    return Err(format!("상시 서비스 '{}' (task) 의 task 는 \\폴더\\이름 이어야 합니다 (* ? [ ] 없이)", r.id));
                }
                Kind::Task
            }
            other => return Err(format!("상시 서비스 '{}' 의 kind '{other}' 는 모릅니다 (process/task)", r.id)),
        };
        if let Some(w) = r.wait_secs {
            if !(1..=3600).contains(&w) {
                return Err(format!("상시 서비스 '{}' 의 wait_secs 는 1~3600 이어야 합니다", r.id));
            }
        }
        let tab = match r.tab.as_deref() {
            None | Some("web") => TabPlacement::Web,
            Some("local") => TabPlacement::Local,
            Some(other) => {
                return Err(format!("상시 서비스 '{}' 의 tab '{}' 는 모릅니다 (web/local)", r.id, other.escape_debug()))
            }
        };
        if let Some(u) = r.health_url.as_deref() {
            if kind != Kind::Process {
                return Err(format!("상시 서비스 '{}' 의 health_url 은 kind process 에만 씁니다", r.id));
            }
            let Some(port) = health_port(u) else {
                return Err(format!(
                    "상시 서비스 '{}' 의 health_url 은 http://127.0.0.1:<포트>/경로 형식이어야 합니다 (? # @ 공백 없이)",
                    r.id
                ));
            };
            if !r.ports.as_deref().unwrap_or(&[]).contains(&i64::from(port)) {
                return Err(format!("상시 서비스 '{}' 의 health_url 포트 {port} 가 ports 에 없습니다", r.id));
            }
        }
        let _ = r.keep; // only the script runs the patterns
        out.push(Resident {
            id: leak(r.id),
            name: leak(r.name),
            note: leak(r.note),
            kind,
            ports: if kind == Kind::Process {
                r.ports.unwrap_or_default().into_iter().map(|p| p as u16).collect()
            } else {
                Vec::new()
            },
            task: if kind == Kind::Task { r.task.map(leak) } else { None },
            confirm_stop: r.confirm_stop.filter(|s| !s.trim().is_empty()).map(leak),
            tab,
            health_url: r.health_url.map(leak),
        });
    }
    Ok(out)
}

struct Loaded {
    items: Vec<Resident>,
    error: Option<String>,
}

static LOADED: OnceLock<Loaded> = OnceLock::new();

fn loaded() -> &'static Loaded {
    LOADED.get_or_init(|| {
        let config = if overridden() { format!(r"{}\config\stack.json", root()) } else { crate::model::config_path().to_string() };
        let text = if crate::model::registry().error.is_some() && !overridden() {
            // The window already shows the built-in copy; show its list too.
            crate::model::BUILTIN.to_string()
        } else {
            match std::fs::read_to_string(&config) {
                Ok(t) => t,
                Err(e) => return Loaded { items: Vec::new(), error: Some(format!("{config} 를 읽을 수 없습니다: {e}")) },
            }
        };
        match parse(&text) {
            Ok(items) => Loaded { items, error: None },
            Err(e) => Loaded {
                items: parse(crate::model::BUILTIN).unwrap_or_default(),
                error: Some(format!("{config}: {e}")),
            },
        }
    })
}

/// The items, in file order (also the card's row order).
pub fn items() -> &'static [Resident] {
    &loaded().items
}

#[allow(dead_code)]
pub fn item(id: &str) -> Option<&'static Resident> {
    items().iter().find(|r| r.id == id)
}

/// Why the `resident` part of the file was refused. The action script refuses the
/// whole file in that case, so the window locks every button, not just these.
pub fn error() -> Option<&'static str> {
    loaded().error.as_deref()
}

// ---------------------------------------------------------------- status

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    On,
    Off,
    /// Some ports are ours, the rest closed.
    Partial,
    /// A port is held by another program: not shown as on, and never stopped.
    Conflict,
    /// Launched, ports not open yet.
    Starting,
    Unknown,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::On => "켜짐",
            State::Off => "꺼짐",
            State::Partial => "일부만",
            State::Conflict => "포트 충돌",
            State::Starting => "켜는 중",
            State::Unknown => "확인 불가",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ItemStatus {
    pub state: State,
    #[serde(default)]
    pub detail: String,
    /// Half up (`partial`) only: why a stop would refuse to clear what is left;
    /// empty when it can.
    #[serde(default)]
    pub block: String,
}

#[derive(Debug, Clone, Default)]
pub struct Snap {
    /// None until the first poll answers (or when it failed): every row unknown.
    pub items: Option<HashMap<String, ItemStatus>>,
}

impl Snap {
    pub fn state(&self, id: &str) -> State {
        self.items
            .as_ref()
            .and_then(|m| m.get(id))
            .map(|s| s.state)
            .unwrap_or(State::Unknown)
    }

    pub fn detail(&self, id: &str) -> &str {
        self.items
            .as_ref()
            .and_then(|m| m.get(id))
            .map(|s| s.detail.as_str())
            .unwrap_or("")
    }

    pub fn block(&self, id: &str) -> &str {
        self.items
            .as_ref()
            .and_then(|m| m.get(id))
            .map(|s| s.block.as_str())
            .unwrap_or("")
    }
}

#[derive(Deserialize)]
struct StatusJson {
    ok: bool,
    #[serde(default)]
    items: HashMap<String, ItemStatus>,
}

/// The script's `-Action status` line. Anything malformed reads as unknown.
pub fn parse_status(json: &str) -> Option<HashMap<String, ItemStatus>> {
    let line = json
        .lines()
        .map(|l| l.trim().trim_start_matches('\u{feff}'))
        .rfind(|l| l.starts_with('{'))?;
    let s: StatusJson = serde_json::from_str(line).ok()?;
    s.ok.then_some(s.items)
}

fn ps(args: &[&str]) -> std::process::Command {
    let mut c = std::process::Command::new("powershell.exe");
    c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &script_path()])
        .args(args)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    c.creation_flags(crate::os::CREATE_NO_WINDOW);
    c
}

/// Poll every few seconds on its own thread (slower than the engine poller: it
/// lists every process).
pub fn poller(snap: Arc<Mutex<Snap>>) {
    if items().is_empty() {
        return;
    }
    loop {
        let items = ps(&["-Action", "status"])
            .output()
            .ok()
            .and_then(|o| parse_status(&String::from_utf8_lossy(&o.stdout)));
        if let Ok(mut g) = snap.lock() {
            g.items = items;
        }
        std::thread::sleep(Duration::from_secs(4));
    }
}

/// One start or stop for one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// With this run's cancel token (P1-5): the script then watches
    /// `logs\svc-<id>-<token>.cancel` while it waits for the item to come up.
    Start(&'static str, Option<String>),
    Stop(&'static str),
    /// "정리 후 켜기": stop what is left of a half-up item, then start.
    Restart(&'static str),
}

impl Job {
    pub fn id(&self) -> &'static str {
        match self {
            Job::Start(id, _) | Job::Stop(id) | Job::Restart(id) => id,
        }
    }

    pub fn verb(&self) -> &'static str {
        match self {
            Job::Start(..) => "켜기",
            Job::Stop(_) => "끄기",
            Job::Restart(_) => "정리 후 켜기",
        }
    }

    fn action(&self) -> &'static str {
        match self {
            Job::Start(..) => "start",
            Job::Stop(_) => "stop",
            Job::Restart(_) => "restart",
        }
    }

    pub fn cancel_token(&self) -> Option<&str> {
        match self {
            Job::Start(_, t) => t.as_deref(),
            _ => None,
        }
    }
}

/// A cancel token the script accepts: `^[A-Za-z0-9_-]{8,40}$`.
pub fn valid_token(t: &str) -> bool {
    (8..=40).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A new token for one start: time, process and a counter, in hex (28 chars).
pub fn new_cancel_token() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let n = N.fetch_add(1, Ordering::Relaxed) & 0xffff;
    format!("{nanos:016x}{:08x}{n:04x}", std::process::id())
}

/// Where a cancel request for one start run goes (the script polls it).
pub fn cancel_path(id: &str, token: &str) -> String {
    format!(r"{}\logs\svc-{id}-{token}.cancel", root())
}

/// Ask the start run with this token to stop: the file is written to a temporary
/// name and renamed, so the script never sees half of it. Goes straight to the
/// file, not through the worker queue (the worker is busy with that very start).
pub fn request_cancel(id: &str, token: &str) -> Result<String, String> {
    if !is_id(id) || !valid_token(token) {
        return Err(format!("취소 토큰이 올바르지 않습니다: {id}/{token}"));
    }
    let path = cancel_path(id, token);
    if let Some(dir) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, b"cancel\r\n").map_err(|e| format!("{tmp} 쓰기 실패: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{path} 만들기 실패: {e}")
    })?;
    Ok(path)
}

/// The items on one page, in file order.
pub fn items_in(all: &'static [Resident], tab: TabPlacement) -> impl Iterator<Item = &'static Resident> {
    all.iter().filter(move |r| r.tab == tab)
}

/// The script's verdict line (`[완료] …` / `[실패] …` / `[취소] …`), if this is one.
/// A cancelled start that cleaned up after itself counts as done.
pub fn verdict(line: &str) -> Option<bool> {
    let t = line.trim_start();
    if t.starts_with("[완료]") || t.starts_with("[취소]") {
        Some(true)
    } else if t.starts_with("[실패]") {
        Some(false)
    } else {
        None
    }
}

/// What the worker tells the window.
pub enum Event {
    Log(String),
    /// A job began (`Some(id, verb)`) or ended (`None`).
    Busy(Option<(&'static str, &'static str)>),
    /// How a job ended, for the item's own row: ok, and the script's last
    /// `[완료]`/`[실패]` line (a refusal used to show only in the log
    /// panel, so the button looked dead).
    Result(&'static str, bool, String),
}

/// Run jobs one at a time, apart from the engine worker, so a 6-minute model
/// load never blocks starting the board and the other way round. Output is read
/// from the script's own log file (UTF-8), not from a pipe, for the same reason as
/// `run_action`: the pipe carried the console codepage.
pub fn worker(rx: Receiver<Job>, tx: Sender<Event>) {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};
    while let Ok(job) = rx.recv() {
        let (id, verb, action) = (job.id(), job.verb(), job.action());
        let _ = tx.send(Event::Busy(Some((id, verb))));
        if overridden() {
            // A preview of another checkout never acts (see `root`).
            let msg = format!("[실패] 미리보기({}) — 다른 체크아웃이라 켜기·끄기를 하지 않습니다", root());
            let _ = tx.send(Event::Log(format!("  {msg}")));
            let _ = tx.send(Event::Result(id, false, msg));
            let _ = tx.send(Event::Busy(None));
            continue;
        }
        // The last verdict line wins (a restart prints the stop's, then the start's).
        let mut last: Option<(bool, String)> = None;
        // The script's exit code is the authority: a restart whose
        // start died without a verdict line must not show the stop's "[완료]".
        let mut exit_ok: Option<bool> = None;
        let log = action_log();
        let mut pos = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        let mut args = vec!["-Action", action, "-Target", id];
        let stamp = crate::model::registry().stamp.clone();
        if let Some(s) = stamp.as_deref() {
            args.push("-ConfigStamp");
            args.push(s);
        }
        if let Some(t) = job.cancel_token().filter(|t| valid_token(t)) {
            args.push("-CancelToken");
            args.push(t);
        }
        let mut cmd = ps(&args);
        cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        match cmd.spawn() {
            Err(e) => {
                let _ = tx.send(Event::Log(format!("  [실패] 실행 오류: {e}")));
                last = Some((false, format!("[실패] 실행 오류: {e}")));
            }
            Ok(mut child) => loop {
                let status = child.try_wait().ok().flatten();
                let done = status.is_some();
                if let Some(st) = status {
                    exit_ok = Some(st.success());
                }
                if let Ok(f) = std::fs::File::open(&log) {
                    let mut r = BufReader::new(f);
                    if r.seek(SeekFrom::Start(pos)).is_ok() {
                        let mut buf = String::new();
                        while r.read_line(&mut buf).unwrap_or(0) > 0 {
                            let clean = buf.trim_start_matches('\u{feff}').trim_end();
                            if !clean.trim().is_empty() {
                                if let Some(ok) = verdict(clean) {
                                    last = Some((ok, clean.trim().to_string()));
                                }
                                let _ = tx.send(Event::Log(clean.to_string()));
                            }
                            buf.clear();
                        }
                        pos = r.stream_position().unwrap_or(pos);
                    }
                }
                if done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            },
        }
        let (ok, msg) = settle(verb, last, exit_ok);
        let _ = tx.send(Event::Result(id, ok, msg));
        let _ = tx.send(Event::Busy(None));
    }
}

/// What a row shows when a job ends: the exit code decides success, the last
/// verdict line gives the words.
fn settle(verb: &str, last: Option<(bool, String)>, exit_ok: Option<bool>) -> (bool, String) {
    match (last, exit_ok) {
        (Some((true, line)), Some(false)) => (false, format!("[실패] {verb} 가 실패로 끝났습니다 (마지막 줄: {line})")),
        (Some((false, line)), _) => (false, line),
        (Some((true, line)), _) => (true, line),
        (None, Some(true)) => (true, format!("[완료] {verb} 끝 — 결과 줄이 없어 로그 보기로 확인")),
        (None, _) => (false, format!("[실패] {verb} 결과를 읽지 못했습니다 — 로그 보기로 확인")),
    }
}

/// Start the poller and the worker; the window keeps the three ends.
pub fn spawn() -> (Arc<Mutex<Snap>>, Sender<Job>, Receiver<Event>) {
    let snap = Arc::new(Mutex::new(Snap::default()));
    let s2 = snap.clone();
    std::thread::spawn(move || poller(s2));
    let (tx_job, rx_job) = channel();
    let (tx_ev, rx_ev) = channel();
    std::thread::spawn(move || worker(rx_job, tx_ev));
    (snap, tx_job, rx_ev)
}

/// The file the last start wrote to, from `logs\svc-<id>.json` (`log`). It is
/// not the default file when a process left running on purpose still held that
/// one (the script then starts a dated file).
fn last_log(r: &Resident) -> Option<String> {
    let rec = std::fs::read_to_string(format!(r"{}\logs\svc-{}.json", root(), r.id)).ok()?;
    let v: serde_json::Value = serde_json::from_str(rec.trim_start_matches('\u{feff}')).ok()?;
    let p = v.get("log")?.as_str()?.to_string();
    std::path::Path::new(&p).exists().then_some(p)
}

/// Open an item's log in Notepad (a plain text file the script appends to).
pub fn open_log(r: &Resident) -> Result<(), String> {
    let path = last_log(r).unwrap_or_else(|| r.log_path());
    if !std::path::Path::new(&path).exists() {
        return Err(format!("아직 로그가 없습니다: {path}"));
    }
    let mut c = std::process::Command::new("notepad.exe");
    c.arg(&path);
    c.spawn().map(|_| ()).map_err(|e| format!("{path} 열기 실패: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILTIN: &str = crate::model::BUILTIN;

    fn with(edit: impl Fn(&mut serde_json::Value)) -> Result<Vec<Resident>, String> {
        let mut v: serde_json::Value = serde_json::from_str(BUILTIN).unwrap();
        edit(&mut v);
        parse(&v.to_string())
    }

    /// Index of the item with this id in the shipped file (tests do not depend on
    /// the order or the count of the list).
    fn idx(id: &str) -> usize {
        let v: serde_json::Value = serde_json::from_str(BUILTIN).unwrap();
        v["resident"].as_array().unwrap().iter().position(|r| r["id"] == id).unwrap_or_else(|| panic!("{id} not in shipped resident[]"))
    }

    /// Edit the item with this id.
    fn with_item(id: &str, edit: impl Fn(&mut serde_json::Value)) -> Result<Vec<Resident>, String> {
        let i = idx(id);
        with(|v| edit(&mut v["resident"][i]))
    }

    /// A local-tab NPU-like item on a port no shipped entry uses, appended to
    /// the list (works whether or not the shipped file has one already).
    fn npu_item() -> serde_json::Value {
        serde_json::json!({
            "id": "zz-npu-test", "name": "NPU 시험", "kind": "process",
            "launcher": "tools\\npu\\Start-NpuAssistant.bat", "ports": [18599],
            "signature": "(?i)tools\\\\npu\\\\_start-npu\\.ps1",
            "tab": "local", "health_url": "http://127.0.0.1:18599/v2/health/ready"
        })
    }

    fn with_npu(edit: impl Fn(&mut serde_json::Value)) -> Result<Vec<Resident>, String> {
        with(|v| {
            let mut item = npu_item();
            edit(&mut item);
            v["resident"].as_array_mut().unwrap().push(item);
        })
    }

    #[test]
    fn shipped_list_keeps_its_known_items() {
        let r = parse(BUILTIN).expect("built-in resident list");
        let get = |id: &str| r.iter().find(|x| x.id == id).unwrap_or_else(|| panic!("{id} missing"));
        let ids: Vec<_> = r.iter().map(|x| x.id).collect();
        // The first entries stay in their order (other entries, as the NPU one,
        // come after them).
        for want in ["gateway", "board", "notes", "cleanup"] {
            assert!(ids.contains(&want), "{want} in {ids:?}");
        }
        assert_eq!(ids[0], "gateway");
        let gateway = get("gateway");
        assert_eq!(gateway.ports, [8443, 8444]);
        assert!(gateway.confirm_stop.is_some(), "gateway must ask before stopping");
        let dcbot = get("cleanup");
        assert_eq!(dcbot.kind, Kind::Task);
        assert_eq!(dcbot.task, Some(r"\Maintenance\cleanup-tick"));
        assert!(r.iter().filter(|x| x.id != "gateway").all(|x| x.confirm_stop.is_none()));
        // Everything that was there before `tab` stays on 시스템 웹.
        for id in ["gateway", "board", "notes", "cleanup"] {
            assert_eq!(get(id).tab, TabPlacement::Web, "{id}");
            assert_eq!(get(id).health_url, None, "{id}");
        }
        // Per page: every item lands on exactly one of the two.
        let web = r.iter().filter(|x| x.tab == TabPlacement::Web).count();
        let local = r.iter().filter(|x| x.tab == TabPlacement::Local).count();
        assert_eq!(web + local, r.len());
        // The NPU assistant, when the file has it, is the local one on 8585.
        if let Some(npu) = r.iter().find(|x| x.id == "npu-assistant") {
            assert_eq!(npu.tab, TabPlacement::Local);
            assert_eq!(npu.ports, [8585]);
            assert!(npu.health_url.is_some_and(|u| health_port(u) == Some(8585)));
        }
    }

    #[test]
    fn absent_list_is_fine_null_is_not() {
        assert!(with(|v| { v.as_object_mut().unwrap().remove("resident"); }).unwrap().is_empty());
        assert!(with(|v| v["resident"] = serde_json::Value::Null).is_err());
    }

    #[test]
    fn invalid_items_are_refused() {
        assert!(with_item("gateway", |r| r["id"] = "comfyui".into()).is_err(), "clash with services");
        assert!(with_item("board", |r| r["id"] = "gateway".into()).is_err());
        assert!(with_item("gateway", |r| r["kind"] = "docker".into()).is_err());
        assert!(with_item("gateway", |r| r["ports"] = serde_json::json!([])).is_err());
        assert!(with_item("gateway", |r| r["ports"] = serde_json::json!([0])).is_err());
        assert!(with_item("gateway", |r| r["ports"] = serde_json::json!(["8443"])).is_err());
        assert!(with_item("gateway", |r| r["ports"] = serde_json::json!([8443, 1.5])).is_err());
        assert!(with_item("board", |r| r["ports"] = serde_json::json!([8443])).is_err(), "port twice");
        assert!(with_item("gateway", |r| r["signature"] = " ".into()).is_err());
        assert!(with_item("gateway", |r| r["launcher"] = "a\" & calc & \"".into()).is_err());
        assert!(with_item("gateway", |r| r["args"] = serde_json::json!(["%PATH%"])).is_err());
        assert!(with_item("cleanup", |r| r["task"] = "cleanup-tick".into()).is_err());
        assert!(with_item("cleanup", |r| r["task"] = "\\Maintenance\\".into()).is_err());
        assert!(with_item("cleanup", |r| r["wait_secs"] = 0.into()).is_err());
        assert!(with_item("cleanup", |r| r["task"] = "\\Maintenance\\cleanup-*".into()).is_err(), "wildcard");
        assert!(with_item("board", |r| r["args"] = serde_json::json!(["C:\\dir with space\\", "--x"])).is_err(), "trailing backslash");
        assert!(with_item("board", |r| r["kind"] = "pro\u{ad}cess".into()).is_err(), "soft hyphen");
        // a task needs no launcher and no ports
        assert!(with_item("cleanup", |r| { r.as_object_mut().unwrap().remove("launcher"); }).is_ok());
        assert!(with_item("cleanup", |r| r["confirm_stop"] = serde_json::Value::Null).is_ok());
    }

    #[test]
    fn tab_is_web_local_or_absent_and_nothing_else() {
        // absent -> web
        let r = with_npu(|i| { i.as_object_mut().unwrap().remove("tab"); }).unwrap();
        assert_eq!(r.iter().find(|x| x.id == "zz-npu-test").unwrap().tab, TabPlacement::Web);
        let r = with_npu(|i| i["tab"] = "web".into()).unwrap();
        assert_eq!(r.iter().find(|x| x.id == "zz-npu-test").unwrap().tab, TabPlacement::Web);
        let r = with_npu(|_| {}).unwrap();
        assert_eq!(r.iter().find(|x| x.id == "zz-npu-test").unwrap().tab, TabPlacement::Local);
        assert_eq!(items_in(Box::leak(r.into_boxed_slice()), TabPlacement::Local).filter(|x| x.id == "zz-npu-test").count(), 1);
        // on a shipped item too
        assert!(with_item("board", |r| r["tab"] = "local".into()).is_ok());
        for bad in [
            serde_json::Value::Null,
            "".into(),
            " ".into(),
            "Local".into(),
            "LOCAL".into(),
            "WEB".into(),
            "res".into(),
            "web\n".into(),
            " local".into(),
            "lo\u{ad}cal".into(),
            "\u{ad}web".into(),
            1.into(),
            true.into(),
            serde_json::json!(["local"]),
            serde_json::json!({}),
        ] {
            assert!(with_npu(|i| i["tab"] = bad.clone()).is_err(), "tab {bad:?} must be refused");
            assert!(with_item("board", |r| r["tab"] = bad.clone()).is_err(), "board tab {bad:?} must be refused");
        }
    }

    #[test]
    fn health_url_is_loopback_http_on_an_own_port() {
        let r = with_npu(|_| {}).unwrap();
        let npu = r.iter().find(|x| x.id == "zz-npu-test").unwrap();
        assert_eq!(npu.health_url, Some("http://127.0.0.1:18599/v2/health/ready"));
        // absent is fine
        assert!(with_npu(|i| { i.as_object_mut().unwrap().remove("health_url"); }).is_ok());
        for ok in ["http://127.0.0.1:18599", "http://127.0.0.1:18599/", "http://127.0.0.1:18599/a-b_c.d~e/f"] {
            assert!(with_npu(|i| i["health_url"] = ok.into()).is_ok(), "{ok}");
        }
        for bad in [
            serde_json::Value::Null,
            "".into(),
            " ".into(),
            "https://127.0.0.1:18599/v2/health/ready".into(),
            "HTTP://127.0.0.1:18599/".into(),
            "http://localhost:18599/".into(),
            "http://0.0.0.0:18599/".into(),
            "http://127.0.0.2:18599/".into(),
            "http://[::1]:18599/".into(),
            "http://127.0.0.1/".into(),
            "http://127.0.0.1:/".into(),
            "http://127.0.0.1:018599/".into(),
            "http://127.0.0.1:0/".into(),
            "http://127.0.0.1:65536/".into(),
            "http://127.0.0.1:185990/".into(),
            "http://127.0.0.1:18599/?x=1".into(),
            "http://127.0.0.1:18599/#x".into(),
            "http://u@127.0.0.1:18599/".into(),
            "http://127.0.0.1:18599@evil/".into(),
            "http://127.0.0.1:18599/a b".into(),
            "http://127.0.0.1:18599/\n".into(),
            "http://127.0.0.1:18599\n".into(),
            "http://127.0.0.1:18599/a\r".into(),
            "http://127.0.0.1:18599/\u{ad}".into(),
            "http://127.0.0.1:18599/%41".into(),
            " http://127.0.0.1:18599/".into(),
            "http://127.0.0.1:8443/".into(), // a port of another item, not this one's
            "http://127.0.0.1:8188/".into(),  // an engine's port
            18599.into(),
            serde_json::json!(["http://127.0.0.1:18599/"]),
        ] {
            assert!(with_npu(|i| i["health_url"] = bad.clone()).is_err(), "health_url {bad:?} must be refused");
        }
        // only for kind process
        assert!(with_item("cleanup", |r| r["health_url"] = "http://127.0.0.1:18599/".into()).is_err(), "task + health_url");
        assert!(with_item("cleanup", |r| r["health_url"] = serde_json::Value::Null).is_err());
        assert!(with_item("cleanup", |r| r["tab"] = "local".into()).is_ok(), "tab is fine on a task");
        // on a shipped process item with its own port
        assert!(with_item("board", |r| r["health_url"] = "http://127.0.0.1:8790/health".into()).is_ok());
        assert!(with_item("board", |r| r["health_url"] = "http://127.0.0.1:8791/health".into()).is_err());
        assert_eq!(health_port("http://127.0.0.1:65535"), Some(65535));
        assert_eq!(health_port("http://127.0.0.1:1/x"), Some(1));
        assert_eq!(health_port("http://127.0.0.1:99999"), None);
    }

    #[test]
    fn resident_ports_never_overlap_service_ports() {
        for port in [8188, 11434, 8765, 7860, 8080] {
            assert!(with_npu(|i| {
                i["ports"] = serde_json::json!([port]);
                i["health_url"] = format!("http://127.0.0.1:{port}/").into();
            })
            .is_err(), "port {port} belongs to a service");
            assert!(with_item("board", |r| r["ports"] = serde_json::json!([port])).is_err(), "board on {port}");
        }
        // A service port of 0 (berthd) is no port.
        assert!(with_item("board", |r| r["ports"] = serde_json::json!([8790, 9])).is_ok());
        // A service that moves onto a resident port is refused the same way.
        assert!(with(|v| {
            let s = v["services"].as_array_mut().unwrap().iter_mut().find(|s| s["id"] == "comfyui").unwrap();
            s["port"] = 8790.into();
        })
        .is_err());
        // A task item's ports are not looked at.
        assert!(with_item("cleanup", |r| r["ports"] = serde_json::json!([8188])).is_ok());
    }

    #[test]
    fn cancel_tokens_are_well_formed_and_unique() {
        let a = new_cancel_token();
        let b = new_cancel_token();
        assert!(valid_token(&a) && valid_token(&b), "{a} {b}");
        assert_ne!(a, b);
        for bad in ["", "short", "has space 12345", "a/b-12345678", "x".repeat(41).as_str(), "토큰토큰토큰토큰"] {
            assert!(!valid_token(bad), "{bad}");
        }
        assert!(valid_token("Abc_123-xyz"));
        let j = Job::Start("board", Some(a.clone()));
        assert_eq!(j.cancel_token(), Some(a.as_str()));
        assert_eq!(j.verb(), "켜기");
        assert_eq!(Job::Stop("board").cancel_token(), None);
        assert!(cancel_path("board", &a).ends_with(&format!(r"\logs\svc-board-{a}.cancel")));
        assert!(request_cancel("board", "bad token").is_err());
        assert!(request_cancel("../x", &a).is_err());
        assert_eq!(verdict("[취소] notes 켜기 중단 및 정리 완료"), Some(true));
    }

    #[test]
    fn status_line_is_read_strictly() {
        let m = parse_status(
            "noise\n{\"ok\":true,\"items\":{\"gateway\":{\"state\":\"conflict\",\"detail\":\"8443: node\"}}}\n",
        )
        .unwrap();
        assert_eq!(m["gateway"].state, State::Conflict);
        assert!(parse_status("{\"ok\":false,\"items\":{}}").is_none());
        assert!(parse_status("{\"ok\":true,\"items\":{\"gateway\":{\"state\":\"maybe\"}}}").is_none());
        assert!(parse_status("").is_none());
        let m = parse_status("{\"ok\":true,\"items\":{\"gateway\":{\"state\":\"partial\",\"detail\":\"8443: \\ub2eb\\ud798\",\"block\":\"x\"}}}").unwrap();
        assert_eq!(m["gateway"].state, State::Partial);
        assert_eq!(m["gateway"].block, "x");
        assert_eq!(verdict("  [실패] 끄지 않습니다"), Some(false));
        assert_eq!(verdict("[완료] 꺼짐"), Some(true));
        assert_eq!(verdict("  끔: node.exe 1"), None);
        // A restart whose start died after the stop's "[완료]": the exit code wins.
        assert!(!settle("정리 후 켜기", Some((true, "[완료] 꺼짐".into())), Some(false)).0);
        assert!(settle("켜기", Some((true, "[완료] 켜짐".into())), Some(true)).0);
        assert!(!settle("끄기", Some((false, "[실패] 끄지 않습니다".into())), Some(true)).0);
        assert!(!settle("끄기", None, None).0);
        let s = Snap::default();
        assert_eq!(s.state("gateway"), State::Unknown);
    }
}
