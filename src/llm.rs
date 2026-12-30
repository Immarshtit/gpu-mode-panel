//! 컴퓨터 자원 관리: an "LLM 모드" (free RAM/VRAM by closing apps and stopping
//! services while a big model runs), driven by an optional script, as a page of this window.
//!
//! What it shows and does:
//! - LLM 모드 켜기 · 끄기 · 상태, and when the next 10-minute 정리 runs;
//! - 미승인: programs running now that the next 정리 would close, each with
//!   [임시승인] (kept until LLM 모드 is turned off — the user's choice, 12-18);
//! - the four lists (종료할 앱 · 경로로 종료 · 중지할 서비스 · 시작 프로그램 허용)
//!   with add / remove.
//!
//! All the work stays in `scripts\llm-mode.ps1` (user-supplied, optional): this file
//! only runs it (`Json` to read, `Approve`/`Revoke`/`ListAdd`/`ListRemove`/`On`/`Off`/
//! `Reapply`/`Status` to act). The checks on what may go into a list live in the
//! script alone, so the window and the command line cannot disagree. Same split as
//! `scripts\gui-action.ps1` and `scripts\resident.ps1`.

use crate::theme;
use eframe::egui;
use serde::Deserialize;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// How often the page re-reads the state while it is shown. Each read is one
/// PowerShell run (~1.5 s), so it only happens while this page is on screen.
const POLL_SECS: u64 = 6;
/// The picker shows this many; '찾기' narrows the rest.
const PICK_SHOWN: usize = 60;

const PIN_HOVER: &str = "고정 승인 — LLM 모드를 꺼도 남습니다. 종료 목록에 걸려도 끄지 않습니다 ('고정 승인' 칸에서 풀기)";

pub fn script_path() -> String {
    format!(r"{}\scripts\llm-mode.ps1", crate::resident::root())
}

/// Where the 10-minute 정리 writes what it closed (`%ProgramData%\LLMMode`).
pub fn reapply_log() -> String {
    let pd = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
    format!(r"{pd}\LLMMode\reapply.log")
}

// ---------------------------------------------------------------- script state (Json)

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Status {
    pub ok: bool,
    pub error: Option<String>,
    pub config_error: Option<String>,
    pub config_path: Option<String>,
    pub on: bool,
    pub since: Option<String>,
    pub state_error: Option<String>,
    pub elevated: bool,
    pub minutes: u32,
    pub task: Task,
    pub last_reapply: Option<String>,
    /// What the last '끄기' could not put back (user 12-20: one missing service kept
    /// LLM 모드 "on" for good). The next 끄기 retries only these; [이대로 끄기] drops them.
    pub off_failed: Vec<String>,
    pub off_tried: Option<String>,
    /// `None`: the script could not judge (broken config, service list unreadable) —
    /// `pending_error` says why. Never shown as "nothing to close".
    pub pending: Option<Vec<Target>>,
    pub pending_error: Option<String>,
    pub services_error: Option<String>,
    pub approved: Vec<Approved>,
    /// 고정 승인: approvals that outlive LLM 모드 (the `pinned` list, user 12-18).
    pub pinned: Vec<PinnedApp>,
    /// `None`: could not judge (same reasons as `pending`).
    pub apply_needed: Option<Vec<String>>,
    pub lists: Lists,
    pub procs: Vec<Proc>,
    pub services: Vec<Svc>,
    pub startup: Vec<Startup>,
    pub sys: Sys,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Task {
    /// `None`: the script could not read it (not the same as "there is none").
    pub exists: Option<bool>,
    pub error: Option<String>,
    pub state: Option<String>,
    pub last_run: Option<String>,
    pub next_run: Option<String>,
    pub next_in_sec: Option<i64>,
    pub last_result: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Target {
    pub name: String,
    pub count: u32,
    pub mb: i64,
    pub path: Option<String>,
    pub rule: String,
    /// Which list the rule came from (`kill`, `kill_paths`, `startup`) and its value:
    /// what '목록에서 빼기' takes out.
    pub rule_list: Option<String>,
    pub rule_value: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Approved {
    pub name: String,
    pub at: String,
    pub running: u32,
    pub mb: i64,
    /// Would the 정리 close it without the approval?
    pub target: bool,
    pub rule: Option<String>,
    pub rule_list: Option<String>,
    pub rule_value: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PinnedApp {
    pub name: String,
    pub note: String,
    pub running: u32,
    pub mb: i64,
    /// Would the 정리 close it without the pin? `rule` says by which rule.
    pub target: bool,
    pub rule: Option<String>,
}

/// The list a kill rule can be taken out of (a closed startup folder is not one).
fn removable(list: Option<&str>) -> Option<ListKind> {
    match list {
        Some("kill") => Some(ListKind::Kill),
        Some("kill_paths") => Some(ListKind::KillPaths),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Entry {
    pub value: String,
    pub note: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Lists {
    pub kill: Vec<Entry>,
    pub kill_paths: Vec<Entry>,
    pub services: Vec<Entry>,
    pub startup_keep: Vec<Entry>,
    pub pinned: Vec<Entry>,
}

impl Lists {
    pub fn get(&self, kind: ListKind) -> &[Entry] {
        match kind {
            ListKind::Kill => &self.kill,
            ListKind::KillPaths => &self.kill_paths,
            ListKind::Services => &self.services,
            ListKind::StartupKeep => &self.startup_keep,
            ListKind::Pinned => &self.pinned,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Proc {
    pub name: String,
    pub count: u32,
    pub mb: i64,
    pub path: Option<String>,
    pub protected: bool,
    pub service: bool,
    pub target: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Svc {
    pub name: String,
    pub display: String,
    pub state: String,
    pub start: String,
    /// Why it may not go on the 중지할 서비스 list (remote access, security, or a
    /// service those lean on). Never offered in the picker.
    pub blocked: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Startup {
    pub name: String,
    pub command: String,
    pub enabled: bool,
    pub kept: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Sys {
    pub ram_total_gb: Option<f64>,
    pub ram_used_gb: Option<f64>,
    pub gpu: Option<String>,
    pub gpu_util: Option<i64>,
    pub vram_used_mb: Option<i64>,
    pub vram_total_mb: Option<i64>,
    pub power: Option<String>,
    pub mem_compression: Option<bool>,
}

/// Fields a good answer always carries. Missing one is a broken answer, not an empty
/// list (`#[serde(default)]` alone would read a missing `pending` as "nothing to close").
const REQUIRED: [&str; 12] = [
    "on", "elevated", "task", "pending", "approved", "pinned", "apply_needed", "lists", "procs", "services", "startup", "sys",
];

/// The script prints one JSON line (ASCII, Korean as `\uXXXX`). A wrong shape is an
/// error, never an empty "nothing to close".
pub fn parse_status(text: &str) -> Result<Status, String> {
    let line = text
        .lines()
        .map(|l| l.trim().trim_start_matches('\u{feff}'))
        .rfind(|l| l.starts_with('{'))
        .ok_or_else(|| "상태를 읽지 못했습니다 (JSON 없음)".to_string())?;
    let v: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("상태 JSON 해석 실패: {e}"))?;
    if v.get("ok").and_then(|o| o.as_bool()) != Some(true) {
        let e = v.get("error").and_then(|e| e.as_str()).unwrap_or("상태 읽기 실패");
        return Err(e.to_string());
    }
    if let Some(k) = REQUIRED.iter().find(|k| v.get(**k).is_none()) {
        return Err(format!("상태 JSON 에 '{k}' 가 없습니다 — 스크립트와 창의 판이 다를 수 있습니다"));
    }
    let mut s: Status = serde_json::from_value(v).map_err(|e| format!("상태 JSON 해석 실패: {e}"))?;
    if s.pending.is_none() && s.pending_error.is_none() {
        s.pending_error = Some("판정할 수 없습니다 (이유를 받지 못함)".into());
    }
    Ok(s)
}

// ---------------------------------------------------------------- lists

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKind {
    Kill,
    KillPaths,
    Services,
    StartupKeep,
    /// 고정 승인 — never closed, LLM 모드 off and on again included.
    Pinned,
}

impl ListKind {
    pub const ALL: [ListKind; 5] =
        [ListKind::Kill, ListKind::Services, ListKind::StartupKeep, ListKind::KillPaths, ListKind::Pinned];

    /// The `-List` value the script takes.
    pub fn key(self) -> &'static str {
        match self {
            ListKind::Kill => "kill",
            ListKind::KillPaths => "kill_paths",
            ListKind::Services => "services",
            ListKind::StartupKeep => "startup_keep",
            ListKind::Pinned => "pinned",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ListKind::Kill => "종료할 앱",
            ListKind::KillPaths => "경로로 종료",
            ListKind::Services => "중지할 서비스",
            ListKind::StartupKeep => "시작 프로그램 허용",
            ListKind::Pinned => "고정 승인",
        }
    }

    fn help(self) -> &'static str {
        match self {
            ListKind::Kill => "LLM 모드 동안 끌 프로그램 이름 (.exe 없이, 와일드카드 * ? 가능). 바꾸면 다음 정리부터 반영됩니다.",
            ListKind::KillPaths => "이름이 흔한 프로그램(updater 등)을 폴더 경로로 골라 끕니다. 예: *\\Google\\GoogleUpdater\\*",
            ListKind::Services => "LLM 모드 동안 중지 + 사용 안 함, 끌 때 원래대로 돌아갑니다. 켜진 동안 바꾸면 '바뀐 설정 적용'.",
            ListKind::StartupKeep => "LLM 모드에서도 끄지 않을 시작 프로그램 (이름이나 명령줄 패턴). 나머지 시작 프로그램은 켜진 동안 꺼집니다.",
            ListKind::Pinned => "임시승인과 달리 LLM 모드를 꺼도 남는 승인. 종료 목록·경로 규칙에 걸려도 끄지 않습니다 (정확한 이름, .exe 없이, 와일드카드 없음).",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            ListKind::Kill => "프로그램 이름 (예: KakaoTalk)",
            ListKind::KillPaths => r"경로 패턴 (예: *\회사\앱\*)",
            ListKind::Services => "서비스 이름 (예: SysMain)",
            ListKind::StartupKeep => "이름 패턴 (예: *Discord*)",
            ListKind::Pinned => "프로그램 이름 (예: KakaoTalk)",
        }
    }
}

/// What the window refuses before it ever calls the script: a value PowerShell
/// would read as a parameter name (`-x`) or that breaks its argument quoting (`"`).
/// Everything else is the script's call.
pub fn precheck(value: &str, note: &str) -> Result<(), String> {
    let v = value.trim();
    if v.is_empty() {
        return Err("값을 넣으세요".into());
    }
    if v.starts_with('-') || note.trim().starts_with('-') {
        return Err("'-' 로 시작할 수 없습니다".into());
    }
    if v.contains('"') || note.contains('"') {
        return Err("큰따옴표(\")는 쓸 수 없습니다".into());
    }
    if v.chars().chain(note.chars()).any(|c| c.is_control()) {
        return Err("제어 문자는 쓸 수 없습니다".into());
    }
    Ok(())
}

// ---------------------------------------------------------------- jobs

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    On,
    Off,
    /// 끄기 that ends with what an earlier 끄기 could not put back (`Off -Force`): the
    /// script writes where each leftover lives and its old value to a recovery file and
    /// deletes the state file — without restoring anything again. Carries the 켠 시각
    /// and the 지난 끄기 시각 the window showed (review 2-1): if either changed in
    /// between (turned off and on, or retried with other leftovers), the script refuses.
    OffForce { since: String, tried: String },
    /// Only the changed lists while on (startup, services, the 정리 task) — no app is
    /// closed. Carries the 켠 시각 the window saw: the script refuses if LLM 모드 was
    /// turned off and on again in between.
    Apply(String),
    /// The 10-minute 정리, now.
    Reapply,
    Status,
    Approve(String),
    Revoke(String),
    Add { list: ListKind, value: String, note: String },
    Remove { list: ListKind, value: String },
}

impl Job {
    pub fn verb(&self) -> String {
        match self {
            Job::On => "LLM 모드 켜기".into(),
            Job::Off => "LLM 모드 끄기".into(),
            Job::OffForce { .. } => "LLM 모드 이대로 끄기".into(),
            Job::Apply(_) => "바뀐 설정 적용".into(),
            Job::Reapply => "지금 정리".into(),
            Job::Status => "상태 자세히".into(),
            Job::Approve(n) => format!("{n} 임시승인"),
            Job::Revoke(n) => format!("{n} 승인 취소"),
            Job::Add { list: ListKind::Pinned, value, .. } => format!("{value} 고정"),
            Job::Remove { list: ListKind::Pinned, value } => format!("{value} 고정 풀기"),
            Job::Add { list, value, .. } => format!("{} '{value}' 추가", list.label()),
            Job::Remove { list, value } => format!("{} '{value}' 빼기", list.label()),
        }
    }

    /// The script's arguments (after `-File <script>`).
    pub fn args(&self) -> Vec<String> {
        let mut a: Vec<String> = match self {
            // This window runs elevated already; never let the script raise its own UAC.
            Job::On => vec!["On".into(), "-NoElevate".into()],
            Job::Apply(since) => vec!["Apply".into(), "-NoElevate".into(), "-Since".into(), since.clone()],
            Job::Off => vec!["Off".into(), "-NoElevate".into()],
            Job::OffForce { since, tried } => vec![
                "Off".into(),
                "-NoElevate".into(),
                "-Force".into(),
                "-Since".into(),
                since.clone(),
                "-Tried".into(),
                tried.clone(),
            ],
            Job::Reapply => vec!["Reapply".into()],
            Job::Status => vec!["Status".into()],
            Job::Approve(n) => vec!["Approve".into(), "-Name".into(), n.clone()],
            Job::Revoke(n) => vec!["Revoke".into(), "-Name".into(), n.clone()],
            Job::Add { list, value, note } => {
                let mut v = vec!["ListAdd".into(), "-List".into(), list.key().into(), "-Value".into(), value.clone()];
                if !note.trim().is_empty() {
                    v.push("-Note".into());
                    v.push(note.trim().to_string());
                }
                v
            }
            Job::Remove { list, value } => {
                vec!["ListRemove".into(), "-List".into(), list.key().into(), "-Value".into(), value.clone()]
            }
        };
        a.push("-Utf8".into());
        a
    }
}

pub enum Event {
    Log(String),
    /// A job began (`Some(verb)`) or ended (`None`).
    Busy(Option<String>),
    /// When the job ended, stamped by the worker *before* it wakes the poller.
    /// Stamping it when the window drains the event instead (up to a frame later)
    /// made the read that the wake started look older than the job: the page
    /// stayed locked until the next poll, ~10 s after a click (user, 12-18).
    Ended(Instant),
    /// How it ended: ok, and the line to show under the card.
    Result(bool, String),
}

fn ps(args: &[String]) -> std::process::Command {
    let mut c = std::process::Command::new("powershell.exe");
    c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &script_path()])
        .args(args)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    c.creation_flags(crate::os::CREATE_NO_WINDOW);
    c
}

/// The script's verdict lines: `[완료] …` / `[실패] …` (list and approval jobs),
/// `FAIL: …` / `완료.` (On/Off).
fn verdict(line: &str) -> Option<bool> {
    let t = line.trim();
    if t.starts_with("[완료]") || t.starts_with("완료.") {
        Some(true)
    } else if t.starts_with("[실패]") || t.starts_with("FAIL:") || t.starts_with("경고:") {
        Some(false)
    } else {
        None
    }
}

fn settle(verb: &str, last: Option<(bool, String)>, exit_ok: Option<bool>) -> (bool, String) {
    match (last, exit_ok) {
        (Some((false, line)), _) => (false, line),
        (Some((true, line)), Some(true)) => (true, line),
        (_, Some(false)) => (false, format!("[실패] {verb} — 스크립트가 실패로 끝났습니다 (아래 로그 참고)")),
        (Some((true, line)), None) => (false, format!("[실패] {verb} — 끝을 확인하지 못했습니다 (마지막 줄: {line})")),
        (None, Some(true)) => (true, format!("[완료] {verb}")),
        (None, None) => (false, format!("[실패] {verb} — 결과를 읽지 못했습니다")),
    }
}

fn run_job(job: &Job, tx: &Sender<Event>) -> (bool, String) {
    let verb = job.verb();
    if crate::resident::preview() {
        return (false, format!("[실패] 미리보기({}) — 다른 체크아웃이라 바꾸지 않습니다", crate::resident::root()));
    }
    let mut cmd = ps(&job.args());
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (false, format!("[실패] {verb} — 실행 오류: {e}")),
    };
    // Read stderr on its own thread so a full pipe can never stall the script.
    let err_thread = child.stderr.take().map(|e| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for chunk in BufReader::new(e).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&chunk).trim_end().to_string();
                if !line.trim().is_empty() {
                    let _ = tx.send(Event::Log(format!("  ! {line}")));
                }
            }
        })
    });
    let mut last: Option<(bool, String)> = None;
    if let Some(out) = child.stdout.take() {
        // `-Utf8` makes the script write UTF-8 to the pipe (the console codepage
        // would garble the Korean).
        for chunk in BufReader::new(out).split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&chunk).trim_end().to_string();
            if line.trim().is_empty() {
                continue;
            }
            if let Some(ok) = verdict(&line) {
                last = Some((ok, line.trim().to_string()));
            }
            let _ = tx.send(Event::Log(line));
        }
    }
    let exit_ok = child.wait().ok().map(|s| s.success());
    if let Some(t) = err_thread {
        let _ = t.join();
    }
    if *job == Job::Reapply && exit_ok == Some(true) {
        // The 정리 is silent by design (it runs from a scheduled task); its record
        // is the last line of reapply.log.
        let tail = std::fs::read_to_string(reapply_log())
            .ok()
            .and_then(|t| t.lines().last().map(|l| l.trim_start_matches('\u{feff}').to_string()));
        return (true, format!("[완료] 지금 정리 끝 — 마지막 기록: {}", tail.unwrap_or_else(|| "없음".into())));
    }
    settle(&verb, last, exit_ok)
}

fn worker(rx: Receiver<Job>, tx: Sender<Event>, wake: Sender<()>) {
    while let Ok(job) = rx.recv() {
        let verb = job.verb();
        let _ = tx.send(Event::Busy(Some(verb.clone())));
        let _ = tx.send(Event::Log(format!(">> {verb}")));
        let (ok, msg) = run_job(&job, &tx);
        let _ = tx.send(Event::Log(format!("  {msg}")));
        let _ = tx.send(Event::Result(ok, msg));
        let _ = tx.send(Event::Ended(Instant::now()));
        let _ = tx.send(Event::Busy(None));
        let _ = wake.send(());
    }
}

#[derive(Default, Clone)]
pub struct Snap {
    pub status: Option<Arc<Status>>,
    /// When the read behind `status` began: a result older than the last job's end
    /// does not show that job's effect yet.
    pub read_started: Option<Instant>,
    /// When the last read finished (successful or not).
    pub at: Option<Instant>,
    /// The last read failed: shown above the last good state.
    pub error: Option<String>,
}

fn poller(snap: Arc<Mutex<Snap>>, active: Arc<AtomicBool>, wake: Receiver<()>) {
    loop {
        if active.load(Ordering::Relaxed) {
            let t0 = Instant::now();
            let res = match ps(&["Json".to_string()]).output() {
                Ok(o) => {
                    let parsed = parse_status(&String::from_utf8_lossy(&o.stdout));
                    if o.status.success() {
                        parsed
                    } else {
                        // A failed run is a failed read, whatever it printed.
                        let err = String::from_utf8_lossy(&o.stderr);
                        let why = parsed.err().or_else(|| err.lines().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string()));
                        Err(format!("Json 이 실패로 끝났습니다 ({})", why.unwrap_or_else(|| format!("종료 코드 {:?}", o.status.code()))))
                    }
                }
                Err(e) => Err(format!("실행 오류: {e}")),
            };
            if let Ok(mut g) = snap.lock() {
                match res {
                    Ok(s) => {
                        g.status = Some(Arc::new(s));
                        g.read_started = Some(t0);
                        g.error = None;
                    }
                    Err(e) => g.error = Some(e),
                }
                g.at = Some(Instant::now());
            }
        }
        match wake.recv_timeout(Duration::from_secs(POLL_SECS)) {
            Ok(()) => while wake.try_recv().is_ok() {},
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

// ---------------------------------------------------------------- page state

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    On,
    Off,
    /// With the 켠 시각, 지난 끄기 시각 and failures it was opened for: if a retry
    /// changed them (or the mode was turned off and on), the dialog closes unsent.
    OffForce { since: String, tried: String, failed: Vec<String> },
    /// With the 켠 시각 it was opened for.
    Apply(String),
}

impl Confirm {
    /// The dialog only makes sense in the state it was opened for; anything else
    /// (turned off elsewhere, turned off and on again) closes it unsent.
    pub fn still_valid(&self, st: &Status) -> bool {
        match self {
            Confirm::On => !st.on,
            Confirm::Off => st.on,
            Confirm::OffForce { since, tried, failed } => {
                st.on
                    && !failed.is_empty()
                    && &st.off_failed == failed
                    && st.since.as_deref() == Some(since.as_str())
                    && st.off_tried.as_deref() == Some(tried.as_str())
            }
            Confirm::Apply(since) => st.on && st.since.as_deref() == Some(since.as_str()),
        }
    }
}

/// Which half of the page is shown (user, 12-18): the lists sat under the
/// approvals on one long page with their own scroll box inside the page's, so
/// the wheel had to move two scroll bars. One half at a time, one scroll bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmView {
    Approvals,
    Lists,
    /// 프로그램 강제종료 (user 12-20): every process with its memory, CPU and VRAM.
    Procs,
}

impl LlmView {
    pub const ALL: [LlmView; 3] = [LlmView::Approvals, LlmView::Lists, LlmView::Procs];

    pub fn label(self) -> &'static str {
        match self {
            LlmView::Approvals => "LLM 모드 관리 · 임시승인 목록",
            LlmView::Lists => "LLM 모드 관리 · 앱 목록",
            LlmView::Procs => "프로그램 강제종료",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            LlmView::Approvals => "approvals",
            LlmView::Lists => "lists",
            LlmView::Procs => "procs",
        }
    }
}

/// Button colours by what a button does (user, 12-18: the buttons were hard to
/// tell apart — almost all were plain white).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    /// 켜기 · 임시승인
    Go,
    /// 끄기 · 빼기 · 목록에서 빼기
    Stop,
    /// 지금 정리 · 승인 취소 · 고정 풀기
    Caution,
    /// 추가 · 고정 · 바뀐 설정 적용
    Main,
    /// 보기만 하는 것
    Plain,
}

pub(crate) fn tone(p: &theme::Palette, t: Tone) -> (egui::Color32, egui::Color32, egui::Color32) {
    match t {
        Tone::Go => (p.success_bg, p.success_fg, p.success_fg),
        Tone::Stop => (p.error_bg, p.error_fg, p.error_fg),
        Tone::Caution => (p.warn_bg, p.warn_fg, p.warn_fg),
        Tone::Main => (p.info_bg, p.info_fg, p.primary_bg),
        Tone::Plain => (p.btn_bg, p.btn_fg, p.btn_border),
    }
}

pub struct LlmUi {
    pub snap: Arc<Mutex<Snap>>,
    pub jobs: Sender<Job>,
    pub events: Receiver<Event>,
    /// The page is on screen: only then does the poller read.
    pub active: Arc<AtomicBool>,
    pub wake: Sender<()>,
    pub busy: Option<(String, Instant)>,
    /// When the last job ended: until a read that began after it arrives, the
    /// buttons that depend on the state stay locked.
    pub job_end: Option<Instant>,
    /// The job the last click sent, until its effect is on screen: its button
    /// reads "처리 중…" so the click shows at once.
    pub inflight: Option<Job>,
    pub result: Option<(bool, String)>,
    pub confirm: Option<Confirm>,
    pub view: LlmView,
    pub list: ListKind,
    pub input: String,
    pub note: String,
    pub filter: String,
    pub pick_open: bool,
}

impl LlmUi {
    fn with(snap: Arc<Mutex<Snap>>, jobs: Sender<Job>, events: Receiver<Event>, active: Arc<AtomicBool>, wake: Sender<()>) -> Self {
        Self {
            snap,
            jobs,
            events,
            active,
            wake,
            busy: None,
            job_end: None,
            inflight: None,
            result: None,
            confirm: None,
            view: LlmView::Approvals,
            list: ListKind::Kill,
            input: String::new(),
            note: String::new(),
            filter: String::new(),
            pick_open: false,
        }
    }

    /// Start the poller and the worker.
    pub fn spawn() -> Self {
        let snap = Arc::new(Mutex::new(Snap::default()));
        let active = Arc::new(AtomicBool::new(false));
        let (wake_tx, wake_rx) = channel();
        let (s2, a2) = (snap.clone(), active.clone());
        std::thread::spawn(move || poller(s2, a2, wake_rx));
        let (tx_job, rx_job) = channel();
        let (tx_ev, rx_ev) = channel();
        let w2 = wake_tx.clone();
        std::thread::spawn(move || worker(rx_job, tx_ev, w2));
        Self::with(snap, tx_job, rx_ev, active, wake_tx)
    }

    /// No threads (tests): the caller owns the other ends.
    #[cfg(test)]
    pub fn detached() -> Self {
        Self::with(
            Arc::new(Mutex::new(Snap::default())),
            channel().0,
            channel().1,
            Arc::new(AtomicBool::new(false)),
            channel().0,
        )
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

    /// The shown state already includes the last job's effect.
    pub fn fresh(&self, snap: &Snap) -> bool {
        match self.job_end {
            None => true,
            Some(end) => snap.read_started.is_some_and(|s| s > end),
        }
    }

    pub fn send(&mut self, job: Job) {
        if self.busy.is_some() {
            return;
        }
        let verb = job.verb();
        let sent = job.clone();
        if self.jobs.send(job).is_ok() {
            self.inflight = Some(sent);
            self.result = None;
            self.busy = Some((verb, Instant::now()));
        } else {
            self.result = Some((false, format!("[실패] {verb} 요청을 보낼 수 없습니다")));
        }
    }

    /// The label for `job`'s button: "처리 중…" while that job is on its way.
    pub fn label<'a>(&self, job: &Job, idle: &'a str) -> &'a str {
        if self.inflight.as_ref() == Some(job) { "처리 중…" } else { idle }
    }

    /// Worker events: log lines go to the window's log panel.
    pub fn drain(&mut self, log: &mut dyn FnMut(String)) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                Event::Log(l) => log(l),
                Event::Ended(t) => self.job_end = Some(t),
                Event::Busy(b) => {
                    if let (None, Some((_, started))) = (&b, &self.busy) {
                        // No stamp from the worker for this job (should not happen): use now.
                        if self.job_end.is_none_or(|e| e < *started) {
                            self.job_end = Some(Instant::now());
                        }
                    }
                    self.busy = b.map(|v| (v, Instant::now()));
                }
                Event::Result(ok, msg) => {
                    if ok {
                        // A finished add clears the boxes for the next one.
                        if msg.contains("추가") {
                            self.input.clear();
                            self.note.clear();
                        }
                    }
                    self.result = Some((ok, msg));
                }
            }
        }
    }
}

// ---------------------------------------------------------------- page

/// "06:12" style countdown, or "곧" once the due time has passed.
fn countdown(secs: i64) -> String {
    if secs <= 0 {
        "곧".into()
    } else {
        format!("{}:{:02} 후", secs / 60, secs % 60)
    }
}

/// `2026-12-18T11:06:12` / `2026-12-18 11:06:12` → `12-18 11:06`.
fn short_time(s: &str) -> String {
    let s = s.replacen('T', " ", 1);
    if s.len() >= 16 && s.is_char_boundary(5) && s.is_char_boundary(16) {
        s[5..16].to_string()
    } else {
        s
    }
}

pub(crate) fn section_title(ui: &mut egui::Ui, p: &theme::Palette, text: &str) {
    ui.label(egui::RichText::new(text).size(theme::Metrics::FONT_SECTION).color(p.text).strong());
}

pub(crate) fn small(ui: &mut egui::Ui, text: impl Into<String>, color: egui::Color32) -> egui::Response {
    ui.add(egui::Label::new(egui::RichText::new(text.into()).size(theme::Metrics::FONT_SMALL).color(color)).wrap())
}

pub(crate) fn small_trunc(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    ui.add(egui::Label::new(egui::RichText::new(text).size(theme::Metrics::FONT_SMALL).color(color)).truncate())
        .on_hover_text(text);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn button(
    ui: &mut egui::Ui,
    p: &theme::Palette,
    buttons: &mut Vec<(String, egui::Rect)>,
    key: impl FnOnce() -> String,
    label: &str,
    enabled: bool,
    (bg, fg, border): (egui::Color32, egui::Color32, egui::Color32),
) -> egui::Response {
    let b = theme::styled_button(
        label,
        theme::Metrics::FONT_SMALL,
        true,
        egui::vec2(48.0, theme::Metrics::BTN_MIN_H),
        enabled,
        bg,
        fg,
        border,
        p,
    );
    let r = ui.add_enabled(enabled, b);
    crate::push_metric_rect_with(buttons, key, r.rect);
    r
}

/// One button at the end of a table row.
struct RowBtn<'a> {
    key: String,
    label: &'a str,
    enabled: bool,
    colors: (egui::Color32, egui::Color32, egui::Color32),
    hover: String,
}

/// One table row: text on the left (truncated), buttons on the right in the
/// order given, and an optional small second line. A line under every row and a
/// darker fill under the row the mouse is on (user, 12-18). Returns the index of
/// the button clicked. Lay rows out with `item_spacing.y = 0` so the lines meet.
fn row(
    ui: &mut egui::Ui,
    p: &theme::Palette,
    buttons: &mut Vec<(String, egui::Rect)>,
    title: &str,
    sub: Option<(&str, egui::Color32)>,
    btns: Vec<RowBtn<'_>>,
) -> Option<usize> {
    let mut clicked = None;
    // The fill goes under the row, but its size is known only after the row.
    let bg = ui.painter().add(egui::Shape::Noop);
    let inner = egui::Frame::new().inner_margin(egui::Margin::symmetric(6, 3)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 2.0;
        let w = ui.available_width();
        ui.allocate_ui_with_layout(
            egui::vec2(w, theme::Metrics::BTN_MIN_H),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                // Right to left: the last one first, so they read in the given order.
                for (i, b) in btns.into_iter().enumerate().rev() {
                    let RowBtn { key, label, enabled, colors, hover } = b;
                    let r = button(ui, p, buttons, || key, label, enabled, colors);
                    let r = if hover.is_empty() { r } else { r.on_hover_text(hover) };
                    if r.clicked() {
                        clicked = Some(i);
                    }
                }
                let lw = ui.available_width().max(1.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(lw, theme::Metrics::BTN_MIN_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(egui::Label::new(egui::RichText::new(title).color(p.text).strong()).truncate())
                            .on_hover_text(title);
                    },
                );
            },
        );
        if let Some((text, color)) = sub {
            small_trunc(ui, text, color);
        }
    });
    let rect = inner.response.rect;
    if ui.rect_contains_pointer(rect) {
        ui.painter().set(bg, egui::Shape::rect_filled(rect, egui::CornerRadius::same(4), p.neutral_bg));
    }
    ui.painter().hline(rect.x_range(), rect.bottom(), egui::Stroke::new(1.0, p.border));
    clicked
}

/// [고정] for an approval row: a pin that outlives LLM 모드 (user, 12-18).
fn pin_job(name: &str) -> Job {
    Job::Add { list: ListKind::Pinned, value: name.to_string(), note: String::new() }
}

/// [목록에서 빼기]: the rule that would close it, out of its list — or nothing to
/// offer when the rule is not a list value (a closed startup folder).
fn unlist_job(list: Option<&str>, value: Option<&str>) -> Option<(Job, String)> {
    let kind = removable(list)?;
    let value = value.filter(|v| !v.is_empty())?;
    let wide = kind == ListKind::KillPaths || value.contains(['*', '?', '[']);
    let hover = if wide {
        format!(
            "'{}' 의 '{value}' 규칙을 뺍니다 — 이 규칙에 걸리는 다른 프로그램도 더는 안 꺼집니다. 이 프로그램만 남기려면 [고정]",
            kind.label()
        )
    } else {
        format!("'{}' 에서 '{value}' 를 뺍니다 — LLM 모드를 꺼도 그대로 (다시 넣으려면 '앱 목록')", kind.label())
    };
    Some((Job::Remove { list: kind, value: value.to_string() }, hover))
}

/// A picker candidate: what the row says, and what goes into the box.
struct Pick {
    label: String,
    value: String,
}

fn candidates(st: &Status, kind: ListKind) -> Vec<Pick> {
    let have = |v: &str| st.lists.get(kind).iter().any(|e| e.value.eq_ignore_ascii_case(v));
    match kind {
        ListKind::Kill => st
            .procs
            .iter()
            // A process whose path this window cannot read is a system one: never offered.
            .filter(|p| p.path.is_some() && !p.protected && !p.service && !p.target && !have(&p.name))
            .map(|p| Pick {
                label: format!("{} ×{} · {} MB", p.name, p.count, p.mb),
                value: p.name.clone(),
            })
            .collect(),
        ListKind::KillPaths => {
            let mut v: Vec<Pick> = Vec::new();
            for p in st.procs.iter().filter(|p| !p.protected && !p.service && !p.target) {
                let Some(path) = p.path.as_deref() else { continue };
                let Some(dir) = path.rfind('\\').map(|i| &path[..i]) else { continue };
                let value = format!("{dir}\\*");
                if have(&value) || v.iter().any(|x| x.value.eq_ignore_ascii_case(&value)) {
                    continue;
                }
                v.push(Pick { label: format!("{value}  ({} · {} MB)", p.name, p.mb), value });
            }
            v
        }
        ListKind::Services => {
            let mut v: Vec<&Svc> = st.services.iter().filter(|s| s.blocked.is_none() && !have(&s.name)).collect();
            v.sort_by_key(|s| (s.state != "Running", s.name.to_ascii_lowercase()));
            v.into_iter()
                .map(|s| Pick {
                    label: format!("{} — {} ({}, {})", s.name, s.display, s.state, s.start),
                    value: s.name.clone(),
                })
                .collect()
        }
        ListKind::Pinned => {
            // What the 정리 would close comes first: that is what a pin is for.
            let mut v: Vec<&Proc> = st
                .procs
                .iter()
                .filter(|p| p.path.is_some() && !p.protected && !p.service && !have(&p.name))
                .collect();
            v.sort_by_key(|p| !p.target);
            v.into_iter()
                .map(|p| Pick {
                    label: format!("{} ×{} · {} MB{}", p.name, p.count, p.mb, if p.target { " · 정리 대상" } else { "" }),
                    value: p.name.clone(),
                })
                .collect()
        }
        ListKind::StartupKeep => st
            .startup
            .iter()
            .filter(|s| !s.kept)
            .map(|s| Pick {
                label: format!("{} — {}{}", s.name, if s.enabled { "" } else { "(꺼짐) " }, s.command),
                value: s.name.clone(),
            })
            .collect(),
    }
}

impl crate::App {
    /// The 컴퓨터 자원 관리 page.
    pub(crate) fn render_llm_tab(
        &mut self,
        ui: &mut egui::Ui,
        layout: crate::LayoutSpec,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
    ) {
        let snap = self.llm.snap.lock().map(|g| g.clone()).unwrap_or_default();
        let gap = if layout.compact_h { 6.0 } else { 10.0 };
        let preview = crate::resident::preview();
        let fresh = self.llm.fresh(&snap);
        let busy = self.llm.busy.is_some() || self.llm.confirm.is_some() || !fresh;
        if self.llm.busy.is_none() && fresh {
            self.llm.inflight = None;
        }
        let mut job: Option<Job> = None;

        // Which half: approvals or lists (never both — one scroll bar).
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
            for v in LlmView::ALL {
                let sel = self.llm.view == v;
                let colors = if sel { (p.primary_bg, p.primary_fg, p.primary_bg) } else { tone(p, Tone::Plain) };
                if button(ui, p, buttons, || format!("llm:page:{}", v.key()), v.label(), true, colors).clicked() {
                    self.llm.view = v;
                }
            }
        });
        ui.add_space(if layout.compact_h { 4.0 } else { 8.0 });
        if self.llm.view == LlmView::Procs {
            self.render_procs(ui, layout, p, buttons);
            return;
        }

        let Some(st) = snap.status.clone() else {
            section_title(ui, p, "LLM 모드");
            theme::card_frame(p, layout.compact_h).show(ui, |ui| {
                ui.set_width(ui.available_width());
                match &snap.error {
                    Some(e) => small(ui, format!("상태를 읽지 못했습니다: {e}"), p.error_fg),
                    None => small(ui, "상태 읽는 중… (llm-mode.ps1 Json, 1~2초)", p.text_muted),
                };
            });
            return;
        };
        let admin = st.elevated && !preview;
        let cfg_ok = st.config_error.is_none();
        let act = admin && !busy;
        // List edits need no admin rights (the file is the user's).
        let edit_ok = cfg_ok && !busy && !preview;

        // ---------------- LLM 모드 card
        ui.horizontal_wrapped(|ui| {
            section_title(ui, p, "LLM 모드");
            let (bg, fg, label) = if st.on {
                (p.success_bg, p.success_fg, "켜짐")
            } else {
                (p.neutral_bg, p.neutral_fg, "꺼짐")
            };
            theme::pill_frame(bg).show(ui, |ui| {
                ui.label(egui::RichText::new(label).size(theme::Metrics::FONT_TINY).color(fg).strong());
            });
            if let Some((verb, t0)) = &self.llm.busy {
                ui.label(
                    egui::RichText::new(format!("{verb} 중 {:.1}초", t0.elapsed().as_secs_f32()))
                        .size(theme::Metrics::FONT_SMALL)
                        .color(p.timing_live),
                );
            }
        });
        ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });
        theme::card_frame(p, layout.compact_h).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(e) = &st.config_error {
                small(ui, format!("{e} — 켜기·정리를 하지 않습니다. 파일을 고친 뒤 '새로 고침'."), p.error_fg);
            }
            if let Some(e) = &st.state_error {
                small(ui, e.clone(), p.error_fg);
            }
            if let Some(e) = &snap.error {
                small(ui, format!("마지막 읽기 실패 (아래는 그 전 상태): {e}"), p.warn_fg);
            }
            if let Some(e) = &st.services_error {
                small(ui, format!("{e} — 서비스인지 가려낼 수 없어 정리·서비스 목록 고치기를 하지 않습니다"), p.error_fg);
            }
            if !fresh && self.llm.busy.is_none() {
                small(ui, "결과 반영 중 — 상태를 다시 읽는 동안 버튼을 잠급니다…", p.text_muted);
            }
            if preview {
                small(ui, format!("미리보기({}) — 보기만 하고 모든 버튼을 잠갔습니다.", crate::resident::root()), p.warn_fg);
            } else if !st.elevated {
                small(ui, "이 창이 관리자 권한이 아니라 켜기·끄기·정리·임시승인을 잠갔습니다 — 'GPU 모드.bat' 로 여세요. (목록 고치기는 됩니다)", p.warn_fg);
            }
            if st.on {
                let mut line = format!("켠 시각 {}", st.since.as_deref().map(short_time).unwrap_or_else(|| "?".into()));
                match (st.task.exists, st.task.next_in_sec) {
                    (Some(true), Some(s)) => {
                        let left = s - snap.at.map(|t| t.elapsed().as_secs() as i64).unwrap_or(0);
                        line.push_str(&format!(" · 다음 자동 정리 {} ({}분마다)", countdown(left), st.minutes));
                    }
                    (Some(true), None) => line.push_str(&format!(" · 자동 정리 {}분마다", st.minutes)),
                    _ => {}
                }
                small(ui, line, p.text);
                if !st.off_failed.is_empty() {
                    let when = st.off_tried.as_deref().map(|t| format!(" ({})", t.replace('T', " "))).unwrap_or_default();
                    small(
                        ui,
                        format!("끄기가 다 끝나지 않았습니다{when} — 되돌리지 못한 것 {}건:", st.off_failed.len()),
                        p.error_fg,
                    );
                    for f in &st.off_failed {
                        small_trunc(ui, &format!("  - {f}"), p.error_fg);
                    }
                    small(
                        ui,
                        "'끄기' 를 다시 누르면 이것만 다시 합니다. 계속 실패하면 [이대로 끄기] — 남은 것은 직접 되돌려야 합니다. 그동안 자동 정리·지금 정리·바뀐 설정 적용은 멈춥니다.",
                        p.warn_fg,
                    );
                }
                match st.task.exists {
                    Some(false) if st.off_failed.is_empty() => {
                        small(
                            ui,
                            "자동 정리 예약 작업이 없습니다 — 끄기가 중간에 멈춘 것이면 '끄기' 를 다시, 계속 켜 둘 거면 '바뀐 설정 적용' 으로 다시 등록합니다.",
                            p.warn_fg,
                        );
                    }
                    Some(false) => {}
                    None => {
                        let why = st.task.error.as_deref().unwrap_or("이유 모름");
                        small_trunc(ui, &format!("자동 정리 예약 작업을 확인하지 못했습니다 ({why})"), p.text_muted);
                    }
                    Some(true) => {}
                }
                if let Some(l) = &st.last_reapply {
                    // Only the date's own 'T' (2026-12-18T13:46) — never the T in TabTip.
                    small_trunc(ui, &format!("마지막 정리 기록: {}", l.replacen('T', " ", 1)), p.text_muted);
                }
            } else {
                small(
                    ui,
                    "꺼짐 — 켜면: 전원 최고 성능 · 메모리 압축 끔 · 서비스 중지 · 허용 목록 밖 시작 프로그램 끔 · 앱 정리(10분마다) · 화면 VRAM 절약. 끄면 모두 원래대로.",
                    p.text_muted,
                );
            }
            let s = &st.sys;
            let mut parts: Vec<String> = Vec::new();
            if let (Some(u), Some(t)) = (s.ram_used_gb, s.ram_total_gb) {
                parts.push(format!("RAM {u:.1} / {t:.1} GB"));
            }
            if let (Some(u), Some(t)) = (s.vram_used_mb, s.vram_total_mb) {
                parts.push(format!("VRAM {u} / {t} MB (GPU {}%)", s.gpu_util.unwrap_or(0)));
            }
            if let Some(pw) = &s.power {
                parts.push(format!("전원 {pw}"));
            }
            if let Some(mc) = s.mem_compression {
                parts.push(format!("메모리 압축 {}", if mc { "켜짐" } else { "꺼짐" }));
            }
            if !parts.is_empty() {
                small(ui, parts.join(" · "), p.text_muted);
            }

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                let plain = tone(p, Tone::Plain);
                if button(ui, p, buttons, || "llm:on".into(), "켜기", act && cfg_ok && !st.on, tone(p, Tone::Go))
                    .on_hover_text("LLM 모드 켜기 (전원·서비스·시작 프로그램·앱 정리·화면)")
                    .clicked()
                {
                    self.llm.confirm = Some(Confirm::On);
                }
                if button(ui, p, buttons, || "llm:off".into(), "끄기", act && st.on, tone(p, Tone::Stop))
                    .on_hover_text("켤 때 바꾼 것을 모두 원래대로")
                    .clicked()
                {
                    self.llm.confirm = Some(Confirm::Off);
                }
                // 끄는 중 (review 2-2): the 정리 and 적용 would close apps the 끄기 just
                // started again, or put the 정리 task back — locked until 끄기 is done.
                let off_pending = st.on && !st.off_failed.is_empty();
                if let (true, Some(since), Some(tried)) = (off_pending, st.since.clone(), st.off_tried.clone()) {
                    let force = Job::OffForce { since: since.clone(), tried: tried.clone() };
                    if button(ui, p, buttons, || "llm:offforce".into(), self.llm.label(&force, "이대로 끄기"), act, tone(p, Tone::Caution))
                        .on_hover_text("지난 끄기가 되돌리지 못한 것만 남긴 채 LLM 모드를 끝냅니다 (위치·원래 값은 복구 기록 파일에)")
                        .clicked()
                    {
                        self.llm.confirm = Some(Confirm::OffForce { since, tried, failed: st.off_failed.clone() });
                    }
                }
                let pending_hover = "끄기가 다 끝나지 않아 잠갔습니다 — '끄기' 를 다시 하거나 [이대로 끄기]";
                if button(ui, p, buttons, || "llm:reapply".into(), self.llm.label(&Job::Reapply, "지금 정리"), act && cfg_ok && st.on && !off_pending, tone(p, Tone::Caution))
                    .on_hover_text(if off_pending { pending_hover } else { "10분을 기다리지 않고 미승인 프로그램을 지금 끕니다 (임시승인은 남김)" })
                    .clicked()
                {
                    job = Some(Job::Reapply);
                }
                let needed = st.apply_needed.as_deref().unwrap_or(&[]);
                let n = needed.len();
                let label = if n > 0 { format!("바뀐 설정 적용 ({n})") } else { "바뀐 설정 적용".into() };
                let apply_ok = act
                    && cfg_ok
                    && st.on
                    && !off_pending
                    && st.since.is_some()
                    && st.apply_needed.is_some()
                    && (n > 0 || st.task.exists == Some(false));
                let hover = match &st.apply_needed {
                    _ if off_pending => pending_hover.to_string(),
                    None => "판정할 수 없어 잠갔습니다".to_string(),
                    Some(v) if v.is_empty() => "적용할 변경 없음".into(),
                    Some(v) => v.join("\n"),
                };
                if button(ui, p, buttons, || "llm:apply".into(), &label, apply_ok, if n > 0 { tone(p, Tone::Main) } else { plain })
                    .on_hover_text(hover)
                    .clicked()
                {
                    if let Some(since) = st.since.clone() {
                        self.llm.confirm = Some(Confirm::Apply(since));
                    }
                }
                if button(ui, p, buttons, || "llm:status".into(), "상태 자세히", !busy && !preview, plain)
                    .on_hover_text("LLM-STATUS.bat 와 같은 내용을 아래 로그에")
                    .clicked()
                {
                    job = Some(Job::Status);
                }
                if button(ui, p, buttons, || "llm:log".into(), "정리 기록", true, plain)
                    .on_hover_text(reapply_log())
                    .clicked()
                {
                    let path = reapply_log();
                    if std::path::Path::new(&path).exists() {
                        let _ = std::process::Command::new("notepad.exe").arg(&path).spawn();
                    } else {
                        self.llm.result = Some((false, format!("아직 정리 기록이 없습니다: {path}")));
                    }
                }
                if button(ui, p, buttons, || "llm:refresh".into(), "새로 고침", true, plain).clicked() {
                    self.llm.refresh();
                }
            });
            if let (true, Some(v)) = (st.on, &st.apply_needed) {
                if !v.is_empty() {
                    small_trunc(ui, &format!("적용 대기: {}", v.join(", ")), p.warn_fg);
                }
            }
            if let Some((ok, msg)) = &self.llm.result {
                small(ui, msg.clone(), if *ok { p.success_fg } else { p.error_fg });
            }
        });
        ui.add_space(gap);

        if self.llm.view == LlmView::Approvals {
            // ---------------- 미승인
            let count = st.pending.as_ref().map_or("?".to_string(), |v| v.len().to_string());
            let title = if st.on {
                format!("미승인 — 다음 정리 때 꺼짐 ({count})")
            } else {
                format!("LLM 모드를 켜면 꺼질 프로그램 ({count})")
            };
            section_title(ui, p, &title);
            ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });
            theme::card_frame(p, layout.compact_h).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let pending: &[Target] = match &st.pending {
                    Some(v) => v,
                    None => {
                        let why = st.pending_error.as_deref().unwrap_or("이유 모름");
                        small(ui, format!("판정 불가 — {why}"), p.error_fg);
                        &[]
                    }
                };
                if st.pending.as_ref().is_some_and(|v| v.is_empty()) {
                    small(ui, "없음 — 지금 떠 있는 것 중 꺼질 프로그램이 없습니다.", p.text_muted);
                }
                let can = act && st.on;
                ui.spacing_mut().item_spacing.y = 0.0;
                for t in pending.iter() {
                    let sub = match &t.path {
                        Some(path) => format!("{} · {path}", t.rule),
                        None => t.rule.clone(),
                    };
                    let hover = if st.on {
                        "LLM 모드를 끌 때까지 이 프로그램을 끄지 않습니다"
                    } else {
                        "임시승인은 LLM 모드가 켜져 있을 때 씁니다"
                    };
                    let approve = Job::Approve(t.name.clone());
                    let pin = pin_job(&t.name);
                    let unlist = unlist_job(t.rule_list.as_deref(), t.rule_value.as_deref());
                    let mut jobs = vec![approve.clone(), pin.clone()];
                    let mut btns = vec![
                        RowBtn {
                            key: format!("llm:approve:{}", t.name),
                            label: self.llm.label(&approve, "임시승인"),
                            enabled: can,
                            colors: tone(p, Tone::Go),
                            hover: hover.into(),
                        },
                        RowBtn {
                            key: format!("llm:pin:{}", t.name),
                            label: self.llm.label(&pin, "고정"),
                            enabled: edit_ok,
                            colors: tone(p, Tone::Main),
                            hover: PIN_HOVER.into(),
                        },
                    ];
                    if let Some((j, h)) = &unlist {
                        btns.push(RowBtn {
                            key: format!("llm:unlist:{}", t.name),
                            label: self.llm.label(j, "목록에서 빼기"),
                            enabled: edit_ok,
                            colors: tone(p, Tone::Stop),
                            hover: h.clone(),
                        });
                        jobs.push(j.clone());
                    }
                    if let Some(i) = row(ui, p, buttons, &format!("{} ×{} · {} MB", t.name, t.count, t.mb), Some((&sub, p.text_muted)), btns) {
                        job = Some(jobs[i].clone());
                    }
                }
            });
            ui.add_space(gap);

            // ---------------- 임시승인
            if st.on || !st.approved.is_empty() {
                section_title(ui, p, &format!("임시승인 — LLM 모드를 끌 때까지 안 꺼짐 ({})", st.approved.len()));
                ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });
                theme::card_frame(p, layout.compact_h).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if st.approved.is_empty() {
                        small(ui, "없음 — 미승인 목록에서 [임시승인]을 누르면 여기로 옵니다.", p.text_muted);
                    }
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for a in st.approved.iter() {
                        let mut sub = if a.running > 0 {
                            format!("실행 중 ×{} · {} MB", a.running, a.mb)
                        } else {
                            "지금 실행 안 함".to_string()
                        };
                        if !a.target && a.running > 0 {
                            sub.push_str(" · 지금은 목록에 안 걸림");
                        }
                        if let Some(r) = a.rule.as_deref().filter(|_| a.target) {
                            sub.push_str(&format!(" · {r}"));
                        }
                        let revoke = Job::Revoke(a.name.clone());
                        let pin = pin_job(&a.name);
                        let unlist = unlist_job(a.rule_list.as_deref(), a.rule_value.as_deref()).filter(|_| a.target);
                        let mut jobs = vec![revoke.clone(), pin.clone()];
                        let mut btns = vec![
                            RowBtn {
                                key: format!("llm:revoke:{}", a.name),
                                label: self.llm.label(&revoke, "승인 취소"),
                                enabled: act,
                                colors: tone(p, Tone::Caution),
                                hover: "다음 정리 때 다시 종료 대상이 됩니다".into(),
                            },
                            RowBtn {
                                key: format!("llm:pin:{}", a.name),
                                label: self.llm.label(&pin, "고정"),
                                enabled: edit_ok,
                                colors: tone(p, Tone::Main),
                                hover: PIN_HOVER.into(),
                            },
                        ];
                        if let Some((j, h)) = &unlist {
                            btns.push(RowBtn {
                                key: format!("llm:unlist:{}", a.name),
                                label: self.llm.label(j, "목록에서 빼기"),
                                enabled: edit_ok,
                                colors: tone(p, Tone::Stop),
                                hover: h.clone(),
                            });
                            jobs.push(j.clone());
                        }
                        let title = format!("{} · 승인 {}", a.name, short_time(&a.at));
                        if let Some(i) = row(ui, p, buttons, &title, Some((&sub, p.text_muted)), btns) {
                            job = Some(jobs[i].clone());
                        }
                    }
                });
                ui.add_space(gap);
            }

            // ---------------- 고정 승인 (user, 12-18)
            section_title(ui, p, &format!("고정 승인 — LLM 모드를 꺼도 안 꺼짐 ({})", st.pinned.len()));
            ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });
            theme::card_frame(p, layout.compact_h).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if st.pinned.is_empty() {
                    small(ui, "없음 — 미승인·임시승인 줄의 [고정]을 누르면 여기로 옵니다.", p.text_muted);
                }
                ui.spacing_mut().item_spacing.y = 0.0;
                for a in st.pinned.iter() {
                    let mut sub: Vec<String> = Vec::new();
                    if !a.note.is_empty() {
                        sub.push(a.note.clone());
                    }
                    sub.push(if a.running > 0 { format!("실행 중 ×{} · {} MB", a.running, a.mb) } else { "지금 실행 안 함".into() });
                    if let Some(r) = a.rule.as_deref().filter(|_| a.target) {
                        sub.push(format!("{r} 에 걸리지만 안 끔"));
                    }
                    let sub = sub.join(" · ");
                    let unpin = Job::Remove { list: ListKind::Pinned, value: a.name.clone() };
                    let btns = vec![RowBtn {
                        key: format!("llm:unpin:{}", a.name),
                        label: self.llm.label(&unpin, "고정 풀기"),
                        enabled: edit_ok,
                        colors: tone(p, Tone::Caution),
                        hover: "종료 목록에 걸리면 다음 정리 때 다시 꺼집니다".into(),
                    }];
                    if row(ui, p, buttons, &a.name, Some((&sub, p.text_muted)), btns).is_some() {
                        job = Some(unpin);
                    }
                }
            });
            ui.add_space(gap);
        }

        if self.llm.view == LlmView::Lists {
            // ---------------- 목록
            section_title(ui, p, "LLM 모드 목록");
            ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });
            let card = theme::card_frame(p, layout.compact_h).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                    for kind in ListKind::ALL {
                        let sel = self.llm.list == kind;
                        let label = format!("{} ({})", kind.label(), st.lists.get(kind).len());
                        let colors = if sel { (p.primary_bg, p.primary_fg, p.primary_bg) } else { (p.btn_bg, p.btn_fg, p.btn_border) };
                        if button(ui, p, buttons, || format!("llm:list:{}", kind.key()), &label, true, colors).clicked() && !sel {
                            self.llm.list = kind;
                            self.llm.input.clear();
                            self.llm.note.clear();
                            self.llm.filter.clear();
                        }
                    }
                });
                let kind = self.llm.list;
                small(ui, kind.help(), p.text_muted);
                if let Some(cp) = &st.config_path {
                    small_trunc(ui, &format!("파일: {cp}"), p.text_muted);
                }
                ui.add_space(4.0);

                // Add row: value · note · [추가]
                let mut add = false;
                let w = ui.available_width();
                ui.allocate_ui_with_layout(
                    egui::vec2(w, theme::Metrics::BTN_MIN_H),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        let can_add = edit_ok && !self.llm.input.trim().is_empty();
                        add = button(ui, p, buttons, || "llm:add".into(), "추가", can_add, tone(p, Tone::Main)).clicked();
                        let rest = ui.available_width();
                        let note_w = (rest * 0.38).clamp(60.0, 220.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.llm.note)
                                .hint_text("메모 (선택)")
                                .desired_width(note_w),
                        );
                        let val_w = (ui.available_width() - 4.0).max(60.0);
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut self.llm.input)
                                .hint_text(kind.hint())
                                .desired_width(val_w),
                        );
                        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && can_add {
                            add = true;
                        }
                    },
                );
                if add {
                    match precheck(&self.llm.input, &self.llm.note) {
                        Ok(()) => {
                            job = Some(Job::Add {
                                list: kind,
                                value: self.llm.input.trim().to_string(),
                                note: self.llm.note.trim().to_string(),
                            })
                        }
                        Err(e) => self.llm.result = Some((false, format!("[실패] {e}"))),
                    }
                }

                // Picker from what is running / installed now.
                let pick_label = if self.llm.pick_open { "고르기 닫기" } else { "지금 떠 있는 것에서 고르기" };
                if button(ui, p, buttons, || "llm:pick".into(), pick_label, true, (p.btn_bg, p.btn_fg, p.btn_border)).clicked() {
                    self.llm.pick_open = !self.llm.pick_open;
                }
                if self.llm.pick_open {
                    let fw = ui.available_width().min(320.0);
                    ui.add(egui::TextEdit::singleline(&mut self.llm.filter).hint_text("찾기").desired_width(fw));
                    let needle = self.llm.filter.trim().to_lowercase();
                    let picks: Vec<Pick> = candidates(&st, kind)
                        .into_iter()
                        .filter(|c| needle.is_empty() || c.label.to_lowercase().contains(&needle))
                        .collect();
                    let more = picks.len().saturating_sub(PICK_SHOWN);
                    if picks.is_empty() {
                        small(ui, "고를 것이 없습니다 (보호·서비스·이미 목록에 있는 것은 빠짐).", p.text_muted);
                    }
                    // No scroll box of its own: the page is the only scroll bar.
                    for c in picks.into_iter().take(PICK_SHOWN) {
                        let r = ui.add(
                            egui::Button::new(egui::RichText::new(&c.label).size(theme::Metrics::FONT_SMALL))
                                .frame(false)
                                .truncate(),
                        );
                        if r.on_hover_text(&c.label).clicked() {
                            self.llm.input = c.value;
                        }
                    }
                    if more > 0 {
                        small(ui, format!("… {more}개 더 — '찾기' 로 좁히세요"), p.text_muted);
                    }
                }
                ui.separator();

                // The list itself.
                let entries = st.lists.get(kind);
                if entries.is_empty() {
                    small(ui, "비어 있습니다.", p.text_muted);
                }
                // No scroll box of its own: the page is the only scroll bar (user, 12-18).
                ui.spacing_mut().item_spacing.y = 0.0;
                for e in entries.iter() {
                    let mut sub: Vec<String> = Vec::new();
                    if !e.note.is_empty() {
                        sub.push(e.note.clone());
                    }
                    if kind == ListKind::Services {
                        match st.services.iter().find(|s| s.name.eq_ignore_ascii_case(&e.value)) {
                            Some(s) => sub.push(format!("{} · {}", s.state, s.start)),
                            None => sub.push("이 PC 에 없음".into()),
                        }
                    }
                    let sub = sub.join(" · ");
                    let this = Job::Remove { list: kind, value: e.value.clone() };
                    let btns = vec![RowBtn {
                        key: format!("llm:remove:{}:{}", kind.key(), e.value),
                        label: self.llm.label(&this, "빼기"),
                        enabled: edit_ok,
                        colors: tone(p, Tone::Stop),
                        hover: String::new(),
                    }];
                    if row(ui, p, buttons, &e.value, (!sub.is_empty()).then_some((sub.as_str(), p.text_muted)), btns).is_some() {
                        job = Some(this);
                    }
                }
            });
            crate::push_metric_rect(buttons, "llm:box:list", card.response.rect);
        }

        if let Some(c) = self.llm.confirm.clone() {
            if c.still_valid(&st) && fresh {
                self.render_llm_confirm(ui.ctx(), c, &st, p, buttons);
            } else {
                self.llm.confirm = None;
                self.llm.result = Some((false, "[취소] 그 사이 상태가 바뀌어 확인 창을 닫았습니다 — 다시 보고 누르세요".into()));
            }
        }
        if let Some(j) = job {
            self.llm.send(j);
        }
    }

    fn render_llm_confirm(
        &mut self,
        ctx: &egui::Context,
        which: Confirm,
        st: &Status,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
    ) {
        let (title, body, verb, job) = match which {
            Confirm::On => (
                "LLM 모드 켜기",
                "전원 최고 성능 · 메모리 압축 끔 · 목록의 서비스 중지 · 허용 목록 밖 시작 프로그램 끔 · 미승인 앱 종료 · 해상도/배경 바꿈 · 10분마다 정리 예약.\n원격 접속 화면이 잠깐 흔들릴 수 있습니다.".to_string(),
                "켜기",
                Job::On,
            ),
            Confirm::Off => (
                "LLM 모드 끄기",
                "켤 때 바꾼 전원·서비스·시작 프로그램·화면을 원래대로 돌리고, 정리 예약과 임시승인을 지웁니다.".to_string(),
                "끄기",
                Job::Off,
            ),
            Confirm::OffForce { since, tried, failed } => (
                "LLM 모드 이대로 끄기",
                format!(
                    "지난 끄기가 되돌리지 못한 것 {}건을 그대로 두고 LLM 모드를 끝냅니다 (다시 되돌리지 않음):\n{}\n남은 것의 위치·원래 값은 C:\\ProgramData\\LLMMode\\off-leftover-*.json 에 남깁니다 — 직접 되돌릴 때 씁니다 (서비스는 services.msc 의 시작 유형). 기록을 못 남기면 끄지 않습니다. 임시승인은 지웁니다.",
                    failed.len(),
                    failed.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n")
                ),
                "이대로 끄기",
                Job::OffForce { since, tried },
            ),
            Confirm::Apply(since) => {
                let mut lines: Vec<String> = st.apply_needed.as_deref().unwrap_or(&[]).iter().map(|s| format!("- {s}")).collect();
                lines.push("- 정리 예약 다시 등록".into());
                (
                    "바뀐 설정 적용",
                    format!(
                        "켜진 채로 바뀐 목록만 적용합니다. 앱은 끄지 않고 전원·화면도 그대로입니다:\n{}\n바꾼 것은 기록돼 끌 때 되돌립니다.",
                        lines.join("\n")
                    ),
                    "적용",
                    Job::Apply(since),
                )
            }
        };
        let modal = egui::Modal::new(egui::Id::unique("llm_confirm")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(1.0, 420.0));
            ui.heading(title);
            ui.label(body);
            ui.horizontal(|ui| {
                let size = egui::vec2(56.0, theme::Metrics::BTN_MIN_H);
                let ok = ui.add(theme::styled_button(verb, theme::Metrics::FONT_SMALL, true, size, true, p.danger_bg, p.danger_fg, p.danger_bg, p));
                let cancel = ui.add(egui::Button::new("취소").min_size(size));
                crate::push_metric_rect(buttons, "llm:confirm", ok.rect);
                crate::push_metric_rect(buttons, "llm:cancel", cancel.rect);
                if cancel.clicked() {
                    ui.close();
                }
                ok.clicked()
            })
            .inner
        });
        if modal.should_close() {
            self.llm.confirm = None;
        } else if modal.inner {
            self.llm.confirm = None;
            self.llm.send(job);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const SAMPLE: &str = r#"{"ok":true,"config_error":null,"config_path":"C:\\gpu-mode-panel\\config\\llm-mode.json","on":true,"since":"2026-12-18T11:06:12","state_error":null,"elevated":true,"minutes":10,"task":{"exists":true,"state":"Ready","last_run":"2026-12-18 12:26:39","next_run":"2026-12-18 12:36:39","next_in_sec":372,"last_result":0},"last_reapply":"2026-12-18T12:26:40  \uc885\ub8cc: chrome(1662 MB)","pending":[{"name":"TabTip","count":1,"mb":88,"path":"C:\\Program Files\\Common Files\\microsoft shared\\ink\\TabTip.exe","rule":"\uc885\ub8cc\ud560 \uc571: TabTip","rule_list":"kill","rule_value":"TabTip"},{"name":"SearchHost","count":1,"mb":142,"path":null,"rule":"\uaebc \ub454 \uc2dc\uc791 \ud504\ub85c\uadf8\ub7a8 \ud3f4\ub354: C:\\Apps\\Search","rule_list":"startup","rule_value":"C:\\Apps\\Search"}],"approved":[{"name":"PhoneExperienceHost","at":"2026-12-18T12:30:00","running":1,"mb":166,"target":true,"rule":"\uc885\ub8cc\ud560 \uc571: Phone*","rule_list":"kill","rule_value":"Phone*"}],"pinned":[{"name":"KakaoTalk","note":"\uace0\uc815 12-18 20:00","running":1,"mb":120,"target":true,"rule":"\uc885\ub8cc\ud560 \uc571: KakaoTalk"}],"apply_needed":["\uc11c\ube44\uc2a4 DPS \uc911\uc9c0"],"lists":{"kill":[{"value":"chrome","note":""},{"value":"TabTip","note":"\ud130\uce58 \ud0a4\ubcf4\ub4dc"}],"kill_paths":[{"value":"*\\Google\\GoogleUpdater\\*","note":""}],"services":[{"value":"SysMain","note":"\ud504\ub9ac\ud398\uce58"},{"value":"NoSuch","note":""}],"startup_keep":[],"pinned":[{"value":"KakaoTalk","note":"\uace0\uc815 12-18 20:00"}]},"procs":[{"name":"ChatGPT","count":10,"mb":1120,"path":"C:\\Apps\\ChatGPT\\ChatGPT.exe","protected":false,"service":false,"target":false},{"name":"svchost","count":105,"mb":2000,"path":"C:\\WINDOWS\\system32\\svchost.exe","protected":true,"service":true,"target":false}],"services":[{"name":"SysMain","display":"SysMain","state":"Stopped","start":"Disabled"},{"name":"DPS","display":"Diagnostic Policy Service","state":"Running","start":"Auto"}],"startup":[{"name":"Discord","command":"Update.exe","enabled":false,"kept":false}],"sys":{"ram_total_gb":64.0,"ram_used_gb":16.6,"gpu":"Example GPU 16GB","gpu_util":0,"vram_used_mb":671,"vram_total_mb":16303,"power":"LLM Mode","mem_compression":false}}"#;

    #[test]
    fn status_json_reads_the_script_shape() {
        let s = parse_status(&format!("\u{feff}noise\n{SAMPLE}\n")).unwrap();
        assert!(s.on && s.elevated);
        let pending = s.pending.as_ref().unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].rule, "종료할 앱: TabTip");
        assert_eq!(s.approved[0].name, "PhoneExperienceHost");
        assert_eq!(s.pinned[0].name, "KakaoTalk");
        assert_eq!(s.lists.get(ListKind::Pinned)[0].value, "KakaoTalk");
        assert_eq!(pending[0].rule_list.as_deref(), Some("kill"));
        assert_eq!(s.lists.get(ListKind::Kill)[1].note, "터치 키보드");
        assert_eq!(s.task.next_in_sec, Some(372));
        assert_eq!(s.task.exists, Some(true));
        let unread = parse_status(&SAMPLE.replace(r#""task":{"exists":true"#, r#""task":{"exists":null,"error":"denied""#)).unwrap();
        assert_eq!(unread.task.exists, None);
        assert_eq!(s.sys.mem_compression, Some(false));
    }

    #[test]
    fn off_leftovers_are_read_and_the_force_dialog_tracks_them() {
        let s = parse_status(SAMPLE).unwrap();
        assert!(s.off_failed.is_empty() && s.off_tried.is_none());
        let j = SAMPLE.replace(
            r#""last_reapply":"#,
            r#""off_failed":["BadSvc → auto + 시작 — x"],"off_tried":"2026-12-20T19:30:05","last_reapply":"#,
        );
        let f = parse_status(&j).unwrap();
        assert_eq!(f.off_failed, vec!["BadSvc → auto + 시작 — x".to_string()]);
        assert_eq!(f.off_tried.as_deref(), Some("2026-12-20T19:30:05"));
        let since = f.since.clone().expect("sample has a 켠 시각");
        let c = Confirm::OffForce { since: since.clone(), tried: "2026-12-20T19:30:05".into(), failed: f.off_failed.clone() };
        assert!(c.still_valid(&f));
        // A retry put everything back, or the leftovers changed: the dialog closes unsent.
        assert!(!c.still_valid(&s));
        let mut off = f.clone();
        off.on = false;
        assert!(!c.still_valid(&off));
        // Same failure text but a later retry, or turned off and on again (review 2-1).
        let mut retried = f.clone();
        retried.off_tried = Some("2026-12-20T19:41:00".into());
        assert!(!c.still_valid(&retried));
        let mut again = f.clone();
        again.since = Some("2026-12-20T20:00:00".into());
        assert!(!c.still_valid(&again));
        let job = Job::OffForce { since: since.clone(), tried: "2026-12-20T19:30:05".into() };
        assert_eq!(job.verb(), "LLM 모드 이대로 끄기");
        assert_eq!(job.args(), ["Off", "-NoElevate", "-Force", "-Since", since.as_str(), "-Tried", "2026-12-20T19:30:05", "-Utf8"]);
    }

    #[test]
    fn bad_or_failed_status_is_an_error_not_empty() {
        assert!(parse_status("").is_err());
        assert!(parse_status("{not json").is_err());
        assert!(parse_status(r#"{"ok":false,"error":"x"}"#).unwrap_err().contains('x'));
        // A list where the script promised an array must not read as "nothing to close".
        assert!(parse_status(&SAMPLE.replace(r#""pending":["#, r#""pending":{"x":1},"y":["#)).is_err());
        // A good answer missing a field is broken, not empty.
        let missing = SAMPLE.replace(r#""pending":"#, r#""pending_gone":"#);
        assert!(parse_status(&missing).unwrap_err().contains("pending"));
        // Could not judge: no list, and the reason shown instead of "없음".
        let judged = SAMPLE
            .replace(r#""pending":["#, r#""pending":null,"pending_error":"서비스 목록 실패","old":["#)
            .replace(r#""apply_needed":["\uc11c\ube44\uc2a4 DPS \uc911\uc9c0"]"#, r#""apply_needed":null"#);
        let s = parse_status(&judged).unwrap();
        assert!(s.pending.is_none() && s.apply_needed.is_none());
        assert_eq!(s.pending_error.as_deref(), Some("서비스 목록 실패"));
        let no_reason = SAMPLE.replace(r#""pending":["#, r#""pending":null,"old":["#);
        assert!(parse_status(&no_reason).unwrap().pending_error.is_some());
    }

    #[test]
    fn job_arguments_never_raise_uac_and_carry_values_as_one_argument() {
        assert_eq!(Job::On.args(), ["On", "-NoElevate", "-Utf8"]);
        assert_eq!(Job::Apply("2026-12-18T11:06:12".into()).args(), ["Apply", "-NoElevate", "-Since", "2026-12-18T11:06:12", "-Utf8"]);
        assert_eq!(Job::Off.args(), ["Off", "-NoElevate", "-Utf8"]);
        let a = Job::Add { list: ListKind::KillPaths, value: r"*\Adobe Desktop\*".into(), note: " 메모 ".into() }.args();
        assert_eq!(a, ["ListAdd", "-List", "kill_paths", "-Value", r"*\Adobe Desktop\*", "-Note", "메모", "-Utf8"]);
        let a = Job::Add { list: ListKind::Kill, value: "Foo".into(), note: "  ".into() }.args();
        assert!(!a.contains(&"-Note".to_string()));
        assert_eq!(Job::Remove { list: ListKind::Services, value: "DPS".into() }.args()[2], "services");
    }

    #[test]
    fn precheck_refuses_what_powershell_would_misread() {
        assert!(precheck("chrome", "").is_ok());
        assert!(precheck("  ", "").is_err());
        assert!(precheck("-Mode", "").is_err());
        assert!(precheck("a\"b", "").is_err());
        assert!(precheck("ok", "-x").is_err());
        assert!(precheck("ok", "a\nb").is_err());
    }

    #[test]
    fn verdicts_and_exit_codes_settle_the_result() {
        assert_eq!(verdict("[완료] x"), Some(true));
        assert_eq!(verdict("  [실패] x"), Some(false));
        assert_eq!(verdict("FAIL: x"), Some(false));
        assert_eq!(verdict("완료."), Some(true));
        assert_eq!(verdict("  chrome (1개, 10 MB) 종료"), None);
        assert!(settle("v", Some((true, "[완료] a".into())), Some(true)).0);
        assert!(!settle("v", Some((true, "[완료] a".into())), Some(false)).0);
        assert!(!settle("v", None, None).0);
        assert!(settle("v", None, Some(true)).0);
    }

    #[test]
    fn pickers_leave_out_protected_services_and_listed_names() {
        let s = parse_status(SAMPLE).unwrap();
        let kill = candidates(&s, ListKind::Kill);
        assert_eq!(kill.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(), ["ChatGPT"]);
        let paths = candidates(&s, ListKind::KillPaths);
        assert_eq!(paths[0].value, r"C:\Apps\ChatGPT\*");
        let svcs = candidates(&s, ListKind::Services);
        assert_eq!(svcs.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(), ["DPS"]);
        // A service remote access leans on is never offered.
        let s = parse_status(&SAMPLE.replace(r#""start":"Auto"}"#, r#""start":"Auto","blocked":"TermService"}"#)).unwrap();
        assert!(candidates(&s, ListKind::Services).is_empty());
        assert_eq!(candidates(&s, ListKind::StartupKeep)[0].value, "Discord");
    }

    /// The ~10 s after 임시승인 (user, 12-18): the worker wakes the poller as the
    /// job ends, and the read it starts must count as fresh even though the
    /// window drains the end event a frame later.
    #[test]
    fn a_read_started_as_the_job_ends_is_fresh_and_the_clicked_button_says_so() {
        let (tx, rx) = channel();
        let mut ui = LlmUi::with(Arc::new(Mutex::new(Snap::default())), channel().0, rx, Arc::new(AtomicBool::new(false)), channel().0);
        let (jobs_tx, jobs_rx) = channel();
        ui.jobs = jobs_tx;
        let this = Job::Approve("TabTip".into());
        ui.send(this.clone());
        assert_eq!(jobs_rx.try_recv().ok(), Some(this.clone()));
        assert_eq!(ui.label(&this, "임시승인"), "처리 중…");
        assert_eq!(ui.label(&Job::Approve("chrome".into()), "임시승인"), "임시승인");
        // The worker: end stamped, then the poller woken (its read starts now).
        let end = Instant::now();
        tx.send(Event::Ended(end)).unwrap();
        tx.send(Event::Busy(None)).unwrap();
        let read = Instant::now();
        // The window drains a frame later.
        std::thread::sleep(Duration::from_millis(20));
        ui.drain(&mut |_| {});
        assert!(ui.busy.is_none());
        assert!(ui.fresh(&Snap { read_started: Some(read), ..Default::default() }), "the read after the job looked stale");
        assert!(!ui.fresh(&Snap { read_started: Some(end - Duration::from_millis(1)), ..Default::default() }));
    }

    #[test]
    fn confirm_closes_when_the_state_moved_and_old_reads_are_stale() {
        let s = parse_status(SAMPLE).unwrap();
        let since = s.since.clone().unwrap();
        assert!(Confirm::Apply(since.clone()).still_valid(&s));
        assert!(Confirm::Off.still_valid(&s) && !Confirm::On.still_valid(&s));
        let mut again = s.clone();
        again.since = Some("2026-12-18T12:00:00".into());
        assert!(!Confirm::Apply(since.clone()).still_valid(&again), "turned off and on again in between");
        let mut off = s.clone();
        off.on = false;
        assert!(!Confirm::Apply(since).still_valid(&off) && !Confirm::Off.still_valid(&off));

        let mut ui = LlmUi::detached();
        let t0 = Instant::now();
        let snap = Snap { status: Some(Arc::new(s)), read_started: Some(t0), ..Default::default() };
        assert!(ui.fresh(&snap));
        ui.job_end = Some(t0 + Duration::from_millis(5));
        assert!(!ui.fresh(&snap), "a read that began before the job ended");
        let later = Snap { read_started: Some(t0 + Duration::from_millis(10)), ..snap.clone() };
        assert!(ui.fresh(&later));
    }

    /// [목록에서 빼기] takes out exactly the rule that matched, says so when the rule
    /// is wider than this one program, and is not offered for a closed startup folder.
    #[test]
    fn unlist_takes_out_the_matching_rule_and_pin_is_a_pinned_add() {
        let (j, h) = unlist_job(Some("kill"), Some("TabTip")).unwrap();
        assert_eq!(j, Job::Remove { list: ListKind::Kill, value: "TabTip".into() });
        assert!(!h.contains("다른 프로그램"));
        let (j, h) = unlist_job(Some("kill"), Some("Phone*")).unwrap();
        assert_eq!(j, Job::Remove { list: ListKind::Kill, value: "Phone*".into() });
        assert!(h.contains("다른 프로그램"), "{h}");
        let (j, h) = unlist_job(Some("kill_paths"), Some(r"*\AhnLab\*")).unwrap();
        assert_eq!(j, Job::Remove { list: ListKind::KillPaths, value: r"*\AhnLab\*".into() });
        assert!(h.contains("다른 프로그램"));
        assert!(unlist_job(Some("startup"), Some(r"C:\Apps")).is_none());
        assert!(unlist_job(Some("kill"), None).is_none());
        assert!(unlist_job(None, Some("x")).is_none());
        assert_eq!(pin_job("KakaoTalk"), Job::Add { list: ListKind::Pinned, value: "KakaoTalk".into(), note: String::new() });
        assert_eq!(pin_job("KakaoTalk").args()[..5], ["ListAdd", "-List", "pinned", "-Value", "KakaoTalk"]);
        assert_eq!(pin_job("KakaoTalk").verb(), "KakaoTalk 고정");
        assert_eq!(Job::Remove { list: ListKind::Pinned, value: "KakaoTalk".into() }.verb(), "KakaoTalk 고정 풀기");
        // Old script, new window: a missing 'pinned' is a broken answer, not "nothing pinned".
        let v: serde_json::Value = serde_json::from_str(SAMPLE).unwrap();
        let mut o = v.as_object().unwrap().clone();
        o.remove("pinned");
        assert!(parse_status(&serde_json::Value::Object(o).to_string()).is_err());
    }

    #[test]
    fn countdown_and_short_time() {
        assert_eq!(countdown(372), "6:12 후");
        assert_eq!(countdown(-3), "곧");
        assert_eq!(short_time("2026-12-18T11:06:12"), "12-18 11:06");
        assert_eq!(short_time("?"), "?");
        assert_eq!(short_time("2026-12-18T11:06"), "12-18 11:06");
        assert_eq!("2026-12-18T13:46:38  종료: TabTip(76 MB)".replacen('T', " ", 1), "2026-12-18 13:46:38  종료: TabTip(76 MB)");
    }
}
