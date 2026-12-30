#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! gpu-mode-panel — GPU mode switcher for one machine running several local AI engines.
//!
//! Four modes, each a set of services. "Switch mode" and "toggle one app" are the
//! same operation: stop what is not wanted, start what is. Every operation runs on
//! a worker thread so the window never freezes during a 50-second model load.

mod llm;
mod model;
mod os;
mod procs;
mod resident;
mod theme;

use eframe::egui;
use model::{services, Mode};
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

// ---------------------------------------------------------------- state

#[cfg(test)]
mod status_tests;

#[derive(Clone, Default)]
struct Snapshot {
    /// An absent entry means unknown, never a confirmed stopped service.
    running: HashMap<&'static str, bool>,
    mode: Option<Mode>,
    berth: String,
    /// This process can reach berthd's socket (berth CLI works), if known.
    cli: Option<bool>,
    /// This process runs elevated, if known.
    elevated: Option<bool>,
    /// config\stack.json changed on disk after the window loaded it.
    config_changed: bool,
}

#[derive(Default, serde::Deserialize)]
struct ActionStatus {
    #[serde(default)]
    svc: HashMap<String, ServiceStatus>,
    // Absent, null or a wrong type must read as "not reported", never as false.
    #[serde(default, deserialize_with = "lenient_bool")]
    cli: Option<bool>,
    #[serde(default, deserialize_with = "lenient_bool")]
    elevated: Option<bool>,
}

fn lenient_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum LenientBool {
        Flag(bool),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Option::<LenientBool>::deserialize(deserializer)? {
        Some(LenientBool::Flag(flag)) => Some(flag),
        _ => None,
    })
}

#[derive(serde::Deserialize)]
struct ServiceStatus {
    // A wrong type here is still a parse error, so the whole reading stays unknown.
    up: Option<bool>,
    // The producer also returns ms, but latency does not determine liveness.
}

impl Snapshot {
    fn from_status_json(json: &str) -> Self {
        // PowerShell output may carry a BOM. Do not search log strings for JSON
        // fragments: malformed output or a wrong field type remains unknown.
        let status = serde_json::from_str::<ActionStatus>(
            json.trim().trim_start_matches('\u{feff}').trim(),
        )
        .unwrap_or_default();
        let running = services()
            .iter()
            .filter_map(|s| status.svc.get(s.id)?.up.map(|up| (s.id, up)))
            .collect();
        let mut snapshot = Self {
            running,
            cli: status.cli,
            elevated: status.elevated,
            ..Self::default()
        };
        snapshot.update_mode();
        snapshot
    }

    fn service_state(&self, id: &str) -> Option<bool> {
        self.running.get(id).copied()
    }

    fn states_known(&self) -> bool {
        services().iter().all(|s| self.service_state(s.id).is_some())
    }

    fn update_mode(&mut self) {
        self.mode = if self.states_known() {
            model::detect_mode(&|id| self.service_state(id) == Some(true))
        } else {
            None
        };
    }
}

enum Cmd {
    Start(&'static str),
    Stop(&'static str),
    ApplyMode(Mode),
    StopAll,
}

enum Msg {
    Log(String),
    Busy(bool),
    /// An individual start/stop just began, so its row can count up live.
    Begin { id: &'static str, verb: &'static str },
    /// ...and just finished, with how long it took.
    Took {
        id: &'static str,
        verb: &'static str,
        secs: f32,
    },
    /// A whole mode switch began (carries the mode's label, not `Mode`, so the
    /// message stays a plain value).
    ModeBegin(&'static str),
    /// ...and finished after this many seconds.
    ModeTook(&'static str, f32),
}

// ---------------------------------------------------------------- worker

/// The action script (`<root>\scripts\gui-action.ps1`) does all process work.
/// See README "Action script interface".
fn action_ps() -> String {
    os::under_root(r"scripts\gui-action.ps1")
}

fn gui_log() -> String {
    os::under_root(r"logs\gui.log")
}

/// A fresh operation id, in the same shape the script generates for itself:
/// ten lowercase hex characters. Low entropy is fine here — it only has to be
/// unique among the operations still recorded, and the script compares it as a
/// plain string.
fn new_op_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mixed = (nanos as u64) ^ ((std::process::id() as u64) << 32);
    format!("{:010x}", mixed & 0x00ff_ffff_ffff)
}

/// A wall-clock stamp for log run headers: local time as `YYYY-MM-DD HH:MM:SS`.
/// The crate has no date library, so this does the civil-date arithmetic itself
/// (Howard Hinnant's days-from-civil, run backwards). A wrong stamp would be worse
/// than none, so it is computed rather than faked from a counter.
fn chrono_stamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    // Korea is UTC+9 all year; the engines and the logs are local to this box.
    let t = secs + 9 * 3600;
    let days = t.div_euclid(86_400);
    let rem = t.rem_euclid(86_400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

fn logf(tx: &Sender<Msg>, s: impl Into<String>) {
    let s = s.into();
    // Mirror to a file. The window is the only other place this text exists, and
    // "the button did nothing" is impossible to diagnose from a screenshot.
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(gui_log())
    {
        use std::io::Write;
        let _ = writeln!(f, "{}", s);
    }
    let _ = tx.send(Msg::Log(s));
}

/// Run the action script (`scripts\gui-action.ps1`) and stream its output into the log.
///
/// The Rust side deliberately does not call `berth` or `taskkill` itself: those
/// are refused with WSAEACCES when this process runs at low integrity, while the
/// script can report the refusal and fall back. Keeping the process work in one
/// script also means the GUI and the command line cannot drift apart.
///
/// Output is read from `logs\gui-action.log`, not from the pipe: a pipe carries
/// the console codepage and the Korean arrived as mojibake.
fn run_action(args: &[&str], tx: &Sender<Msg>) -> bool {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};
    use std::process::Stdio;

    let log_path_buf = os::under_root(r"logs\gui-action.log");
    let log_path = log_path_buf.as_str();
    // Do NOT delete the log. It is the only record of what a button did, and
    // wiping it at the start of every click destroyed the evidence for the one
    // bug that mattered: a 최소->스튜디오->최소 report was overwritten by the
    // next click before it could be read, three times in a row. Append instead,
    // and mark each run's start offset so the tail below shows only this run.
    let mut start_pos: u64 = match std::fs::metadata(log_path) {
        Ok(m) => m.len(),
        Err(_) => 0,
    };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log_path) {
        use std::io::Write;
        let stamp = chrono_stamp();
        let _ = writeln!(f, "\u{feff}===== [GUI] {stamp} {} =====", args.join(" "));
        start_pos = f.metadata().map(|m| m.len()).unwrap_or(start_pos);
    }

    // Every start, stop and mode needs an operation id: the script records the
    // operation under it, and the gate finds that record by the same id before it
    // starts an engine. Without one the gate refuses with "기록에 없는 작업" and
    // nothing ever starts from the GUI. Read-only actions do not take one.
    let action = args.iter().position(|a| *a == "-Action").and_then(|i| args.get(i + 1)).copied();
    let needs_id = matches!(action, Some("start" | "stop" | "mode"));
    // The buttons are locked in this case already; this also covers `--do`.
    if needs_id && !model::can_act() {
        logf(tx, "  [실패] 설정 파일이 내장 사본이거나 창을 연 뒤 바뀌었습니다 — 창을 다시 여세요".to_string());
        return false;
    }
    let op_id = if needs_id { Some(new_op_id()) } else { None };
    let mut full: Vec<&str> = args.to_vec();
    if let Some(id) = op_id.as_deref() {
        full.push("-OperationId");
        full.push(id);
    }
    // The script refuses when the file on disk is not the one this window loaded.
    if let (true, Some(stamp)) = (needs_id, model::registry().stamp.as_deref()) {
        full.push("-ConfigStamp");
        full.push(stamp);
    }

    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &action_ps()])
        .args(&full)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(os::CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            logf(tx, format!("  [실패] 실행 오류: {e}"));
            return false;
        }
    };

    // Tail the file while the child runs, so a 6-minute model load still shows
    // progress instead of a frozen window. Start where this run's header ended, so
    // older runs left in the file are not replayed into the window.
    let mut pos: u64 = start_pos;
    loop {
        let done = matches!(child.try_wait(), Ok(Some(_)));
        if let Ok(f) = std::fs::File::open(log_path) {
            let mut r = BufReader::new(f);
            if r.seek(SeekFrom::Start(pos)).is_ok() {
                let mut buf = String::new();
                while r.read_line(&mut buf).unwrap_or(0) > 0 {
                    let clean = buf.trim_start_matches('\u{feff}').trim_end();
                    if !clean.trim().is_empty() {
                        logf(tx, clean.to_string());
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
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

fn start_service(id: &'static str, tx: &Sender<Msg>) {
    let name = model::service(id).map(|s| s.name).unwrap_or(id);
    logf(tx, format!(">> {name} 켜기"));
    run_action(&["-Action", "start", "-Target", id], tx);
}

fn stop_service(id: &'static str, tx: &Sender<Msg>) {
    let name = model::service(id).map(|s| s.name).unwrap_or(id);
    logf(tx, format!(">> {name} 끄기"));
    run_action(&["-Action", "stop", "-Target", id], tx);
}

fn apply_mode(mode: Mode, tx: &Sender<Msg>) {
    logf(tx, format!(">> {} 요청", mode.label()));
    run_action(&["-Action", "mode", "-Target", mode.id()], tx);
}

const STOP_ALL_DONE: &str = "=== 전체 정지 완료 ===";
const STOP_ALL_UNCONFIRMED: &str = "=== 전체 정지 완료되지 않음 ===";

fn stop_all_summary(ok: bool) -> &'static str {
    if ok {
        STOP_ALL_DONE
    } else {
        STOP_ALL_UNCONFIRMED
    }
}

fn stop_all(tx: &Sender<Msg>) {
    logf(tx, ">> 전체 정지 요청 (Berth 데몬은 유지)".to_string());
    let ok = run_action(&["-Action", "mode", "-Target", "minimal"], tx);
    logf(tx, stop_all_summary(ok).to_string());
}

fn worker(rx: Receiver<Cmd>, tx: Sender<Msg>) {
    while let Ok(cmd) = rx.recv() {
        let _ = tx.send(Msg::Busy(true));
        match cmd {
            Cmd::Start(id) => {
                let secs = run_timed(id, "시작", &tx, start_service);
                report(&tx, id, "시작", secs);
            }
            Cmd::Stop(id) => {
                let secs = run_timed(id, "종료", &tx, stop_service);
                report(&tx, id, "종료", secs);
            }
            Cmd::ApplyMode(m) => {
                let label = m.label();
                let _ = tx.send(Msg::ModeBegin(label));
                let t0 = std::time::Instant::now();
                apply_mode(m, &tx);
                let secs = t0.elapsed().as_secs_f32();
                let _ = tx.send(Msg::ModeTook(label, secs));
                logf(&tx, format!("== {} ==", mode_text(label, secs, false)));
            }
            Cmd::StopAll => {
                // 전체 정지 runs the minimal mode, so it is timed the same way.
                let label = "전체 정지";
                let _ = tx.send(Msg::ModeBegin(label));
                let t0 = std::time::Instant::now();
                stop_all(&tx);
                let secs = t0.elapsed().as_secs_f32();
                let _ = tx.send(Msg::ModeTook(label, secs));
                logf(&tx, format!("== {} ==", mode_text(label, secs, false)));
            }
        }
        let _ = tx.send(Msg::Busy(false));
    }
}

/// Run one individual start/stop, telling the UI when it began and how long it
/// took; returns the duration so the caller can also log it.
///
/// The duration is measured around the whole action script because that is what
/// the user actually waits for, and the script only exits once the service is
/// really up (it polls the port itself). Timing just the port check here would
/// report a fraction of the real wait.
fn run_timed(
    id: &'static str,
    verb: &'static str,
    tx: &Sender<Msg>,
    f: fn(&'static str, &Sender<Msg>),
) -> f32 {
    let _ = tx.send(Msg::Begin { id, verb });
    let t0 = std::time::Instant::now();
    f(id, tx);
    let secs = t0.elapsed().as_secs_f32();
    let _ = tx.send(Msg::Took { id, verb, secs });
    secs
}

/// The one-line record of a measured start/stop. Pure, so it is tested directly.
fn timing_line(name: &str, verb: &str, secs: f32) -> String {
    format!("== {name} {verb} {secs:.1}초 ==")
}

/// The mode-switch timing text, e.g. `스튜디오 모드 전환 중 8.4초` / `스튜디오 모드 전환 45.2초`.
///
/// 전체 정지 is a mode switch internally (it runs the minimal mode) but it is not
/// a "전환", so it gets its own wording instead of reading as 전체 정지 전환.
fn mode_text(label: &str, secs: f32, running: bool) -> String {
    let action = if label == "전체 정지" {
        label.to_string()
    } else {
        format!("{label} 전환")
    };
    if running {
        format!("{action} 중 {secs:.1}초")
    } else {
        format!("{action} {secs:.1}초")
    }
}

/// Read the action script's own progress line, e.g.
/// `--- stop workshop --- (operation 18e6cef898b840f4)`.
///
/// A mode switch is ONE script run covering several services, so the GUI cannot
/// time them by wrapping each call. These lines are the only signal for which
/// service it is working on right now, and the script already prints them.
/// Sub-steps such as `--- gate comfyui ---` are deliberately not matched: their
/// first word is not start/stop, so they never restart the counter.
fn progress_of(line: &str) -> Option<(&'static str, &'static str)> {
    let rest = line.trim().strip_prefix("--- ")?;
    // Everything before the closing " ---" is "<verb> <service>".
    let head = &rest[..rest.find(" ---")?];
    let mut parts = head.split_whitespace();
    let verb = match parts.next()? {
        "start" => "시작",
        "stop" => "종료",
        _ => return None,
    };
    let key = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    // Only a service the table knows about may start a counter; a stray line
    // must never invent a row.
    services().iter().find(|s| s.id == key).map(|s| (s.id, verb))
}

/// Put the measurement in the UI log as well. Kept out of `run_timed` so a unit
/// test can exercise the timing without writing fake durations into the real log,
/// which doubles as the evidence for these fixes.
fn report(tx: &Sender<Msg>, id: &'static str, verb: &'static str, secs: f32) {
    let name = model::service(id).map(|s| s.name).unwrap_or(id);
    logf(tx, timing_line(name, verb, secs));
}

fn poller(snap: Arc<Mutex<Snapshot>>) {
    loop {
        // Ask the action script, so the GUI and the command line agree on what
        // "running" means (it knows berthd lives on a socket, not a port).
        let (ok, json) = os::run_capture(
            "powershell.exe",
            &[
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                &action_ps(),
                "-Action",
                "status",
            ],
        );

        let mut snapshot = if ok {
            Snapshot::from_status_json(&json)
        } else {
            // Keep the existing port fallback when the script itself failed.
            // It cannot determine berthd or privilege state: leave those unknown.
            let mut fallback = Snapshot::default();
            for s in services() {
                if let Some(port) = s.port {
                    fallback.running.insert(s.id, os::port_open(port));
                }
            }
            fallback.update_mode();
            fallback
        };
        if snapshot.service_state("berthd") == Some(true) {
            snapshot.berth = os::berth_status_text();
        }
        snapshot.config_changed = model::config_changed();

        if let Ok(mut g) = snap.lock() {
            *g = snapshot;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

// ---------------------------------------------------------------- app

/// Section title of the `tab: "local"` resident items at the bottom of 로컬 AI 모델.
const NPU_SECTION_TITLE: &str = "NPU 상주 서버 (8585 · VRAM 0 · GPU 모드 무관)";

/// The pages under the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    /// GPU 모드 · 엔진 (모드 카드, 개별 앱, LLM API).
    Local,
    /// 상시 서비스 (config `resident[]`: gateway, board, notes, scheduled tasks …).
    Web,
    /// LLM 모드 · 미승인/임시승인 · 목록 (`llm.rs`).
    Res,
}

impl Tab {
    const ALL: [Tab; 3] = [Tab::Local, Tab::Web, Tab::Res];

    fn label(self) -> &'static str {
        match self {
            Tab::Local => "로컬 AI 모델",
            Tab::Web => "시스템 웹",
            Tab::Res => "컴퓨터 자원 관리",
        }
    }

    fn metric_id(self) -> &'static str {
        match self {
            Tab::Local => "tab:local",
            Tab::Web => "tab:web",
            Tab::Res => "tab:res",
        }
    }
}

struct App {
    snap: Arc<Mutex<Snapshot>>,
    tx_cmd: Sender<Cmd>,
    rx_msg: Receiver<Msg>,
    resident_items: &'static [resident::Resident],
    resident_snap: Arc<Mutex<resident::Snap>>,
    resident_jobs: Sender<resident::Job>,
    resident_events: Receiver<resident::Event>,
    /// The resident job running now: (id, verb, when it began, the start's cancel
    /// token — `None` for stop/restart, and once a cancel has been sent).
    resident_busy: Option<(&'static str, &'static str, std::time::Instant, Option<String>)>,
    confirm_stop: Option<&'static str>,
    /// "정리 후 켜기" asked for this item.
    confirm_restart: Option<&'static str>,
    /// The last job's verdict per item, shown in its own row: (ok, line).
    resident_result: HashMap<&'static str, (bool, String)>,
    /// The page under the header: local AI engines, the always-on web services,
    /// or 컴퓨터 자원 관리 (LLM 모드).
    tab: Tab,
    /// 컴퓨터 자원 관리 page: its own poller and worker.
    llm: llm::LlmUi,
    procs: procs::ProcsUi,
    log: Vec<String>,
    log_open: bool,
    log_filter: LogFilter,
    theme: theme::ThemeMode,
    busy: bool,
    /// The config is the built-in copy or changed on disk: no start/stop/mode.
    locked: bool,
    show_berth: bool,
    /// How long the last individual start/stop took, per service: (verb, secs).
    took: HashMap<&'static str, (&'static str, f32)>,
    /// The individual operation running right now: (service, verb, when it began).
    /// `Instant` is Copy, so reading this never holds a borrow of `self`.
    op_now: Option<(&'static str, &'static str, std::time::Instant)>,
    /// The mode switch running right now: (label, when it began).
    mode_now: Option<(&'static str, std::time::Instant)>,
    /// How long the last mode switch took: (label, seconds).
    mode_took: Option<(&'static str, f32)>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        let initial_theme = theme::ThemeMode::Light;
        theme::apply_visuals(&cc.egui_ctx, initial_theme);

        let (tx_cmd, rx_cmd) = channel();
        let (tx_msg, rx_msg) = channel();
        std::thread::spawn(move || worker(rx_cmd, tx_msg));

        let snap = Arc::new(Mutex::new(Snapshot::default()));
        let snap2 = snap.clone();
        std::thread::spawn(move || poller(snap2));
        let (resident_snap, resident_jobs, resident_events) = resident::spawn();

        Self {
            snap,
            tx_cmd,
            rx_msg,
            resident_items: resident::items(),
            resident_snap,
            resident_jobs,
            resident_events,
            resident_busy: None,
            confirm_stop: None,
            confirm_restart: None,
            resident_result: HashMap::new(),
            tab: Tab::Local,
            llm: llm::LlmUi::spawn(),
            procs: procs::ProcsUi::spawn(),
            log: vec!["준비됨. 모드를 고르거나 앱을 개별로 켜고 끄세요.".into()],
            log_open: true,
            log_filter: LogFilter::All,
            theme: initial_theme,
            busy: false,
            locked: false,
            show_berth: false,
            took: HashMap::new(),
            op_now: None,
            mode_now: None,
            mode_took: None,
        }
    }

    fn send(&self, c: Cmd) {
        let _ = self.tx_cmd.send(c);
    }

    fn push_log(&mut self, line: String) {
        self.log.push(line);
        if self.log.len() > 600 {
            self.log.drain(0..200);
        }
    }

    fn drain_resident_events(&mut self) {
        while let Ok(event) = self.resident_events.try_recv() {
            match event {
                resident::Event::Log(line) => self.push_log(line),
                resident::Event::Busy(job) => {
                    // The worker does not know the token: keep the one this window
                    // made for the same job (or None after a cancel was sent).
                    let token = self
                        .resident_busy
                        .take()
                        .and_then(|(id, verb, _, tok)| job.filter(|j| *j == (id, verb)).and(tok));
                    self.resident_busy =
                        job.map(|(id, verb)| (id, verb, std::time::Instant::now(), token));
                }
                resident::Event::Result(id, ok, line) => {
                    self.resident_result.insert(id, (ok, line));
                }
            }
        }
    }

    fn send_resident_job(&mut self, job: resident::Job) {
        if self.locked || self.resident_busy.is_some() {
            return;
        }
        let (id, verb) = (job.id(), job.verb());
        // Every start gets its own cancel token (P1-5): a cancel file of an older
        // run can never stop this one, and this one's file is never deleted first.
        let job = match job {
            resident::Job::Start(id, None) => resident::Job::Start(id, Some(resident::new_cancel_token())),
            other => other,
        };
        let token = job.cancel_token().map(str::to_string);
        if self.resident_jobs.send(job).is_ok() {
            // The row shows this job's outcome once it ends, not the last one's.
            self.resident_result.remove(id);
            // Close the gap between a click and the worker's first Busy event.
            self.resident_busy = Some((id, verb, std::time::Instant::now(), token));
        } else {
            self.push_log(format!(
                "  [실패] 상시 서비스 {id} {verb} 요청을 보낼 수 없습니다."
            ));
        }
    }

    /// Start/stop/mode buttons are enabled only when nothing runs and the
    /// config the window loaded is still the one on disk.
    fn can_act(&self) -> bool {
        !self.busy && !self.locked
    }

    fn update_config_lock(
        &mut self,
        engine_error: Option<&str>,
        resident_error: Option<&str>,
        changed: bool,
    ) -> Option<String> {
        self.locked = engine_error.is_some() || resident_error.is_some() || changed;
        if engine_error.is_some() || resident_error.is_some() {
            let reasons = engine_error
                .into_iter()
                .chain(resident_error)
                .collect::<Vec<_>>()
                .join("\n");
            Some(format!(
                "설정 파일 오류 — 켜기·끄기·모드 버튼을 잠갔습니다. 파일을 고친 뒤 이 창을 닫고 다시 여세요.\n{reasons}"
            ))
        } else if changed {
            Some("설정 파일(config\\stack.json)이 이 창을 연 뒤에 바뀌었습니다 — 켜기·끄기·모드 버튼을 잠갔습니다. 창을 닫고 다시 여세요.".into())
        } else {
            None
        }
    }
}

/// The line under a resident row that says why it is stuck, if any.
fn resident_hint(
    snap: &resident::Snap,
    id: &str,
    p: &theme::Palette,
) -> Option<(String, egui::Color32)> {
    let detail = snap.detail(id);
    match snap.state(id) {
        resident::State::Partial => {
            let block = snap.block(id);
            Some(if block.is_empty() {
                (
                    format!("일부만 떠 있음 ({detail}) — '정리 후 켜기'나 끄기로 남은 것을 정리할 수 있습니다"),
                    p.warn_fg,
                )
            } else {
                (format!("정리 불가: {block} ({detail})"), p.error_fg)
            })
        }
        resident::State::Conflict if !detail.is_empty() => Some((format!("포트 충돌: {detail}"), p.error_fg)),
        resident::State::Unknown if !detail.is_empty() => Some((format!("확인 불가: {detail}"), p.text_muted)),
        _ => None,
    }
}

fn install_fonts(ctx: &egui::Context) {
    // egui's bundled fonts have no Hangul glyphs. Without this the whole UI
    // renders as blank boxes.
    let mut fonts = egui::FontDefinitions::default();
    for path in [
        r"C:\Windows\Fonts\malgun.ttf",
        r"C:\Windows\Fonts\malgunsl.ttf",
        r"C:\Windows\Fonts\gulim.ttc",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("korean".to_owned(), egui::FontData::from_owned(bytes).into());
            for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                if let Some(list) = fonts.families.get_mut(&fam) {
                    list.insert(0, "korean".to_owned());
                }
            }
            break;
        }
    }
    ctx.set_fonts(fonts);
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        while let Ok(m) = self.rx_msg.try_recv() {
            match m {
                Msg::Log(s) => {
                    // During a mode switch one script handles several services in
                    // turn. Its own "--- start X ---" / "--- stop X ---" lines are
                    // the only signal for which one is running now, so they drive
                    // the per-row counters exactly like the individual buttons do.
                    if let Some((id, verb)) = progress_of(&s) {
                        let same = matches!(
                            self.op_now,
                            Some((pid, pverb, _)) if pid == id && pverb == verb
                        );
                        if !same {
                            if let Some((pid, pverb, t0)) = self.op_now {
                                self.took
                                    .insert(pid, (pverb, t0.elapsed().as_secs_f32()));
                            }
                            self.op_now = Some((id, verb, std::time::Instant::now()));
                        }
                    }
                    self.push_log(s);
                }
                Msg::Busy(b) => {
                    self.busy = b;
                    // Safety net: a run that ends without its Took being handled
                    // must not leave a counter ticking forever. Whatever was still
                    // being timed gets its elapsed time kept rather than dropped,
                    // so the last service of a mode switch is not left blank.
                    if !b {
                        if let Some((pid, pverb, t0)) = self.op_now.take() {
                            self.took
                                .insert(pid, (pverb, t0.elapsed().as_secs_f32()));
                        }
                        self.mode_now = None;
                    }
                }
                Msg::Begin { id, verb } => {
                    self.op_now = Some((id, verb, std::time::Instant::now()));
                }
                Msg::Took { id, verb, secs } => {
                    self.took.insert(id, (verb, secs));
                    self.op_now = None;
                }
                Msg::ModeBegin(label) => {
                    self.mode_now = Some((label, std::time::Instant::now()));
                }
                Msg::ModeTook(label, secs) => {
                    self.mode_took = Some((label, secs));
                    self.mode_now = None;
                }
            }
        }
        // Tick faster while anything is being timed, so a counter reads as live
        // rather than jumping in 0.4s steps.
        self.drain_resident_events();
        let mut llm_lines = Vec::new();
        self.llm.drain(&mut |l| llm_lines.push(l));
        for l in llm_lines {
            self.push_log(l);
        }
        // The LLM page reads its state only while it is on screen; the process list
        // only while its view is (its 2-second look must not run behind other pages).
        let procs_view = self.llm.view == llm::LlmView::Procs;
        self.llm.set_active(self.tab == Tab::Res && !procs_view);
        self.procs.set_active(self.tab == Tab::Res && procs_view);
        let tick = if self.op_now.is_some()
            || self.mode_now.is_some()
            || self.resident_busy.is_some()
            || self.llm.busy.is_some()
        {
            100
        } else {
            400
        };
        ui.ctx().request_repaint_after(Duration::from_millis(tick));

        let snap = self.snap.lock().map(|g| g.clone()).unwrap_or_default();
        let _ = self.render_panels(ui, &snap);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogKind {
    Error,
    Done,
    Info,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogFilter {
    All,
    Error,
    Done,
    Info,
}

impl LogFilter {
    const ALL: [LogFilter; 4] = [
        LogFilter::All,
        LogFilter::Error,
        LogFilter::Done,
        LogFilter::Info,
    ];

    fn label(self) -> &'static str {
        match self {
            LogFilter::All => "전체",
            LogFilter::Error => "오류",
            LogFilter::Done => "완료",
            LogFilter::Info => "안내",
        }
    }

    fn metric_id(self) -> &'static str {
        match self {
            LogFilter::All => "log_filter:전체",
            LogFilter::Error => "log_filter:오류",
            LogFilter::Done => "log_filter:완료",
            LogFilter::Info => "log_filter:안내",
        }
    }

    fn matches(self, kind: LogKind) -> bool {
        match self {
            LogFilter::All => true,
            LogFilter::Error => kind == LogKind::Error,
            LogFilter::Done => kind == LogKind::Done,
            LogFilter::Info => kind == LogKind::Info,
        }
    }
}

/// Pure classifier for one log line (based on the action script and GUI log formats).
fn classify_log_line(line: &str) -> LogKind {
    let t = line.trim();
    if t == STOP_ALL_DONE {
        return LogKind::Done;
    }
    if t == STOP_ALL_UNCONFIRMED {
        return LogKind::Error;
    }
    // User-initiated stop cancel (printed by the action script) is informational, not an error.
    if t == "종료: 중지 요청으로 취소됨" {
        return LogKind::Info;
    }
    if t.contains("[실패]")
        || t.starts_with("FAIL:")
        || t.starts_with("! ")
        || t.starts_with("경고:")
        || t.contains("[경고]")
        || t.contains("[주의]")
        || t.contains("[거부]")
        || t.contains("[취소]")
        || t.contains("[cancellation-unconfirmed]")
        || t.contains("(cancellation-unconfirmed)")
        || t.starts_with("종료:")
        || t.contains("berth 데몬에 연결할 수 없음")
        || t.contains("준비되지 않음")
        || t.contains("정지 완료로 단정하지 않습니다")
        || t.starts_with("unknown mode:")
        || t.contains("gate: GATE_OP missing")
        || t.contains("작업 기록 실패:")
        || t.contains("남은 엔진 프로세스")
    {
        LogKind::Error
    } else if t.starts_with("OK ")
        || t == "OK"
        || (t.starts_with("=== ") && t.ends_with(" 준비 완료 ==="))
    {
        // Only lines emitted strictly on verified success paths in the action script
        // (`OK <name> 준비됨/정지됨` at :1175/:1181/:1190/:1316/:1471, and `=== <mode> 준비 완료 ===` at :1847).
        LogKind::Done
    } else if t.starts_with("===")
        || (t.starts_with("== ") && t.ends_with(" =="))
        || t.starts_with(">>")
        || t.starts_with("---")
        || t.starts_with("준비됨.")
        || t.contains("UAC 창이 뜨면")
    {
        LogKind::Info
    } else {
        LogKind::Other
    }
}

/// Filter log lines for display only; never mutates the underlying log buffer.
#[cfg(test)]
fn filter_log_lines<'a>(lines: &'a [String], filter: LogFilter) -> Vec<&'a str> {
    lines
        .iter()
        .map(String::as_str)
        .filter(|line| filter.matches(classify_log_line(line)))
        .collect()
}

/// Pure row planner for compact button grids: guarantees every row fits within
/// `avail_w` regardless of how many modes are defined in `config\stack.json`.
#[derive(Clone, Debug, PartialEq)]
struct ModeGridPlan {
    cols: usize,
    btn_w: f32,
    rows: Vec<usize>,
}

fn plan_button_grid(
    count: usize,
    avail_w: f32,
    min_btn_w: f32,
    max_btn_w: f32,
    gap: f32,
) -> ModeGridPlan {
    let count = count.max(1);
    let safe_w = avail_w.max(1.0);
    let max_cols = ((safe_w + gap) / (min_btn_w + gap)).floor().max(1.0) as usize;
    let cols = max_cols.min(count).max(1);
    let raw_w = ((safe_w - gap * (cols.saturating_sub(1) as f32)) / cols as f32).floor();
    let btn_w = raw_w.min(max_btn_w).max(1.0);
    let mut rows = Vec::new();
    let mut rem = count;
    while rem > 0 {
        let take = rem.min(cols);
        rows.push(take);
        rem -= take;
    }
    ModeGridPlan { cols, btn_w, rows }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeCardLayout {
    /// Wide & tall (PC): 2 button+description pairs per row.
    Pairs2Col,
    /// Medium/narrow & tall: 1 button+description pair per row.
    Pairs1Col,
    /// Short screen (e.g. phone RDP landscape 640×360, 850×380, 480×320, 360×300):
    /// dynamic wrapped button grid (`plan_button_grid`) for any mode count.
    ButtonGrid,
}

#[derive(Clone, Copy, Debug)]
struct LayoutSpec {
    compact_h: bool,
    wide_svc_grid: bool,
    show_title_sub: bool,
    show_berth_badge: bool,
    full_berth_badge: bool,
    wrap_header: bool,
    wrap_log_bar: bool,
    show_log_preview: bool,
    short_log_folder_lbl: bool,
    mode_card: ModeCardLayout,
    log_default_h: f32,
    log_max_h: f32,
}

impl LayoutSpec {
    const COMPACT_H_MAX: f32 = 560.0;
    const WIDE_GRID_MIN_W: f32 = 800.0;
    const PAIRS_2COL_MIN_W: f32 = 740.0;

    fn for_viewport(win_w: f32, win_h: f32) -> Self {
        let compact_h = win_h < Self::COMPACT_H_MAX;
        let mode_card = if compact_h {
            ModeCardLayout::ButtonGrid
        } else if win_w >= Self::PAIRS_2COL_MIN_W {
            ModeCardLayout::Pairs2Col
        } else {
            ModeCardLayout::Pairs1Col
        };
        let log_default_h = if compact_h {
            (win_h * 0.24).clamp(72.0, 130.0)
        } else {
            (win_h * 0.25).clamp(120.0, 205.0)
        };
        let log_max_h = if compact_h {
            (win_h * 0.32).max(76.0)
        } else {
            (win_h * 0.60).max(205.0)
        };
        Self {
            compact_h,
            wide_svc_grid: win_w >= Self::WIDE_GRID_MIN_W,
            show_title_sub: win_w >= 540.0,
            show_berth_badge: win_w >= 620.0,
            full_berth_badge: win_w >= 920.0,
            wrap_header: win_w < 500.0,
            wrap_log_bar: win_w < 580.0,
            show_log_preview: win_w >= 680.0,
            short_log_folder_lbl: win_w < 680.0,
            mode_card,
            log_default_h,
            log_max_h,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BerthBadgeTone {
    Info,
    Warn,
    Neutral,
}

/// Pure Berth badge classification: `svc.berthd.up` and `cli` both come from
/// `Test-BerthCli`, so `false` means "cannot connect" (never assert "stopped").
fn berth_badge_info(
    berthd_up: Option<bool>,
    cli: Option<bool>,
    elevated: Option<bool>,
) -> (BerthBadgeTone, &'static str, &'static str) {
    if cli == Some(true) && berthd_up == Some(true) {
        (BerthBadgeTone::Info, "Berth 연결됨", "Berth 연결됨")
    } else if cli == Some(false) || berthd_up == Some(false) {
        if elevated == Some(true) {
            (
                BerthBadgeTone::Neutral,
                "Berth 연결 안 됨",
                "Berth 연결 안 됨 — 꺼져 있거나 응답 없음",
            )
        } else {
            (
                BerthBadgeTone::Warn,
                "Berth 연결 안 됨",
                "Berth 연결 안 됨 — 권한 때문에 실행 여부 확인 불가",
            )
        }
    } else {
        (BerthBadgeTone::Neutral, "Berth 확인 중", "Berth 확인 중")
    }
}

fn show_berth_warning_banner(snap: &Snapshot) -> bool {
    snap.cli == Some(false) && snap.elevated != Some(true)
}

fn service_status_label(service_id: &str, on: Option<bool>) -> &'static str {
    match on {
        Some(true) => "● 실행 중",
        Some(false) if service_id == "berthd" => "○ 연결 안 됨",
        Some(false) => "○ 꺼짐",
        None => "? 확인 불가",
    }
}

#[cfg_attr(not(test), allow(dead_code))]
struct PanelMetrics {
    head: egui::Rect,
    log: egui::Rect,
    central: egui::Rect,
    buttons: Vec<(String, egui::Rect)>,
    aux_buttons: Vec<(String, egui::Rect)>,
    overlaps: Vec<String>,
}

#[cfg(test)]
fn push_metric_rect(list: &mut Vec<(String, egui::Rect)>, name: &'static str, rect: egui::Rect) {
    list.push((name.into(), rect));
}

#[cfg(not(test))]
#[inline]
fn push_metric_rect(_list: &mut Vec<(String, egui::Rect)>, _name: &'static str, _rect: egui::Rect) {}

#[cfg(test)]
fn push_metric_rect_with(
    list: &mut Vec<(String, egui::Rect)>,
    name: impl FnOnce() -> String,
    rect: egui::Rect,
) {
    list.push((name(), rect));
}

#[cfg(not(test))]
#[inline]
fn push_metric_rect_with(
    _list: &mut Vec<(String, egui::Rect)>,
    _name: impl FnOnce() -> String,
    _rect: egui::Rect,
) {
}

#[cfg(test)]
fn push_metric_overlap(list: &mut Vec<String>, msg: impl FnOnce() -> String) {
    list.push(msg());
}

#[cfg(not(test))]
#[inline]
fn push_metric_overlap(_list: &mut Vec<String>, _msg: impl FnOnce() -> String) {}

/// View-only item passed to the mode card renderer so both production
/// (`Mode::all()`) and multi-mode long-label layout tests exercise identical code.
struct ModeItem<'a> {
    id: &'a str,
    label: &'a str,
    short: &'a str,
    desc: &'a str,
    active: bool,
}

/// View-only item passed to the service card renderer so both production
/// (`services()`) and long-name stress tests exercise identical code.
struct ServiceItem<'a> {
    id: &'a str,
    name: &'a str,
    note: &'a str,
    warn: Option<&'a str>,
    port: Option<u16>,
    on: Option<bool>,
}

impl App {
    fn render_status_pill(&self, ui: &mut egui::Ui, snap: &Snapshot, p: &theme::Palette) {
        if self.busy {
            let text = match self.mode_now {
                Some((label, t0)) => mode_text(label, t0.elapsed().as_secs_f32(), true),
                None => "작업 중".to_string(),
            };
            theme::pill_frame(p.warn_bg).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    // Static symbol (no `ui.spinner()` continuous repaint); elapsed seconds
                    // update via the existing 100ms timer in `ui()`.
                    ui.label(
                        egui::RichText::new("◐")
                            .size(theme::Metrics::FONT_SMALL)
                            .color(p.warn_fg)
                            .strong(),
                    );
                    ui.label(
                        egui::RichText::new(text)
                            .size(theme::Metrics::FONT_SMALL)
                            .color(p.warn_fg)
                            .strong(),
                    );
                });
            });
        } else {
            let (bg, fg, text) = match snap.mode {
                Some(m) => (p.success_bg, p.success_fg, format!("● {}", m.label())),
                None if snap.states_known() => {
                    (p.neutral_bg, p.neutral_fg, "○ 사용자 조합".to_string())
                }
                None => (p.warn_bg, p.warn_fg, "? 상태 확인 불가".to_string()),
            };
            theme::pill_frame(bg).show(ui, |ui| {
                ui.label(
                    egui::RichText::new(text)
                        .size(theme::Metrics::FONT_SMALL)
                        .color(fg)
                        .strong(),
                );
            });
        }
    }

    fn render_berth_badge(
        ui: &mut egui::Ui,
        snap: &Snapshot,
        full_text: bool,
        p: &theme::Palette,
    ) {
        let (tone, short, full) =
            berth_badge_info(snap.service_state("berthd"), snap.cli, snap.elevated);
        let (bg, fg) = match tone {
            BerthBadgeTone::Info => (p.info_bg, p.info_fg),
            BerthBadgeTone::Warn => (p.warn_bg, p.warn_fg),
            BerthBadgeTone::Neutral => (p.neutral_bg, p.neutral_fg),
        };
        let shown = if full_text { full } else { short };
        theme::pill_frame(bg).show(ui, |ui| {
            let resp = ui.label(
                egui::RichText::new(shown)
                    .size(theme::Metrics::FONT_SMALL)
                    .color(fg)
                    .strong(),
            );
            if shown != full {
                resp.on_hover_text(full);
            }
        });
    }

    fn render_theme_toggle(
        &mut self,
        ui: &mut egui::Ui,
        p: &theme::Palette,
        aux_buttons: &mut Vec<(String, egui::Rect)>,
    ) {
        let btn = theme::styled_button(
            self.theme.label(),
            theme::Metrics::FONT_SMALL,
            false,
            egui::vec2(48.0, 24.0),
            true,
            p.btn_bg,
            p.btn_fg,
            p.btn_border,
            p,
        );
        let resp = ui.add(btn).on_hover_text("라이트 / 다크 테마 전환");
        push_metric_rect(aux_buttons, "theme_toggle", resp.rect);
        if resp.clicked() {
            self.theme = self.theme.toggled();
            theme::apply_visuals(ui.ctx(), self.theme);
        }
    }

    fn mode_button_item(
        ui: &mut egui::Ui,
        enabled: bool,
        item: &ModeItem<'_>,
        size: egui::Vec2,
        font_size: f32,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
    ) -> bool {
        let use_short = size.x < 112.0;
        let base = if use_short { item.short } else { item.label };
        let label = if item.active {
            format!("● {base}")
        } else {
            base.to_string()
        };
        let (fill, fg, border) = if item.active {
            (p.primary_bg, p.primary_fg, p.primary_bg)
        } else {
            (p.btn_bg, p.btn_fg, p.btn_border)
        };
        let btn = theme::styled_button_ext(
            &label,
            font_size,
            true,
            size,
            enabled,
            item.active,
            true,
            fill,
            fg,
            border,
            p,
        );
        let tip = if use_short || item.label.chars().count() > 8 {
            format!("{} — {}", item.label, item.desc)
        } else {
            item.desc.to_string()
        };
        let resp = ui
            .add_enabled_ui(enabled, |ui| ui.add_sized(size, btn))
            .inner
            .on_hover_text(&tip)
            .on_disabled_hover_text(&tip);
        push_metric_rect_with(buttons, || format!("mode:{}", item.id), resp.rect);
        resp.clicked()
    }

    fn stop_all_button_item(
        ui: &mut egui::Ui,
        enabled: bool,
        size: egui::Vec2,
        font_size: f32,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
    ) -> bool {
        let btn = theme::styled_button_ext(
            "전체 정지",
            font_size,
            true,
            size,
            enabled,
            false,
            true,
            p.danger_bg,
            p.danger_fg,
            p.danger_bg,
            p,
        );
        let tip = "Berth 데몬만 남기고 모든 엔진을 정지합니다";
        let resp = ui
            .add_enabled_ui(enabled, |ui| ui.add_sized(size, btn))
            .inner
            .on_hover_text(tip)
            .on_disabled_hover_text(tip);
        push_metric_rect(buttons, "stop_all", resp.rect);
        resp.clicked()
    }

    fn toggle_berth_detail(&mut self) {
        if !self.log_open {
            self.log_open = true;
            self.show_berth = true;
            self.log_filter = LogFilter::All;
        } else if !self.show_berth {
            self.show_berth = true;
            self.log_filter = LogFilter::All;
        } else {
            self.show_berth = false;
        }
    }

    fn render_log_bar(
        &mut self,
        ui: &mut egui::Ui,
        layout: LayoutSpec,
        p: &theme::Palette,
        aux_buttons: &mut Vec<(String, egui::Rect)>,
        overlaps: &mut Vec<String>,
    ) {
        let btn_h = if layout.compact_h { 26.0 } else { 24.0 };
        let bar_btn = |ui: &mut egui::Ui,
                       id: &'static str,
                       text: &str,
                       active: bool,
                       aux: &mut Vec<(String, egui::Rect)>|
         -> egui::Response {
            let (bg, fg, border) = if active {
                (p.info_bg, p.info_fg, p.primary_bg)
            } else {
                (p.btn_bg, p.btn_fg, p.btn_border)
            };
            let resp = ui.add(theme::styled_button(
                text,
                theme::Metrics::FONT_SMALL,
                active,
                egui::vec2(0.0, btn_h),
                true,
                bg,
                fg,
                border,
                p,
            ));
            push_metric_rect(aux, id, resp.rect);
            resp
        };

        let render_left = |app: &mut App, ui: &mut egui::Ui, aux: &mut Vec<(String, egui::Rect)>| {
            let toggle_txt = if app.log_open { "▼ 접기" } else { "▲ 펼치기" };
            if bar_btn(ui, "log_toggle", toggle_txt, false, aux).clicked() {
                app.log_open = !app.log_open;
            }
            let title = if app.log_open {
                "작업 기록".to_string()
            } else {
                format!("작업 기록 ({})", app.log.len())
            };
            ui.label(
                egui::RichText::new(title)
                    .size(theme::Metrics::FONT_BODY)
                    .color(p.text)
                    .strong(),
            );
            for f in LogFilter::ALL {
                if bar_btn(ui, f.metric_id(), f.label(), app.log_filter == f, aux).clicked() {
                    app.log_filter = f;
                    if !app.log_open {
                        app.log_open = true;
                    }
                }
            }
        };

        let render_right = |app: &mut App,
                            ui: &mut egui::Ui,
                            reverse: bool,
                            aux: &mut Vec<(String, egui::Rect)>| {
            let folder_lbl = if layout.short_log_folder_lbl {
                "로그 폴더"
            } else {
                "로그 폴더 열기"
            };
            let order: [u8; 3] = if reverse { [2, 1, 0] } else { [0, 1, 2] };
            for item in order {
                match item {
                    0 => {
                        if bar_btn(ui, "log_folder", folder_lbl, false, aux).clicked() {
                            let _ = std::process::Command::new("explorer")
                                .arg(os::logs())
                                .spawn();
                        }
                    }
                    1 => {
                        if bar_btn(ui, "berth_detail", "Berth 상세", app.show_berth && app.log_open, aux)
                            .clicked()
                        {
                            app.toggle_berth_detail();
                        }
                    }
                    _ => {
                        if bar_btn(ui, "log_clear", "지우기", false, aux).clicked() {
                            app.log.clear();
                        }
                    }
                }
            }
        };

        if layout.wrap_log_bar {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                render_left(self, ui, aux_buttons);
                render_right(self, ui, false, aux_buttons);
            });
        } else {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                render_left(self, ui, aux_buttons);
                let left_end = ui.min_rect().max.x;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    render_right(self, ui, true, aux_buttons);
                    let right_start = ui.min_rect().min.x;
                    if left_end > right_start + 0.5 {
                        push_metric_overlap(
                            overlaps,
                            || format!(
                                "logbar controls overlap left_end={left_end:.1} right_start={right_start:.1}"
                            ),
                        );
                    }
                    if !self.log_open && layout.show_log_preview {
                        if let Some(last) = self.log.last() {
                            let preview_w =
                                (right_start - left_end - 12.0).max(0.0).min(ui.available_width());
                            if preview_w >= 32.0 {
                                let clean = last.trim();
                                let prev_resp = ui.allocate_ui_with_layout(
                                    egui::vec2(preview_w, btn_h),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(clean)
                                                    .size(theme::Metrics::FONT_SMALL)
                                                    .color(p.text_muted),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(clean)
                                    },
                                );
                                let preview_end = prev_resp.inner.rect.max.x;
                                if preview_end > right_start + 0.5 {
                                    push_metric_overlap(
                                        overlaps,
                                        || format!(
                                            "logbar preview overlap preview_end={preview_end:.1} right_start={right_start:.1}"
                                        ),
                                    );
                                }
                            }
                        }
                    }
                });
            });
        }
    }

    fn render_port(
        ui: &mut egui::Ui,
        port: Option<u16>,
        on: Option<bool>,
        open_fail: &mut Option<String>,
        p: &theme::Palette,
    ) {
        match port {
            Some(port_num) => {
                let url = format!("http://127.0.0.1:{port_num}");
                if on == Some(true) {
                    let link = ui
                        .add(
                            egui::Label::new(
                                egui::RichText::new(port_num.to_string())
                                    .monospace()
                                    .color(p.link)
                                    .underline(),
                            )
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_text(format!("{url} 열기"))
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if link.clicked() && !crate::os::open_url(&url) {
                        *open_fail = Some(format!("{url} 열기 실패"));
                    }
                } else {
                    ui.label(
                        egui::RichText::new(port_num.to_string())
                            .monospace()
                            .color(p.text_muted),
                    )
                    .on_hover_text("실행 중일 때 누르면 브라우저에서 열립니다");
                }
            }
            None => {
                ui.label(egui::RichText::new("—").color(p.text_muted));
            }
        }
    }

    fn render_status(ui: &mut egui::Ui, service_id: &str, on: Option<bool>, p: &theme::Palette) {
        let lbl = service_status_label(service_id, on);
        match on {
            Some(true) => {
                ui.label(egui::RichText::new(lbl).color(p.success_fg).strong());
            }
            Some(false) => {
                ui.label(egui::RichText::new(lbl).color(p.text_muted));
            }
            None => {
                ui.label(egui::RichText::new(lbl).color(p.warn_fg).strong());
            }
        }
    }

    fn service_timing(
        &self,
        id: &str,
        on: Option<bool>,
        p: &theme::Palette,
    ) -> Option<(String, egui::Color32)> {
        let live = self.op_now.filter(|(sid, _, _)| *sid == id);
        if let Some((_, verb, t0)) = live {
            Some((
                format!("{verb} 중 {:.1}초", t0.elapsed().as_secs_f32()),
                p.timing_live,
            ))
        } else if let Some((verb, secs)) = self.took.get(id).copied() {
            let good = match verb {
                "시작" => on == Some(true),
                "종료" => on == Some(false),
                _ => false,
            };
            if good {
                Some((format!("{verb} {secs:.1}초"), p.timing_ok))
            } else {
                Some((format!("{verb} 실패 ({secs:.1}초)"), p.timing_fail))
            }
        } else {
            None
        }
    }

    fn render_service_buttons_item(
        ui: &mut egui::Ui,
        can_act: bool,
        s: &ServiceItem<'_>,
        min_size: egui::Vec2,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
        reverse: bool,
    ) -> Option<bool> {
        let start_en = can_act && s.on == Some(false);
        let stop_en = can_act && s.on == Some(true);
        let start_btn = theme::styled_button(
            "켜기",
            theme::Metrics::FONT_SMALL,
            true,
            min_size,
            start_en,
            p.info_bg,
            p.info_fg,
            p.primary_bg,
            p,
        );
        let stop_btn = theme::styled_button(
            "끄기",
            theme::Metrics::FONT_SMALL,
            true,
            min_size,
            stop_en,
            p.error_bg,
            p.error_fg,
            p.danger_bg,
            p,
        );
        let mut clicked = None;
        if reverse {
            // right_to_left: 끄기 first so visual order stays [켜기] [끄기]
            let r_stop = ui.add_enabled(stop_en, stop_btn);
            push_metric_rect_with(buttons, || format!("stop:{}", s.id), r_stop.rect);
            if r_stop.clicked() {
                clicked = Some(false);
            }
            let r_start = ui.add_enabled(start_en, start_btn);
            push_metric_rect_with(buttons, || format!("start:{}", s.id), r_start.rect);
            if r_start.clicked() {
                clicked = Some(true);
            }
        } else {
            let r_start = ui.add_enabled(start_en, start_btn);
            push_metric_rect_with(buttons, || format!("start:{}", s.id), r_start.rect);
            if r_start.clicked() {
                clicked = Some(true);
            }
            let r_stop = ui.add_enabled(stop_en, stop_btn);
            push_metric_rect_with(buttons, || format!("stop:{}", s.id), r_stop.rect);
            if r_stop.clicked() {
                clicked = Some(false);
            }
        }
        clicked
    }

    /// Render the mode card for an arbitrary slice of `ModeItem`s.
    /// Returns `Some(Some(idx))` when mode `idx` is clicked, `Some(None)` when `전체 정지` is clicked.
    fn render_mode_card_items(
        ui: &mut egui::Ui,
        enabled: bool,
        modes: &[ModeItem<'_>],
        layout: LayoutSpec,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
    ) -> Option<Option<usize>> {
        let mut action: Option<Option<usize>> = None;
        ui.label(
            egui::RichText::new("모드 전환")
                .size(theme::Metrics::FONT_SECTION)
                .color(p.text)
                .strong(),
        );
        ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });

        theme::card_frame(p, layout.compact_h).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let avail = ui.available_width();

            match layout.mode_card {
                ModeCardLayout::Pairs2Col => {
                    let gap = 14.0;
                    let col_w = ((avail - gap) / 2.0).floor().max(220.0);
                    let btn_w = 132.0_f32.min(col_w * 0.44);
                    let total = modes.len() + 1;
                    let mut idx = 0;
                    while idx < total {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for col in 0..2 {
                                let i = idx + col;
                                if i >= total {
                                    break;
                                }
                                ui.allocate_ui_with_layout(
                                    egui::vec2(col_w, theme::Metrics::MODE_BTN_H),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        if i < modes.len() {
                                            let m = &modes[i];
                                            if Self::mode_button_item(
                                                ui,
                                                enabled,
                                                m,
                                                egui::vec2(btn_w, theme::Metrics::MODE_BTN_H),
                                                theme::Metrics::FONT_BODY,
                                                p,
                                                buttons,
                                            ) {
                                                action = Some(Some(i));
                                            }
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(m.desc)
                                                        .size(theme::Metrics::FONT_SMALL)
                                                        .color(p.text_muted),
                                                )
                                                .wrap(),
                                            );
                                        } else {
                                            if Self::stop_all_button_item(
                                                ui,
                                                enabled,
                                                egui::vec2(btn_w, theme::Metrics::MODE_BTN_H),
                                                theme::Metrics::FONT_BODY,
                                                p,
                                                buttons,
                                            ) {
                                                action = Some(None);
                                            }
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(
                                                        "Berth 데몬만 남기고 모든 엔진 종료",
                                                    )
                                                    .size(theme::Metrics::FONT_SMALL)
                                                    .color(p.text_muted),
                                                )
                                                .wrap(),
                                            );
                                        }
                                    },
                                );
                            }
                        });
                        idx += 2;
                        if idx < total {
                            ui.add_space(5.0);
                        }
                    }
                }
                ModeCardLayout::Pairs1Col => {
                    let btn_w = 124.0_f32.min((avail * 0.42).floor().max(96.0));
                    for (i, m) in modes.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if Self::mode_button_item(
                                ui,
                                enabled,
                                m,
                                egui::vec2(btn_w, theme::Metrics::MODE_BTN_H),
                                theme::Metrics::FONT_BODY,
                                p,
                                buttons,
                            ) {
                                action = Some(Some(i));
                            }
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(m.desc)
                                        .size(theme::Metrics::FONT_SMALL)
                                        .color(p.text_muted),
                                )
                                .wrap(),
                            );
                        });
                        ui.add_space(4.0);
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if Self::stop_all_button_item(
                            ui,
                            enabled,
                            egui::vec2(btn_w, theme::Metrics::MODE_BTN_H),
                            theme::Metrics::FONT_BODY,
                            p,
                            buttons,
                        ) {
                            action = Some(None);
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("Berth 데몬만 남기고 모든 엔진 종료")
                                    .size(theme::Metrics::FONT_SMALL)
                                    .color(p.text_muted),
                            )
                            .wrap(),
                        );
                    });
                }
                ModeCardLayout::ButtonGrid => {
                    let gap = if avail < 420.0 { 4.0 } else { 6.0 };
                    let min_w = if avail < 420.0 { 96.0 } else { 104.0 };
                    let total = modes.len() + 1;
                    let plan = plan_button_grid(total, avail, min_w, 150.0, gap);
                    let font_sz = if plan.btn_w < 112.0 { 12.0 } else { 13.0 };
                    let mut cursor = 0usize;
                    for (row_idx, &row_len) in plan.rows.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for offset in 0..row_len {
                                let i = cursor + offset;
                                if i < modes.len() {
                                    let m = &modes[i];
                                    if Self::mode_button_item(
                                        ui,
                                        enabled,
                                        m,
                                        egui::vec2(plan.btn_w, theme::Metrics::MODE_BTN_H_COMPACT),
                                        font_sz,
                                        p,
                                        buttons,
                                    ) {
                                        action = Some(Some(i));
                                    }
                                } else if Self::stop_all_button_item(
                                    ui,
                                    enabled,
                                    egui::vec2(plan.btn_w, theme::Metrics::MODE_BTN_H_COMPACT),
                                    font_sz,
                                    p,
                                    buttons,
                                ) {
                                    action = Some(None);
                                }
                            }
                        });
                        cursor += row_len;
                        if row_idx + 1 < plan.rows.len() {
                            ui.add_space(4.0);
                        }
                    }
                }
            }
        });
        action
    }

    fn render_resident_card(
        &mut self,
        ui: &mut egui::Ui,
        layout: LayoutSpec,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
        placement: resident::TabPlacement,
    ) {
        let all = self.resident_items;
        if resident::items_in(all, placement).next().is_none() {
            return;
        }
        let snap = self
            .resident_snap
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let title = match placement {
            resident::TabPlacement::Web => "상시 서비스",
            resident::TabPlacement::Local => NPU_SECTION_TITLE,
        };
        ui.label(
            egui::RichText::new(title)
                .size(theme::Metrics::FONT_SECTION)
                .color(p.text)
                .strong(),
        );
        ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });
        theme::card_frame(p, layout.compact_h).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (i, item) in resident::items_in(all, placement).enumerate() {
                if i > 0 {
                    ui.separator();
                }
                let state = snap.state(item.id);
                let busy = self
                    .resident_busy
                    .as_ref()
                    .map(|(id, verb, began, _)| (*id, *verb, *began));
                let result = self.resident_result.get(item.id).cloned();
                let mut history_rect = None;
                let info = |ui: &mut egui::Ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new(item.name).color(p.text).strong());
                        if item.id == "board" {
                            if let Some(port) = item.ports.first() {
                                let usage = format!("http://127.0.0.1:{port}/usage");
                                let response = ui.add_enabled(state == resident::State::On,
                                    egui::Button::new("AI 사용 기록 ↗").min_size(egui::vec2(0., theme::Metrics::BTN_MIN_H)))
                                    .on_hover_text("로컬 모델 · CLI 사용량과 한도 이력 (board 실행 필요)");
                                history_rect = Some(response.rect);
                                if response.clicked() {
                                    crate::os::open_url(&usage);
                                }
                            }
                        }
                        use resident::State::*;
                        let (bg, fg) = match state {
                            On => (p.success_bg, p.success_fg),
                            Starting | Partial => (p.warn_bg, p.warn_fg),
                            Conflict => (p.error_bg, p.error_fg),
                            Off | Unknown => (p.neutral_bg, p.neutral_fg),
                        };
                        let pill = theme::pill_frame(bg).show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(state.label())
                                    .size(theme::Metrics::FONT_TINY)
                                    .color(fg)
                                    .strong(),
                            );
                        });
                        let detail = snap.detail(item.id);
                        if !detail.is_empty() {
                            pill.response.on_hover_text(detail);
                        }
                        if let Some((_, verb, began)) = busy.filter(|(id, _, _)| *id == item.id) {
                            let label = match verb {
                                "켜기" => "켜는 중",
                                "끄기" => "끄는 중",
                                _ => "정리 후 켜는 중",
                            };
                            ui.label(
                                egui::RichText::new(format!(
                                    "{label} {:.1}초",
                                    began.elapsed().as_secs_f32()
                                ))
                                .color(p.timing_live),
                            );
                        }
                    });
                    if !item.note.is_empty() {
                        ui.label(
                            egui::RichText::new(item.note)
                                .size(theme::Metrics::FONT_SMALL)
                                .color(p.text_muted),
                        );
                    }
                    // Why a row is stuck, in the row itself: a half-up item
                    // said nothing and both buttons looked dead.
                    if let Some((text, color)) = resident_hint(&snap, item.id, p) {
                        ui.label(
                            egui::RichText::new(text)
                                .size(theme::Metrics::FONT_SMALL)
                                .color(color),
                        );
                    }
                    if let Some((ok, line)) = result.filter(|_| busy.is_none_or(|(id, _, _)| id != item.id)) {
                        ui.label(
                            egui::RichText::new(line)
                                .size(theme::Metrics::FONT_SMALL)
                                .color(if ok { p.success_fg } else { p.error_fg }),
                        );
                    }
                };
                if ui.available_width() >= 520.0 {
                    ui.columns(2, |cols| {
                        info(&mut cols[0]);
                        self.render_resident_buttons(&mut cols[1], item, state, &snap, p, buttons);
                    });
                } else {
                    info(ui);
                    self.render_resident_buttons(ui, item, state, &snap, p, buttons);
                }
                if let Some(rect) = history_rect {
                    push_metric_rect_with(buttons, || "resident:board:history".to_string(), rect);
                }
            }
        });
        // The dialog shows on the page of the item it asks about.
        if let Some(item) = self
            .confirm_stop
            .and_then(|id| resident::items_in(all, placement).find(|item| item.id == id))
        {
            self.render_resident_confirmation(ui.ctx(), item, &snap, p, buttons, false);
        } else if let Some(item) = self
            .confirm_restart
            .and_then(|id| resident::items_in(all, placement).find(|item| item.id == id))
        {
            self.render_resident_confirmation(ui.ctx(), item, &snap, p, buttons, true);
        }
        ui.add_space(if layout.compact_h { 6.0 } else { 10.0 });
    }

    fn render_resident_buttons(
        &mut self,
        ui: &mut egui::Ui,
        item: &resident::Resident,
        state: resident::State,
        snap: &resident::Snap,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
    ) {
        let can_act = !self.locked
            && self.resident_busy.is_none()
            && self.confirm_stop.is_none()
            && self.confirm_restart.is_none();
        let block = snap.block(item.id).to_string();
        ui.horizontal(|ui| {
            // `key` names the button for the layout tests; it stays the same when the
            // label changes ("켜기" → "정리 후 켜기").
            let mut button = |key: &str, label: &str, enabled, bg, fg, border| {
                let btn = theme::styled_button(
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
                let resp = ui.add_enabled(enabled, btn);
                push_metric_rect_with(
                    buttons,
                    || format!("resident:{}:{key}", item.id),
                    resp.rect,
                );
                resp
            };
            // Only a server can be half up; a task item never gets "정리 후 켜기".
            let partial = state == resident::State::Partial && item.kind == resident::Kind::Process;
            if partial {
                // Half up: starting alone would refuse; offer to clear what is left
                // first — unless the script already said it could not (block).
                let enabled = can_act && block.is_empty();
                let mut resp = button("켜기", "정리 후 켜기", enabled, p.info_bg, p.info_fg, p.primary_bg);
                if !block.is_empty() {
                    resp = resp.on_disabled_hover_text(format!("정리 불가: {block}"));
                }
                if resp.clicked() {
                    self.confirm_restart = Some(item.id);
                }
            } else {
                let start =
                    can_act && !matches!(state, resident::State::On | resident::State::Starting);
                if button("켜기", "켜기", start, p.info_bg, p.info_fg, p.primary_bg).clicked() {
                    self.send_resident_job(resident::Job::Start(item.id, None));
                }
            }
            // A port held by another program is never stopped (the script refuses
            // too), so the button is off in that state. A half-up item the script
            // cannot clear keeps the button: pressing it shows why in the row.
            let stop = can_act
                && !matches!(state, resident::State::Off | resident::State::Conflict);
            let mut resp = button("끄기", "끄기", stop, p.error_bg, p.error_fg, p.danger_bg);
            if state == resident::State::Conflict {
                resp = resp.on_disabled_hover_text("다른 프로그램이 포트를 씀 — 끄지 않습니다");
            }
            // Every stop asks once more (an entry without
            // confirm_stop must not stop on one click); confirm_stop adds the warning.
            if resp.clicked() {
                self.confirm_stop = Some(item.id);
            }
            if button("로그", "로그", !self.locked, p.btn_bg, p.btn_fg, p.btn_border).clicked() {
                if let Err(err) = resident::open_log(item) {
                    self.push_log(err);
                }
            }
            // While this item's start runs: "취소" writes this run's cancel file
            // straight away (the worker is busy with the start itself).
            let token = match &self.resident_busy {
                Some((id, "켜기", _, Some(tok))) if *id == item.id => Some(tok.clone()),
                _ => None,
            };
            if let Some(tok) = token {
                let resp = button("취소", "취소", true, p.warn_bg, p.warn_fg, p.btn_border)
                    .on_hover_text("켜는 중인 것을 멈추고 이번에 띄운 것만 정리합니다");
                if resp.clicked() {
                    self.cancel_resident_start(item.id, &tok);
                }
            }
        });
    }

    /// Send the cancel for the running start of `id` (its own token only).
    fn cancel_resident_start(&mut self, id: &'static str, token: &str) {
        match resident::request_cancel(id, token) {
            Ok(_) => {
                // One cancel per run: the button goes away until the next start.
                if let Some(busy) = self.resident_busy.as_mut().filter(|b| b.0 == id) {
                    busy.3 = None;
                }
                self.push_log(format!("  [취소 요청] 상시 서비스 {id} 켜기 — 정리 후 끝납니다"));
            }
            Err(err) => self.push_log(format!("  [실패] {err}")),
        }
    }

    /// Ask once more before a stop, or before "정리 후 켜기" (`restart`).
    fn render_resident_confirmation(
        &mut self,
        ctx: &egui::Context,
        item: &resident::Resident,
        snap: &resident::Snap,
        p: &theme::Palette,
        buttons: &mut Vec<(String, egui::Rect)>,
        restart: bool,
    ) {
        // Re-checked while the dialog is open: a port taken over by another
        // program meanwhile turns the button off (the script would refuse too).
        let state = snap.state(item.id);
        let enabled = !self.locked
            && self.resident_busy.is_none()
            && if restart {
                state == resident::State::Partial && snap.block(item.id).is_empty()
            } else {
                !matches!(state, resident::State::Off | resident::State::Conflict)
            };
        let (title, verb, ok_key, cancel_key, modal_id) = if restart {
            ("정리 후 켜기", "정리 후 켜기", "confirm_restart", "cancel_restart", "resident_confirm_restart")
        } else {
            ("끄기", "끄기", "confirm_stop", "cancel_stop", "resident_confirm_stop")
        };
        let modal = egui::Modal::new(egui::Id::unique(modal_id)).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(1.0, 360.0));
            ui.heading(format!("{} {title}", item.name));
            if restart {
                let detail = snap.detail(item.id);
                ui.label(format!(
                    "일부만 떠 있습니다 ({detail}).\n남은 것을 끈 뒤 다시 켭니다."
                ));
            }
            match item.confirm_stop {
                Some(warn) => ui.label(warn),
                None if !restart => ui.label(format!("{} 을(를) 끕니다.", item.name)),
                None => ui.label(""),
            };
            ui.horizontal(|ui| {
                let size = egui::vec2(56.0, theme::Metrics::BTN_MIN_H);
                let confirm = ui.add_enabled(
                    enabled,
                    theme::styled_button(
                        verb,
                        theme::Metrics::FONT_SMALL,
                        true,
                        size,
                        enabled,
                        p.danger_bg,
                        p.danger_fg,
                        p.danger_bg,
                        p,
                    ),
                );
                let cancel = ui.add(egui::Button::new("취소").min_size(size));
                push_metric_rect(buttons, ok_key, confirm.rect);
                push_metric_rect(buttons, cancel_key, cancel.rect);
                if cancel.clicked() {
                    ui.close();
                }
                confirm.clicked()
            })
            .inner
        });
        if modal.should_close() {
            self.confirm_stop = None;
            self.confirm_restart = None;
        } else if modal.inner {
            self.confirm_stop = None;
            self.confirm_restart = None;
            self.send_resident_job(if restart {
                resident::Job::Restart(item.id)
            } else {
                resident::Job::Stop(item.id)
            });
        }
    }

    fn render_api_card(ui: &mut egui::Ui, layout: LayoutSpec, p: &theme::Palette, open_fail: &mut Option<String>) {
        let apis = &model::registry().apis;
        ui.label(
            egui::RichText::new("LLM API")
                .size(theme::Metrics::FONT_SECTION)
                .color(p.text)
                .strong(),
        );
        ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });

        theme::card_frame(p, layout.compact_h).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if apis.is_empty() {
                ui.label(
                    egui::RichText::new(
                        "등록된 API 없음 — README 를 참고해 config\\stack.json 의 apis 에 추가할 수 있습니다.",
                    )
                    .size(theme::Metrics::FONT_SMALL)
                    .color(p.text_muted),
                );
            } else {
                for (idx, a) in apis.iter().enumerate() {
                    if idx > 0 {
                        ui.add_space(4.0);
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new(a.name).color(p.text).strong());
                        if !a.note.is_empty() {
                            ui.label(
                                egui::RichText::new(a.note)
                                    .size(theme::Metrics::FONT_SMALL)
                                    .color(p.text_muted),
                            );
                        }
                        let link = ui
                            .add(
                                egui::Label::new(
                                    egui::RichText::new(a.base_url)
                                        .monospace()
                                        .size(theme::Metrics::FONT_SMALL)
                                        .color(p.link)
                                        .underline(),
                                )
                                .sense(egui::Sense::click()),
                            )
                            .on_hover_text(format!("{} 열기", a.base_url))
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if link.clicked() && !crate::os::open_url(a.base_url) {
                            *open_fail = Some(format!("{} 열기 실패", a.base_url));
                        }
                        if let Some(env_name) = a.key_env {
                            // Only check presence — never read, display, or log the secret value.
                            let has_key = std::env::var_os(env_name)
                                .map(|v| !v.is_empty())
                                .unwrap_or(false);
                            let (bg, fg, lbl) = if has_key {
                                (p.success_bg, p.success_fg, "키 있음")
                            } else {
                                (p.neutral_bg, p.neutral_fg, "키 없음")
                            };
                            theme::pill_frame(bg).show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(lbl)
                                        .size(theme::Metrics::FONT_TINY)
                                        .color(fg)
                                        .strong(),
                                )
                                .on_hover_text(format!("환경 변수: {env_name}"));
                            });
                        }
                    });
                }
            }
        });
    }

    fn render_panels(&mut self, ui: &mut egui::Ui, snap: &Snapshot) -> PanelMetrics {
        let modes_all = Mode::all();
        let mode_items: Vec<ModeItem<'static>> = modes_all
            .iter()
            .map(|&m| ModeItem {
                id: m.id(),
                label: m.label(),
                short: m.short(),
                desc: m.desc(),
                active: snap.mode == Some(m),
            })
            .collect();
        let svcs_all = services();
        let svc_items: Vec<ServiceItem<'static>> = svcs_all
            .iter()
            .map(|s| ServiceItem {
                id: s.id,
                name: s.name,
                note: s.note,
                warn: s.warn,
                port: s.port,
                on: snap.service_state(s.id),
            })
            .collect();
        let (metrics, mode_click, svc_click) =
            self.render_panels_with(ui, snap, &mode_items, &svc_items);
        if let Some(choice) = mode_click {
            match choice {
                Some(idx) => {
                    let m = modes_all[idx];
                    self.log.push(format!(">> {} 요청", m.label()));
                    self.send(Cmd::ApplyMode(m));
                }
                None => {
                    self.log.push(">> 전체 정지 요청".into());
                    self.send(Cmd::StopAll);
                }
            }
        }
        if let Some((idx, is_start)) = svc_click {
            let s = &svcs_all[idx];
            if is_start {
                self.log.push(format!(">> {} 켜기", s.name));
                self.send(Cmd::Start(s.id));
            } else {
                self.log.push(format!(">> {} 끄기", s.name));
                self.send(Cmd::Stop(s.id));
            }
        }
        metrics
    }

    fn render_panels_with(
        &mut self,
        ui: &mut egui::Ui,
        snap: &Snapshot,
        mode_items: &[ModeItem<'_>],
        svc_items: &[ServiceItem<'_>],
    ) -> (PanelMetrics, Option<Option<usize>>, Option<(usize, bool)>) {
        let mut open_fail: Option<String> = None;
        let mut buttons: Vec<(String, egui::Rect)> = Vec::new();
        let mut aux_buttons: Vec<(String, egui::Rect)> = Vec::new();
        let mut overlaps: Vec<String> = Vec::new();
        let mut mode_click: Option<Option<usize>> = None;
        let mut svc_click: Option<(usize, bool)> = None;
        let vp = ui.max_rect().size();
        let layout = LayoutSpec::for_viewport(vp.x, vp.y);
        let p = theme::palette(self.theme);
        let mut config_problem = self.update_config_lock(
            model::registry().error.as_deref(), resident::error(), snap.config_changed,
        );
        // A preview of another checkout (GPU_MODE_PANEL_RESIDENT_ROOT) only looks: the engine
        // buttons would act on the real checkout.
        if resident::preview() {
            self.locked = true;
            config_problem.get_or_insert_with(|| {
                format!("미리보기({}) — 화면만 보여 주고 모든 버튼을 잠갔습니다.", resident::root())
            });
        }
        let can_act = self.can_act();

        let head_resp = egui::Panel::top("head")
            .frame(theme::bar_frame(p))
            .show(ui, |ui| {
                if layout.wrap_header {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                        ui.label(
                            egui::RichText::new("GPU Mode")
                                .size(theme::Metrics::FONT_TITLE_COMPACT)
                                .color(p.text)
                                .strong(),
                        );
                        self.render_status_pill(ui, snap, p);
                        self.render_theme_toggle(ui, p, &mut aux_buttons);
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            egui::RichText::new("GPU Mode")
                                .size(if layout.compact_h {
                                    theme::Metrics::FONT_TITLE_COMPACT
                                } else {
                                    theme::Metrics::FONT_TITLE
                                })
                                .color(p.text)
                                .strong(),
                        );
                        if layout.show_title_sub {
                            ui.label(
                                egui::RichText::new("GPU 모드 · 로컬 AI 제어")
                                    .size(theme::Metrics::FONT_SMALL)
                                    .color(p.text_muted),
                            );
                        }
                        let left_end = ui.min_rect().max.x;
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            self.render_theme_toggle(ui, p, &mut aux_buttons);
                            if layout.show_berth_badge {
                                Self::render_berth_badge(ui, snap, layout.full_berth_badge, p);
                            }
                            self.render_status_pill(ui, snap, p);
                            let pills_start = ui.min_rect().min.x;
                            let mut right_start = pills_start;
                            if !self.busy {
                                if let Some((label, secs)) = self.mode_took {
                                    let took_w = (pills_start - left_end - 12.0)
                                        .max(0.0)
                                        .min(ui.available_width());
                                    if took_w >= 40.0 {
                                        let txt = mode_text(label, secs, false);
                                        let took_resp = ui.allocate_ui_with_layout(
                                            egui::vec2(took_w, 24.0),
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(&txt)
                                                            .size(theme::Metrics::FONT_SMALL)
                                                            .color(p.text_muted),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(&txt)
                                            },
                                        );
                                        right_start = right_start.min(took_resp.inner.rect.min.x);
                                    }
                                }
                            }
                            if left_end > right_start + 0.5 {
                                push_metric_overlap(
                                    &mut overlaps,
                                    || format!(
                                        "header overlap left_end={left_end:.1} right_start={right_start:.1}"
                                    ),
                                );
                            }
                        });
                    });
                }

                // The pages. Switching is always allowed: it only
                // changes what is shown, never starts or stops anything.
                ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                    for tab in Tab::ALL {
                        let sel = self.tab == tab;
                        let r = ui.add(theme::styled_button(
                            tab.label(),
                            theme::Metrics::FONT_SMALL,
                            true,
                            egui::vec2(0.0, theme::Metrics::BTN_MIN_H),
                            true,
                            if sel { p.primary_bg } else { p.btn_bg },
                            if sel { p.primary_fg } else { p.btn_fg },
                            if sel { p.primary_bg } else { p.btn_border },
                            p,
                        ));
                        push_metric_rect(&mut aux_buttons, tab.metric_id(), r.rect);
                        if r.clicked() {
                            self.tab = tab;
                        }
                    }
                });

                // Config error or disk modification lock banner.
                if let Some(text) = config_problem {
                    ui.add_space(4.0);
                    theme::banner_frame(p.error_bg, p.error_fg, layout.compact_h).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(text)
                                    .size(theme::Metrics::FONT_SMALL)
                                    .color(p.error_fg),
                            );
                        });
                    });
                }

                // Low-integrity daemon warning banner.
                if show_berth_warning_banner(snap) {
                    let txt = match snap.elevated {
                        Some(true) => "Berth 제어 불가 — 이 창이 제한된 권한으로 실행 중입니다. 정지는 UAC 확인 후 진행됩니다.",
                        Some(false) => "Berth 제어 불가 — 이 창이 낮은 권한으로 실행 중입니다. 정지를 누르면 UAC 창이 한 번 뜹니다.",
                        None => "Berth 제어 불가 — 관리자 권한 상태는 확인할 수 없습니다.",
                    };
                    ui.add_space(4.0);
                    theme::banner_frame(p.warn_bg, p.warn_fg, layout.compact_h).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(txt)
                                    .color(p.warn_fg)
                                    .size(theme::Metrics::FONT_SMALL),
                            );
                            if snap.elevated == Some(false) {
                                let restart_btn = theme::styled_button(
                                    "관리자 권한으로 재시작",
                                    theme::Metrics::FONT_SMALL,
                                    true,
                                    egui::vec2(0.0, theme::Metrics::BTN_MIN_H),
                                    true,
                                    p.btn_bg,
                                    p.warn_fg,
                                    p.warn_fg,
                                    p,
                                );
                                let r = ui.add(restart_btn);
                                push_metric_rect(&mut buttons, "restart_admin", r.rect);
                                if r.clicked() {
                                    let exe = std::env::current_exe().unwrap_or_default();
                                    let _ = std::process::Command::new("powershell.exe")
                                        .args([
                                            "-NoProfile",
                                            "-Command",
                                            &format!(
                                                "Start-Process -FilePath '{}' -Verb RunAs",
                                                exe.display()
                                            ),
                                        ])
                                        .spawn();
                                    std::process::exit(0);
                                }
                            }
                        });
                    });
                }
            });

        // Separate panel IDs for expanded vs collapsed preserve user-resized height.
        let log_resp = if self.log_open {
            egui::Panel::bottom("log")
                .frame(theme::bar_frame(p))
                .resizable(true)
                .default_size(layout.log_default_h)
                .min_size(68.0)
                .max_size(layout.log_max_h)
                .show(ui, |ui| {
                    self.render_log_bar(ui, layout, p, &mut aux_buttons, &mut overlaps);
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if self.log_filter == LogFilter::All
                                && self.show_berth
                                && !snap.berth.is_empty()
                            {
                                ui.label(
                                    egui::RichText::new(&snap.berth)
                                        .monospace()
                                        .size(theme::Metrics::FONT_MONO)
                                        .color(p.info_fg),
                                );
                                ui.separator();
                            }
                            for line in &self.log {
                                let kind = classify_log_line(line);
                                if !self.log_filter.matches(kind) {
                                    continue;
                                }
                                let color = match kind {
                                    LogKind::Error => p.error_fg,
                                    LogKind::Done => p.success_fg,
                                    LogKind::Info => p.info_fg,
                                    LogKind::Other => p.text_muted,
                                };
                                ui.label(
                                    egui::RichText::new(line)
                                        .monospace()
                                        .size(theme::Metrics::FONT_MONO)
                                        .color(color),
                                );
                            }
                        });
                })
        } else {
            egui::Panel::bottom("log_collapsed")
                .frame(theme::bar_frame(p))
                .resizable(false)
                .show(ui, |ui| {
                    self.render_log_bar(ui, layout, p, &mut aux_buttons, &mut overlaps);
                })
        };

        let central_margin = if layout.compact_h {
            egui::Margin::symmetric(8, 6)
        } else {
            egui::Margin::symmetric(12, 10)
        };
        let central_resp = egui::CentralPanel::default()
            .frame(egui::Frame::default().fill(p.bg_canvas).inner_margin(central_margin))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("central_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.tab == Tab::Web {
                            self.render_resident_card(ui, layout, p, &mut buttons, resident::TabPlacement::Web);
                        } else if self.tab == Tab::Res {
                            self.render_llm_tab(ui, layout, p, &mut buttons);
                        } else {
                            mode_click = Self::render_mode_card_items(
                                ui,
                                can_act,
                                mode_items,
                                layout,
                                p,
                                &mut buttons,
                            );
                            ui.add_space(if layout.compact_h { 6.0 } else { 10.0 });

                            // Section header: 개별 앱
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new("개별 앱")
                                        .size(theme::Metrics::FONT_SECTION)
                                        .color(p.text)
                                        .strong(),
                                );
                                if layout.show_title_sub {
                                    ui.label(
                                        egui::RichText::new(
                                            "문제가 생긴 앱만 골라 켜고 끌 수 있습니다.",
                                        )
                                        .size(theme::Metrics::FONT_SMALL)
                                        .color(p.text_muted),
                                    );
                                }
                            });
                            ui.add_space(if layout.compact_h { 2.0 } else { 4.0 });

                            theme::card_frame(p, layout.compact_h).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                if layout.wide_svc_grid {
                                    egui::Grid::new("svc")
                                        .num_columns(4)
                                        .spacing([12.0, 4.0])
                                        .striped(true)
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new("앱")
                                                    .size(theme::Metrics::FONT_SMALL)
                                                    .color(p.text_muted)
                                                    .strong(),
                                            );
                                            ui.label(
                                                egui::RichText::new("포트")
                                                    .size(theme::Metrics::FONT_SMALL)
                                                    .color(p.text_muted)
                                                    .strong(),
                                            );
                                            ui.label(
                                                egui::RichText::new("상태")
                                                    .size(theme::Metrics::FONT_SMALL)
                                                    .color(p.text_muted)
                                                    .strong(),
                                            );
                                            ui.label(
                                                egui::RichText::new("조작")
                                                    .size(theme::Metrics::FONT_SMALL)
                                                    .color(p.text_muted)
                                                    .strong(),
                                            );
                                            ui.end_row();

                                            for (idx, s) in svc_items.iter().enumerate() {
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        egui::RichText::new(s.name)
                                                            .color(p.text)
                                                            .strong(),
                                                    );
                                                    ui.label(
                                                        egui::RichText::new(s.note)
                                                            .size(theme::Metrics::FONT_SMALL)
                                                            .color(p.text_muted),
                                                    );
                                                    if let Some(w) = s.warn {
                                                        ui.label(
                                                            egui::RichText::new(w)
                                                                .size(theme::Metrics::FONT_TINY)
                                                                .color(p.warn_fg),
                                                        );
                                                    }
                                                });
                                                Self::render_port(ui, s.port, s.on, &mut open_fail, p);
                                                Self::render_status(ui, s.id, s.on, p);
                                                let timing = self.service_timing(s.id, s.on, p);
                                                ui.horizontal(|ui| {
                                                    if let Some(is_start) =
                                                        Self::render_service_buttons_item(
                                                            ui,
                                                            can_act,
                                                            s,
                                                            egui::vec2(48.0, theme::Metrics::BTN_MIN_H),
                                                            p,
                                                            &mut buttons,
                                                            false,
                                                        )
                                                    {
                                                        svc_click = Some((idx, is_start));
                                                    }
                                                    if let Some((text, color)) = &timing {
                                                        ui.label(
                                                            egui::RichText::new(text)
                                                                .size(theme::Metrics::FONT_SMALL)
                                                                .color(*color),
                                                        );
                                                    }
                                                });
                                                ui.end_row();
                                            }
                                        });
                                } else {
                                    for (idx, s) in svc_items.iter().enumerate() {
                                        let timing = self.service_timing(s.id, s.on, p);
                                        let bg = if idx % 2 == 1 {
                                            p.bg_stripe
                                        } else {
                                            egui::Color32::TRANSPARENT
                                        };
                                        egui::Frame::default()
                                            .fill(bg)
                                            .inner_margin(egui::Margin::symmetric(6, 4))
                                            .show(ui, |ui| {
                                                let row_avail = ui.available_width();
                                                ui.set_width(row_avail);
                                                let inline_meta = row_avail >= 480.0;
                                                // Reserve right-side action buttons FIRST so long service
                                                // names truncate to the remaining width and never overlap.
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(row_avail, theme::Metrics::BTN_MIN_H),
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        ui.spacing_mut().item_spacing.x = 6.0;
                                                        if let Some(is_start) =
                                                            Self::render_service_buttons_item(
                                                                ui,
                                                                can_act,
                                                                s,
                                                                egui::vec2(
                                                                    50.0,
                                                                    theme::Metrics::BTN_MIN_H,
                                                                ),
                                                                p,
                                                                &mut buttons,
                                                                true,
                                                            )
                                                        {
                                                            svc_click = Some((idx, is_start));
                                                        }
                                                        let btn_start = ui.min_rect().min.x;
                                                        if inline_meta {
                                                            Self::render_status(ui, s.id, s.on, p);
                                                            Self::render_port(
                                                                ui,
                                                                s.port,
                                                                s.on,
                                                                &mut open_fail,
                                                                p,
                                                            );
                                                        }
                                                        let right_bound = ui.min_rect().min.x;
                                                        let name_w = ui.available_width().max(1.0);
                                                        let name_resp = ui.allocate_ui_with_layout(
                                                            egui::vec2(
                                                                name_w,
                                                                theme::Metrics::BTN_MIN_H,
                                                            ),
                                                            egui::Layout::left_to_right(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(s.name)
                                                                            .color(p.text)
                                                                            .strong(),
                                                                    )
                                                                    .truncate(),
                                                                )
                                                                .on_hover_text(s.name)
                                                            },
                                                        );
                                                        let name_end = name_resp.inner.rect.max.x;
                                                        if name_end > right_bound + 0.5
                                                            || name_end > btn_start + 0.5
                                                        {
                                                            push_metric_overlap(
                                                                &mut overlaps,
                                                                || format!(
                                                                    "svc row '{}' overlap name_end={name_end:.1} right_bound={right_bound:.1} btn_start={btn_start:.1}",
                                                                    s.id
                                                                ),
                                                            );
                                                        }
                                                    },
                                                );
                                                ui.horizontal_wrapped(|ui| {
                                                    if !inline_meta {
                                                        Self::render_port(
                                                            ui,
                                                            s.port,
                                                            s.on,
                                                            &mut open_fail,
                                                            p,
                                                        );
                                                        Self::render_status(ui, s.id, s.on, p);
                                                    }
                                                    ui.label(
                                                        egui::RichText::new(s.note)
                                                            .size(theme::Metrics::FONT_SMALL)
                                                            .color(p.text_muted),
                                                    );
                                                    if let Some(w) = s.warn {
                                                        ui.label(
                                                            egui::RichText::new(w)
                                                                .size(theme::Metrics::FONT_TINY)
                                                                .color(p.warn_fg),
                                                        );
                                                    }
                                                    if let Some((text, color)) = &timing {
                                                        ui.label(
                                                            egui::RichText::new(text)
                                                                .size(theme::Metrics::FONT_SMALL)
                                                                .color(*color),
                                                        );
                                                    }
                                                });
                                            });
                                    }
                                }
                            });

                            ui.add_space(if layout.compact_h { 6.0 } else { 10.0 });
                            Self::render_api_card(ui, layout, p, &mut open_fail);

                            // NPU 상주 서버 (`tab: "local"`): the very bottom of this
                            // page's scroll area, apart from the GPU modes and apps —
                            // it uses no VRAM and no mode switch touches it.
                            if resident::items_in(self.resident_items, resident::TabPlacement::Local).next().is_some() {
                                ui.add_space(if layout.compact_h { 6.0 } else { 10.0 });
                                self.render_resident_card(ui, layout, p, &mut buttons, resident::TabPlacement::Local);
                            }
                        }

                        if let Some(err) = &open_fail {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "⚠ {err} — 기본 브라우저를 찾지 못했습니다"
                                ))
                                .color(p.warn_fg)
                                .size(theme::Metrics::FONT_SMALL),
                            );
                        }
                    });
            });

        (
            PanelMetrics {
                head: head_resp.response.rect,
                log: log_resp.response.rect,
                central: central_resp.response.rect,
                buttons,
                aux_buttons,
                overlaps,
            },
            mode_click,
            svc_click,
        )
    }
}

/// `gpu-mode-panel.exe --selftest` — verify the detection layer without a window.
/// Useful after moving ports or editing the service registry.
fn selftest() {
    println!("== gpu-mode-panel selftest ==");
    println!("root      : {}", os::root());
    println!("script    : {} (exists={})", action_ps(), std::path::Path::new(&action_ps()).exists());
    println!("berth     : {} (exists={})", os::berth(), std::path::Path::new(os::berth()).exists());
    match model::registry().error.as_deref() {
        None => println!("config    : {} (services {}, modes {})", model::config_path(), services().len(), Mode::all().len()),
        Some(e) => println!("config    : [오류] 내장 기본값 사용 — {e}"),
    }
    println!();
    println!("{:<10} {:<7} {:<8} {:<8} {}", "id", "port", "running", "pid", "name");
    let mut running: HashMap<&'static str, bool> = HashMap::new();
    for s in services() {
        let on = match s.port {
            Some(p) => os::port_open(p),
            None => os::berthd_up(),
        };
        running.insert(s.id, on);
        let pid = s.port.and_then(os::pid_on_port);
        println!(
            "{:<10} {:<7} {:<8} {:<8} {}",
            s.id,
            s.port.map(|p| p.to_string()).unwrap_or_else(|| "-".into()),
            if on { "yes" } else { "no" },
            pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into()),
            s.name
        );
    }
    println!();
    let mode = model::detect_mode(&|id| *running.get(id).unwrap_or(&false));
    match mode {
        Some(m) => println!("detected mode : {} ({})", m.label(), m.desc()),
        None => println!("detected mode : (custom mix)"),
    }
    let (ok, txt) = os::run_capture(os::berth(), &["status"]);
    println!("berth status  : ok={} lines={}", ok, txt.lines().count());
    for line in txt.lines().take(8) {
        println!("  {line}");
    }

    // Which spawn flags can reach berthd's AF_UNIX socket? Windows refuses
    // connect() with WSAEACCES for some inherited-token combinations, so this
    // prints the answer instead of leaving it to guesswork.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        println!();
        println!("berth spawn diagnostics:");

        let try_one = |label: &str,
                       mut c: std::process::Command,
                       stdin_inherit: bool| {
            if stdin_inherit {
                c.stdin(Stdio::inherit());
            }
            match c.output() {
                Ok(o) => {
                    let src: &[u8] = if o.status.success() { &o.stdout } else { &o.stderr };
                    let first: String = String::from_utf8_lossy(src)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(60)
                        .collect();
                    println!("  {:<16} ok={:<5} {}", label, o.status.success(), first);
                }
                Err(e) => println!("  {:<16} spawn error {e}", label),
            }
        };

        let mut c = std::process::Command::new(os::berth());
        c.args(["status"]);
        try_one("plain", c, false);

        let mut c = std::process::Command::new(os::berth());
        c.args(["status"]).creation_flags(0x0800_0000);
        try_one("no_window", c, false);

        let mut c = std::process::Command::new(os::berth());
        c.args(["status"]);
        try_one("stdin_inherit", c, true);

        let mut c = std::process::Command::new(os::berth());
        c.args(["status"]).current_dir(os::root());
        try_one("cwd_root", c, false);

        let mut c = std::process::Command::new("cmd.exe");
        c.args(["/c", os::berth(), "status"]);
        try_one("via_cmd", c, false);

        let mut c = std::process::Command::new("powershell.exe");
        c.args(["-NoProfile", "-Command", &format!("& '{}' status", os::berth())]);
        try_one("via_powershell", c, false);

        println!();
        println!("berthd_up() = {}", os::berthd_up());
        println!("berth_cli_ok() = {}", os::berth_cli_ok());
        let (tok, tout) = os::run_capture("tasklist", &["/FI", "IMAGENAME eq berth.exe", "/NH"]);
        println!("tasklist ok={} bytes={}", tok, tout.len());
    }
}

fn main() -> eframe::Result<()> {
    let mut args: Vec<String> = std::env::args().collect();

    // `--root <dir>` (or `--root=<dir>`) — the folder with config\, scripts\ and
    // logs\. Removed from the list so the other switches see the rest unchanged.
    if let Some(i) = args.iter().position(|a| a == "--root" || a.starts_with("--root=")) {
        let value = match args[i].strip_prefix("--root=") {
            Some(v) => Some(v.to_string()),
            None => args.get(i + 1).cloned(),
        };
        match value {
            Some(v) if !v.trim().is_empty() => {
                os::set_root_arg(&v);
                let n = if args[i].starts_with("--root=") { 1 } else { 2 };
                args.drain(i..i + n);
            }
            _ => {
                eprintln!("usage: --root <dir>");
                std::process::exit(2);
            }
        }
    }

    // `--do mode comic` / `--do stop comfyui` — the exact code path the buttons
    // use, so the wiring can be tested without clicking anything.
    if let Some(i) = args.iter().position(|a| a == "--do") {
        let (tx, rx) = channel();
        let rest: Vec<&str> = args[i + 1..].iter().map(|s| s.as_str()).collect();
        if rest.len() >= 2 {
            let ok = run_action(&["-Action", rest[0], "-Target", rest[1]], &tx);
            while let Ok(Msg::Log(l)) = rx.try_recv() {
                println!("{l}");
            }
            println!("-- exit: {}", if ok { "ok" } else { "failed" });
        } else {
            println!("usage: --do <status|start|stop|mode> <target>");
        }
        return Ok(());
    }

    if std::env::args().any(|a| a == "--selftest") {
        selftest();
        return Ok(());
    }

    // `--check-config [path]` — the exact check the window runs at start. Exit 0
    // when the file is accepted, 1 when not. An action script that validates the
    // same file can use it to prove both sides accept exactly the same files.
    if let Some(i) = args.iter().position(|a| a == "--check-config") {
        let path = args.get(i + 1).map(String::as_str).unwrap_or(model::config_path());
        // The `resident` list is checked by its own module; the file passes
        // only when both parts do.
        let checked = model::load_file(path).and_then(|r| {
            let text = std::fs::read_to_string(path).map_err(|e| format!("{path} 를 읽을 수 없습니다: {e}"))?;
            let res = resident::parse(&text).map_err(|e| format!("{path}: {e}"))?;
            Ok((r, res.len()))
        });
        match checked {
            Ok((r, resident_count)) => {
                println!(
                    "OK services {} modes {} apis {} resident {} stamp {}",
                    r.services.len(),
                    r.modes.len(),
                    r.apis.len(),
                    resident_count,
                    r.stamp.as_deref().unwrap_or("-")
                );
                std::process::exit(0);
            }
            Err(e) => {
                println!("ERROR {e}");
                std::process::exit(1);
            }
        }
    }

    // `--probe` — compare this process's token with what it hands to children.
    // A restricted token on the child explains a refused AF_UNIX connect.
    if std::env::args().any(|a| a == "--probe") {
        println!("== probe ==");
        for (label, prog, args) in [
            ("self whoami", "whoami.exe", vec!["/groups"]),
            ("berth", os::berth(), vec!["status"]),
        ] {
            let (ok, out) = os::run_capture(prog, &args);
            println!("-- {label}: ok={ok}");
            for l in out.lines().take(14) {
                println!("   {l}");
            }
        }
        println!("-- env APPDATA={:?}", std::env::var("APPDATA").ok());
        println!("-- env USERPROFILE={:?}", std::env::var("USERPROFILE").ok());
        return Ok(());
    }
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            // Default 980x820 keeps PC layout spacious; low 360x300 floor lets
            // phone RDP (landscape ~640x360) fit without clipping.
            .with_inner_size([980.0, 820.0])
            .with_min_inner_size([360.0, 300.0])
            .with_title("GPU Mode Panel — GPU 모드 전환"),
        ..Default::default()
    };
    eframe::run_native(
        "gpu-mode-panel",
        opts,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

#[cfg(test)]
mod timing_tests {
    use super::*;

    fn noop(_id: &'static str, _tx: &Sender<Msg>) {}

    /// The row can only show a live counter and a measured total if the worker
    /// sends Begin before the action and Took after it. Both carry the same verb
    /// and service, and the returned duration must be a real measurement.
    #[test]
    fn a_timed_run_reports_begin_then_took() {
        let (tx, rx) = channel();
        let secs = run_timed("workshop", "시작", &tx, noop);
        assert!(secs >= 0.0 && secs < 3600.0, "suspicious duration: {secs}");

        let mut begins = 0;
        let mut tooks = 0;
        let mut logs = 0;
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Begin { id, verb } => {
                    assert_eq!(id, "workshop");
                    assert_eq!(verb, "시작");
                    begins += 1;
                }
                Msg::Took { id, verb, secs } => {
                    assert_eq!(id, "workshop");
                    assert_eq!(verb, "시작");
                    assert!(secs >= 0.0 && secs < 3600.0, "suspicious duration: {secs}");
                    tooks += 1;
                }
                Msg::Log(_) => logs += 1,
                Msg::Busy(_) | Msg::ModeBegin(_) | Msg::ModeTook(_, _) => {}
            }
        }
        assert_eq!(begins, 1, "exactly one Begin");
        assert_eq!(tooks, 1, "exactly one Took");
        // Timing must not write to the UI log itself: the log is the evidence for
        // these fixes, and a stubbed run would leave a fake "0.0초" line in it.
        assert_eq!(logs, 0, "run_timed must not log by itself");
    }

    /// A stop is timed the same way, so both buttons report their own duration
    /// rather than sharing one slot.
    #[test]
    fn stop_is_timed_separately_from_start() {
        let (tx, rx) = channel();
        let _ = run_timed("ollama", "종료", &tx, noop);
        let mut verbs = Vec::new();
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Begin { verb, .. } | Msg::Took { verb, .. } => verbs.push(verb),
                _ => {}
            }
        }
        assert_eq!(verbs, vec!["종료", "종료"]);
    }

    /// The logged form is what makes the timing checkable without a screenshot.
    #[test]
    fn the_logged_line_names_the_service_and_the_verb() {
        assert_eq!(timing_line("Web UI", "시작", 12.34), "== Web UI 시작 12.3초 ==");
        // 1.06f32 is stored as ~1.0599999 and rounds to 1.1. Note that a "round"
        // decimal like 1.05 is stored slightly BELOW it and displays as 1.0, which
        // is why this test does not use it as an example.
        assert_eq!(timing_line("Ollama", "종료", 1.06), "== Ollama 종료 1.1초 ==");
    }

    /// The real progress lines the action script prints, copied from the GUI log.
    /// These are what drive the per-row counters during a mode switch.
    #[test]
    fn progress_lines_identify_the_service_and_verb() {
        assert_eq!(
            progress_of("--- stop workshop --- (operation 18e63bcf6a8a65ac)"),
            Some(("workshop", "종료"))
        );
        assert_eq!(progress_of("--- stop workshop ---"), Some(("workshop", "종료")));
        assert_eq!(progress_of("  --- start comfyui ---  "), Some(("comfyui", "시작")));
        assert_eq!(progress_of("--- start berthd ---"), Some(("berthd", "시작")));
    }

    /// 부분 전환 문구: 전체 정지는 "전환"이 아니라 그 자체로 읽혀야 한다.
    #[test]
    fn mode_text_reads_naturally_for_modes_and_stop_all() {
        assert_eq!(mode_text("스튜디오 모드", 8.44, true), "스튜디오 모드 전환 중 8.4초");
        assert_eq!(mode_text("스튜디오 모드", 45.21, false), "스튜디오 모드 전환 45.2초");
        // Avoid "전체 정지 전환".
        assert_eq!(mode_text("전체 정지", 3.15, true), "전체 정지 중 3.2초");
        assert_eq!(mode_text("전체 정지", 12.34, false), "전체 정지 12.3초");
    }

    /// Lines that merely look similar must not move a counter: a mode switch also
    /// prints gate sub-steps, and ordinary log text is full of dashes.
    #[test]
    fn non_progress_lines_are_ignored() {
        for line in [
            "--- gate comfyui --- (operation 18e63bca7e618830, lease gui-comfyui-18e63bca7e618830)",
            "=== 최소 모드 준비 완료 ===",
            "--- stop nosuchservice ---",
            "--- stop ---",
            "    Web UI PID 19800 종료",
            "",
        ] {
            assert_eq!(progress_of(line), None, "must ignore: {line}");
        }
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    /// The shipped resident list, as the window reads it.
    fn shipped_items() -> &'static [resident::Resident] {
        static ITEMS: std::sync::OnceLock<Vec<resident::Resident>> = std::sync::OnceLock::new();
        ITEMS.get_or_init(|| resident::parse(crate::model::BUILTIN).unwrap())
    }

    /// The shipped list plus a `tab: "local"` NPU item (8585 when the file has
    /// no NPU entry yet; the file's own entry otherwise), so the bottom card is
    /// tested before and after the config gains one.
    fn items_with_npu() -> &'static [resident::Resident] {
        static ITEMS: std::sync::OnceLock<Vec<resident::Resident>> = std::sync::OnceLock::new();
        ITEMS.get_or_init(|| {
            let mut v: serde_json::Value =
                serde_json::from_str(crate::model::BUILTIN).unwrap();
            let list = v["resident"].as_array_mut().unwrap();
            if !list.iter().any(|r| r["tab"] == "local") {
                list.push(serde_json::json!({
                    "id": "npu-assistant", "name": "NPU 비서", "note": "small LLM · OpenVINO NPU · 8585",
                    "kind": "process", "launcher": "tools\\npu\\Start-NpuAssistant.bat", "ports": [8585],
                    "signature": "(?i)tools\\\\npu\\\\_start-npu\\.ps1", "wait_secs": 120,
                    "tab": "local", "health_url": "http://127.0.0.1:8585/v2/health/ready"
                }));
            }
            resident::parse(&v.to_string()).unwrap()
        })
    }

    fn local_count(items: &[resident::Resident]) -> usize {
        items.iter().filter(|r| r.tab == resident::TabPlacement::Local).count()
    }

    fn web_count(items: &[resident::Resident]) -> usize {
        items.iter().filter(|r| r.tab == resident::TabPlacement::Web).count()
    }

    fn test_app() -> App {
        let (tx_cmd, _rx_cmd) = channel();
        let (_tx_msg, rx_msg) = channel();
        let items = shipped_items();
        let states = resident::parse_status(r#"{"ok":true,"items":{"gateway":{"state":"on"},"board":{"state":"partial"},"notes":{"state":"off"},"cleanup":{"state":"conflict"},"npu-assistant":{"state":"off"}}}"#);
        App {
            snap: Arc::new(Mutex::new(Snapshot::default())),
            tx_cmd,
            rx_msg,
            resident_items: items,
            resident_snap: Arc::new(Mutex::new(resident::Snap { items: states })),
            resident_jobs: channel().0,
            resident_events: channel().1,
            resident_busy: None,
            confirm_stop: None,
            confirm_restart: None,
            resident_result: HashMap::new(),
            tab: Tab::Local,
            llm: llm::LlmUi::detached(),
            procs: procs::ProcsUi::detached(),
            log: vec!["준비됨. 모드를 고르거나 앱을 개별로 켜고 끄세요.".into()],
            log_open: true,
            log_filter: LogFilter::All,
            theme: theme::ThemeMode::Light,
            busy: false,
            locked: false,
            show_berth: false,
            took: HashMap::new(),
            op_now: None,
            mode_now: None,
            mode_took: None,
        }
    }

    struct ResidentFrame {
        ctx: egui::Context,
        app: App,
        jobs: Receiver<resident::Job>,
        events: Sender<resident::Event>,
        buttons: Vec<(String, egui::Rect)>,
        placement: resident::TabPlacement,
    }

    impl ResidentFrame {
        fn new() -> Self {
            let mut app = test_app();
            let (tx, jobs) = channel();
            let (events, rx) = channel();
            app.resident_jobs = tx;
            app.resident_events = rx;
            Self {
                ctx: egui::Context::default(),
                app,
                jobs,
                events,
                buttons: Vec::new(),
                placement: resident::TabPlacement::Web,
            }
        }

        /// The bottom card of 로컬 AI 모델, with an NPU item in the list.
        fn local() -> Self {
            let mut f = Self::new();
            f.app.resident_items = items_with_npu();
            f.placement = resident::TabPlacement::Local;
            f
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(640.0, 540.0),
                )),
                events,
                ..Default::default()
            };
            self.app.drain_resident_events();
            let mut output = self.ctx.run_ui(input, |ui| {
                self.buttons.clear();
                self.app.render_resident_card(
                    ui,
                    LayoutSpec::for_viewport(640.0, 540.0),
                    &theme::LIGHT,
                    &mut self.buttons,
                    self.placement,
                );
            });
            output.textures_delta.clear();
        }

        fn click_at(&mut self, pos: egui::Pos2) {
            for pressed in [true, false] {
                self.frame(vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]);
            }
        }

        fn click(&mut self, name: &str) {
            self.frame(vec![]);
            self.frame(vec![]);
            let rect = self.buttons.iter().find(|(n, _)| n == name).expect(name).1;
            self.click_at(rect.center());
        }

        fn assert_no_jobs(&self) {
            assert!(matches!(
                self.jobs.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
        }
    }

    #[test]
    fn resident_stop_confirmation_sends_exactly_one_job() {
        let mut f = ResidentFrame::new();
        for dismiss in ["cancel_stop", "escape", "outside"] {
            f.click("resident:gateway:끄기");
            assert_eq!(f.app.confirm_stop, Some("gateway"));
            f.assert_no_jobs();
            f.frame(vec![]);
            match dismiss {
                "escape" => f.frame(vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }]),
                "outside" => f.click_at(egui::pos2(634.0, 534.0)),
                _ => f.click("cancel_stop"),
            }
            assert_eq!(f.app.confirm_stop, None, "{dismiss}");
            f.assert_no_jobs();
        }
        f.click("resident:gateway:끄기");
        f.assert_no_jobs();
        f.click("confirm_stop");
        assert_eq!(f.app.confirm_stop, None);
        assert!(matches!(f.jobs.try_recv(), Ok(resident::Job::Stop("gateway"))));
        f.click("resident:board:끄기");
        f.assert_no_jobs();
        f.events.send(resident::Event::Busy(None)).unwrap();
        f.app.busy = true; // Engine work may continue independently.
        // Every stop asks, with a default text when the entry has none.
        f.click("resident:board:끄기");
        assert_eq!(f.app.confirm_stop, Some("board"));
        f.assert_no_jobs();
        f.click("confirm_stop");
        assert_eq!(f.app.confirm_stop, None);
        assert!(matches!(
            f.jobs.try_recv(),
            Ok(resident::Job::Stop("board"))
        ));
        f.assert_no_jobs();
    }

    #[test]
    fn resident_controls_respect_config_lock_state_and_worker_events() {
        let mut f = ResidentFrame::new();
        let banner = f
            .app
            .update_config_lock(None, Some("상시 서비스 id 중복"), false)
            .unwrap();
        assert!(banner.contains("상시 서비스 id 중복"));
        assert!(!f.app.can_act());
        f.click("resident:notes:켜기");
        f.click("resident:board:끄기");
        f.click("resident:gateway:끄기");
        assert_eq!(f.app.confirm_stop, None);
        f.assert_no_jobs();

        assert!(f.app.update_config_lock(None, None, false).is_none());
        f.click("resident:notes:끄기");
        f.click("resident:gateway:켜기");
        f.assert_no_jobs();
        f.click("resident:notes:켜기");
        let tok = match f.jobs.try_recv() {
            Ok(resident::Job::Start("notes", Some(tok))) => tok,
            other => panic!("expected a start of ledger with a token, got {other:?}"),
        };
        assert!(resident::valid_token(&tok), "{tok}");
        f.events
            .send(resident::Event::Busy(Some(("notes", "켜기"))))
            .unwrap();
        f.events
            .send(resident::Event::Log("notes 시작".into()))
            .unwrap();
        f.click("resident:notes:켜기");
        // The worker's Busy event keeps the token this window made.
        assert!(matches!(&f.app.resident_busy, Some(("notes", "켜기", _, Some(t))) if *t == tok));
        assert_eq!(f.app.log.last().unwrap(), "notes 시작");
        f.assert_no_jobs();
        f.events.send(resident::Event::Busy(None)).unwrap();
        f.click("resident:gateway:끄기");
        let banner = f
            .app
            .update_config_lock(Some("엔진 설정 오류"), Some("잘못된 포트"), false)
            .unwrap();
        assert!(banner.contains("엔진 설정 오류") && banner.contains("잘못된 포트"));
        f.click("confirm_stop");
        f.assert_no_jobs();
        f.click("cancel_stop");
        assert_eq!(f.app.confirm_stop, None);
    }

    #[test]
    fn partial_row_offers_cleanup_restart_and_shows_why() {
        // test_app: board is partial with an empty block (a stop can clear it).
        let mut f = ResidentFrame::new();
        f.click("resident:board:켜기");
        assert_eq!(f.app.confirm_restart, Some("board"), "partial start asks first");
        f.assert_no_jobs();
        f.click("cancel_restart");
        assert_eq!(f.app.confirm_restart, None);
        f.assert_no_jobs();
        f.click("resident:board:켜기");
        f.click("confirm_restart");
        assert_eq!(f.app.confirm_restart, None);
        assert!(matches!(f.jobs.try_recv(), Ok(resident::Job::Restart("board"))));
        assert!(matches!(f.app.resident_busy, Some(("board", "정리 후 켜기", _, None))));
        f.frame(vec![]);
        assert!(!f.buttons.iter().any(|(n, _)| n.ends_with(":취소")), "no cancel for a restart");
        // The verdict lands in the row and ends the busy state.
        f.events
            .send(resident::Event::Result("board", false, "[실패] 정리하지 못해 다시 켜지 않습니다".into()))
            .unwrap();
        f.events.send(resident::Event::Busy(None)).unwrap();
        f.frame(vec![]);
        assert_eq!(
            f.app.resident_result.get("board"),
            Some(&(false, "[실패] 정리하지 못해 다시 켜지 않습니다".to_string()))
        );

        // A half-up item the script says it cannot clear: no restart, reason shown.
        *f.app.resident_snap.lock().unwrap() = resident::Snap {
            items: resident::parse_status(
                r#"{"ok":true,"items":{"board":{"state":"partial","detail":"8790: node","block":"unrelated"}}}"#,
            ),
        };
        f.click("resident:board:켜기");
        assert_eq!(f.app.confirm_restart, None, "disabled while blocked");
        f.assert_no_jobs();
        let snap = f.app.resident_snap.lock().unwrap().clone();
        let (text, _) = resident_hint(&snap, "board", &theme::LIGHT).unwrap();
        assert!(text.contains("정리 불가") && text.contains("unrelated"), "{text}");
        // Stop stays available: pressing it asks, and the script's refusal then shows.
        f.click("resident:board:끄기");
        assert_eq!(f.app.confirm_stop, Some("board"));
        // A new job clears the old verdict.
        f.click("confirm_stop");
        assert!(matches!(f.jobs.try_recv(), Ok(resident::Job::Stop("board"))));
        assert!(!f.app.resident_result.contains_key("board"));
    }

    #[test]
    fn each_page_shows_only_its_own_resident_items() {
        let items = items_with_npu();
        let local: Vec<_> = items.iter().filter(|r| r.tab == resident::TabPlacement::Local).map(|r| r.id).collect();
        assert!(!local.is_empty());
        // 시스템 웹: none of the local ones.
        let mut f = ResidentFrame::new();
        f.app.resident_items = items;
        f.frame(vec![]);
        f.frame(vec![]);
        assert_eq!(
            f.buttons.iter().filter(|(n, _)| n.starts_with("resident:") && !n.ends_with(":history")).count(),
            web_count(items) * 3
        );
        for id in &local {
            assert!(!f.buttons.iter().any(|(n, _)| n.starts_with(&format!("resident:{id}:"))), "{id} on 시스템 웹");
        }
        // 로컬 AI 모델 bottom card: only the local ones.
        let mut f = ResidentFrame::local();
        f.frame(vec![]);
        f.frame(vec![]);
        assert_eq!(f.buttons.len(), local.len() * 3, "{:?}", f.buttons);
        for (n, _) in &f.buttons {
            assert!(local.iter().any(|id| n.starts_with(&format!("resident:{id}:"))), "{n} on 로컬 AI 모델");
        }
        // A page with no items of its kind draws nothing.
        let mut f = ResidentFrame::local();
        f.app.resident_items = Box::leak(
            resident::parse(crate::model::BUILTIN)
                .unwrap()
                .into_iter()
                .filter(|r| r.tab == resident::TabPlacement::Web)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        f.frame(vec![]);
        assert!(f.buttons.is_empty());
    }

    #[test]
    fn starting_npu_card_offers_cancel_that_writes_only_this_runs_file() {
        let mut f = ResidentFrame::local();
        let id = local_ids()[0];
        f.frame(vec![]);
        assert!(!f.buttons.iter().any(|(n, _)| n.ends_with(":취소")), "no cancel while idle");
        f.click(&format!("resident:{id}:켜기"));
        let tok = match f.jobs.try_recv() {
            Ok(resident::Job::Start(got, Some(tok))) if got == id => tok,
            other => panic!("expected a start of {id} with a token, got {other:?}"),
        };
        // Two starts never share a token.
        assert_ne!(tok, resident::new_cancel_token());
        f.events.send(resident::Event::Busy(Some((id, "켜기")))).unwrap();
        f.frame(vec![]);
        let cancel = format!("resident:{id}:취소");
        assert!(f.buttons.iter().any(|(n, _)| *n == cancel), "{:?}", f.buttons);
        // Other buttons stay off while it starts (the cancel does not queue a job).
        f.click(&format!("resident:{id}:끄기"));
        assert_eq!(f.app.confirm_stop, None);
        let path = resident::cancel_path(id, &tok);
        let _ = std::fs::remove_file(&path);
        f.click(&cancel);
        let written = std::path::Path::new(&path).exists();
        let _ = std::fs::remove_file(&path);
        assert!(written, "{path} not written");
        assert!(!std::path::Path::new(&format!("{path}.tmp")).exists());
        f.assert_no_jobs();
        assert!(matches!(&f.app.resident_busy, Some((got, "켜기", _, None)) if *got == id), "one cancel per run");
        f.frame(vec![]);
        assert!(!f.buttons.iter().any(|(n, _)| *n == cancel), "button gone after the cancel");
        // The worker's verdict ends the run; a later Busy for the same job keeps None.
        f.events.send(resident::Event::Busy(Some((id, "켜기")))).unwrap();
        f.frame(vec![]);
        assert!(matches!(&f.app.resident_busy, Some((_, _, _, None))));
        f.events.send(resident::Event::Result(id, true, "[취소] NPU 비서 켜기 중단 및 정리 완료".into())).unwrap();
        f.events.send(resident::Event::Busy(None)).unwrap();
        f.frame(vec![]);
        assert!(f.app.resident_busy.is_none());
        assert_eq!(f.app.resident_result.get(id).map(|r| r.0), Some(true));
    }

    fn local_ids() -> Vec<&'static str> {
        items_with_npu().iter().filter(|r| r.tab == resident::TabPlacement::Local).map(|r| r.id).collect()
    }

    /// 로컬 AI 모델 with the NPU card: it sits under every engine control (and the
    /// API card), its buttons fit the width, keep touch height and overlap nothing.
    #[test]
    fn local_tab_npu_card_is_pinned_at_the_bottom_without_overlaps() {
        let snap = comic_snapshot();
        let items = items_with_npu();
        let engine_btns = Mode::all().len() + 1 + services().len() * 2;
        let npu_btns = local_count(items) * 3;
        for theme_mode in [theme::ThemeMode::Light, theme::ThemeMode::Dark] {
            for (w, h) in [
                (980.0, 820.0),
                (820.0, 600.0),
                (850.0, 380.0),
                (640.0, 360.0),
                (520.0, 640.0),
                (480.0, 320.0),
                (360.0, 300.0),
                (360.0, 640.0),
            ] {
                for log_open in [true, false] {
                    let ctx = egui::Context::default();
                    install_fonts(&ctx);
                    let mut app = test_app();
                    app.resident_items = items;
                    app.theme = theme_mode;
                    app.log_open = log_open;
                    let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
                    let m = run_headless_frame(&ctx, &mut app, &snap, w, h);
                    let tag = format!("{theme_mode:?} {w}x{h} log_open={log_open}");
                    assert_eq!(m.buttons.len(), engine_btns + npu_btns, "{tag}: {:?}", m.buttons.iter().map(|b| &b.0).collect::<Vec<_>>());
                    let (npu, engine): (Vec<_>, Vec<_>) = m.buttons.iter().partition(|(n, _)| n.starts_with("resident:"));
                    assert_eq!(npu.len(), npu_btns, "{tag}");
                    let engine_bottom = engine.iter().map(|(_, r)| r.max.y).fold(f32::MIN, f32::max);
                    for (name, rect) in &npu {
                        assert!(rect.min.x >= -1.0 && rect.max.x <= w + 1.0, "{tag}: {name} overflowed {rect:?}");
                        assert!(rect.height() >= theme::Metrics::BTN_MIN_H - 0.5, "{tag}: {name} too short {rect:?}");
                        assert!(rect.width() >= 36.0, "{tag}: {name} too narrow {rect:?}");
                        assert!(rect.min.y > engine_bottom, "{tag}: {name} not under the engine controls ({rect:?} vs {engine_bottom})");
                    }
                    for (i, (name, rect)) in m.buttons.iter().enumerate() {
                        for (other, bounds) in &m.buttons[..i] {
                            assert!(!rect.intersects(*bounds), "{tag}: {name} overlaps {other}");
                        }
                    }
                    assert!(m.overlaps.is_empty(), "{tag}: {:?}", m.overlaps);
                }
            }
        }
    }

    /// The NPU section heading names the port, and at the smallest
    /// window (360×300) scrolling the 로컬 AI 모델 page to the bottom brings the
    /// whole NPU card into view — 켜기·끄기·로그 and, while a start runs, 취소 —
    /// inside the visible central panel, with no overlaps.
    #[test]
    fn local_tab_npu_card_scrolls_into_view_with_cancel_at_min_size() {
        assert_eq!(NPU_SECTION_TITLE, "NPU 상주 서버 (8585 · VRAM 0 · GPU 모드 무관)");
        let snap = comic_snapshot();
        let items = items_with_npu();
        let id = local_ids()[0];
        let cancel = format!("resident:{id}:취소");
        let (w, h) = (360.0_f32, 300.0_f32);
        for theme_mode in [theme::ThemeMode::Light, theme::ThemeMode::Dark] {
            for log_open in [true, false] {
                let ctx = egui::Context::default();
                install_fonts(&ctx);
                let mut app = test_app();
                app.resident_items = items;
                app.theme = theme_mode;
                app.log_open = log_open;
                app.resident_busy = Some((id, "켜기", std::time::Instant::now(), Some("w2scrolltest01".into())));
                let tag = format!("{theme_mode:?} {w}x{h} log_open={log_open}");
                let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
                let first = run_headless_frame(&ctx, &mut app, &snap, w, h);
                let central = first.central;
                assert!(central.is_positive(), "{tag}: no central panel {central:?}");
                // The cancel button is drawn while this item's start runs.
                let before = first.buttons.iter().find(|(n, _)| *n == cancel).map(|b| b.1);
                assert!(before.is_some(), "{tag}: no cancel button while starting: {:?}", first.buttons.iter().map(|b| &b.0).collect::<Vec<_>>());
                // At this size it starts below the fold: the scroll below is real.
                assert!(before.unwrap().max.y > central.max.y, "{tag}: cancel already in view {before:?} vs {central:?}");
                // Wheel down over the page until it stops moving.
                let mut m = first;
                let mut last_y = f32::MAX;
                for frame in 0..80 {
                    let pos = central.center();
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                        time: Some(frame as f64 * 0.1),
                        events: vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::MouseWheel {
                                unit: egui::MouseWheelUnit::Point,
                                delta: egui::vec2(0.0, -400.0),
                                phase: egui::TouchPhase::Move,
                                source: egui::MouseWheelSource::Wheel,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                        ..Default::default()
                    };
                    theme::apply_visuals(&ctx, app.theme);
                    let mut got = None;
                    let mut out = ctx.run_ui(input, |ui| {
                        got = Some(app.render_panels(ui, &snap));
                    });
                    out.textures_delta.clear();
                    m = got.unwrap();
                    let y = m.buttons.iter().find(|(n, _)| *n == cancel).map(|b| b.1.min.y).unwrap_or(f32::MAX);
                    if frame > 10 && (y - last_y).abs() < 0.01 {
                        break;
                    }
                    last_y = y;
                }
                let npu: Vec<_> = m.buttons.iter().filter(|(n, _)| n.starts_with(&format!("resident:{id}:"))).collect();
                for key in ["켜기", "끄기", "로그", "취소"] {
                    assert!(npu.iter().any(|(n, _)| *n == format!("resident:{id}:{key}")), "{tag}: no {key}: {npu:?}");
                }
                let view = m.central;
                for (name, rect) in &npu {
                    assert!(
                        rect.min.y >= view.min.y - 1.0 && rect.max.y <= view.max.y + 1.0,
                        "{tag}: {name} not visible after scrolling to the bottom ({rect:?} vs view {view:?})"
                    );
                    assert!(rect.min.x >= -1.0 && rect.max.x <= w + 1.0, "{tag}: {name} overflowed {rect:?}");
                    assert!(rect.height() >= theme::Metrics::BTN_MIN_H - 0.5, "{tag}: {name} too short {rect:?}");
                    assert!(rect.width() >= 36.0, "{tag}: {name} too narrow {rect:?}");
                }
                for (i, (name, rect)) in m.buttons.iter().enumerate() {
                    for (other, bounds) in &m.buttons[..i] {
                        assert!(!rect.intersects(*bounds), "{tag}: {name} overlaps {other}");
                    }
                }
                assert!(m.overlaps.is_empty(), "{tag}: {:?}", m.overlaps);
            }
        }
    }

    fn comic_snapshot() -> Snapshot {
        let mut snap = Snapshot::default();
        for s in services() {
            let on = matches!(s.id, "berthd" | "comfyui" | "ollama" | "workshop");
            snap.running.insert(s.id, on);
        }
        snap.cli = Some(true);
        snap.elevated = Some(true);
        snap.update_mode();
        snap
    }

    fn run_headless_frame(
        ctx: &egui::Context,
        app: &mut App,
        snap: &Snapshot,
        w: f32,
        h: f32,
    ) -> PanelMetrics {
        theme::apply_visuals(ctx, app.theme);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
            ..Default::default()
        };
        let mut metrics = PanelMetrics {
            head: egui::Rect::NOTHING,
            log: egui::Rect::NOTHING,
            central: egui::Rect::NOTHING,
            buttons: Vec::new(),
            aux_buttons: Vec::new(),
            overlaps: Vec::new(),
        };
        let mut out = ctx.run_ui(raw, |ui| {
            metrics = app.render_panels(ui, snap);
        });
        out.textures_delta.clear();
        metrics
    }

    fn run_headless_frame_with(
        ctx: &egui::Context,
        app: &mut App,
        snap: &Snapshot,
        modes: &[ModeItem<'_>],
        svcs: &[ServiceItem<'_>],
        w: f32,
        h: f32,
    ) -> PanelMetrics {
        theme::apply_visuals(ctx, app.theme);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
            ..Default::default()
        };
        let mut metrics = PanelMetrics {
            head: egui::Rect::NOTHING,
            log: egui::Rect::NOTHING,
            central: egui::Rect::NOTHING,
            buttons: Vec::new(),
            aux_buttons: Vec::new(),
            overlaps: Vec::new(),
        };
        let mut out = ctx.run_ui(raw, |ui| {
            metrics = app.render_panels_with(ui, snap, modes, svcs).0;
        });
        out.textures_delta.clear();
        metrics
    }

    #[test]
    fn breakpoints_preserve_pc_and_adapt_phone() {
        let pc = LayoutSpec::for_viewport(980.0, 820.0);
        assert!(!pc.compact_h);
        assert!(pc.wide_svc_grid);
        assert_eq!(pc.mode_card, ModeCardLayout::Pairs2Col);
        assert_eq!(pc.log_default_h, 205.0);

        let tall_narrow = LayoutSpec::for_viewport(600.0, 700.0);
        assert!(!tall_narrow.compact_h);
        assert!(!tall_narrow.wide_svc_grid);
        assert_eq!(tall_narrow.mode_card, ModeCardLayout::Pairs1Col);

        let phone_640 = LayoutSpec::for_viewport(640.0, 360.0);
        assert!(phone_640.compact_h);
        assert!(!phone_640.wide_svc_grid);
        assert_eq!(phone_640.mode_card, ModeCardLayout::ButtonGrid);
        assert!(phone_640.log_default_h <= 105.0);
        assert!(phone_640.log_max_h <= 130.0);

        let phone_wide_short = LayoutSpec::for_viewport(850.0, 380.0);
        assert!(phone_wide_short.compact_h);
        assert!(phone_wide_short.wide_svc_grid);
        assert_eq!(phone_wide_short.mode_card, ModeCardLayout::ButtonGrid);

        let narrow = LayoutSpec::for_viewport(480.0, 320.0);
        assert!(narrow.compact_h);
        assert!(!narrow.wide_svc_grid);
        assert_eq!(narrow.mode_card, ModeCardLayout::ButtonGrid);
    }

    #[test]
    fn headless_panels_fit_without_horizontal_overflow_across_viewports() {
        let snap = comic_snapshot();
        for (w, h, min_central_h) in [
            (980.0, 820.0, 400.0),
            (820.0, 600.0, 260.0),
            (850.0, 380.0, 140.0),
            (640.0, 360.0, 140.0),
            (480.0, 320.0, 70.0),
            (360.0, 300.0, 50.0),
        ] {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let mut app = test_app();
            app.mode_took = Some(("스튜디오 모드", 45.2));
            // Run two frames so egui settles panel sizes from first-frame measurements.
            let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
            let m = run_headless_frame(&ctx, &mut app, &snap, w, h);

            assert!(
                m.head.max.x <= w + 1.0,
                "{w}x{h}: top panel overflowed horizontally: {:?}",
                m.head
            );
            assert!(
                m.log.max.x <= w + 1.0,
                "{w}x{h}: bottom log panel overflowed horizontally: {:?}",
                m.log
            );
            assert!(
                m.central.max.x <= w + 1.0,
                "{w}x{h}: central panel overflowed horizontally: {:?}",
                m.central
            );
            let usable_central_h = (h - m.head.height() - m.log.height()).max(0.0);
            assert!(
                usable_central_h >= min_central_h,
                "{w}x{h}: central height too small ({usable_central_h:.1}px < {min_central_h}px; head={:.1}, log={:.1}, avail={:?})",
                m.head.height(),
                m.log.height(),
                m.central
            );

            // Collapsing log panel must free vertical space for the service list.
            app.log_open = false;
            let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
            let mc = run_headless_frame(&ctx, &mut app, &snap, w, h);
            let collapsed_central_h = (h - mc.head.height() - mc.log.height()).max(0.0);
            println!(
                "viewport {w:.0}x{h:.0}: head={:.1} log={:.1} central={:.1} (log collapsed: log={:.1} central={:.1}) buttons={}",
                m.head.height(),
                m.log.height(),
                usable_central_h,
                mc.log.height(),
                collapsed_central_h,
                m.buttons.len()
            );
            assert!(
                mc.log.height() < m.log.height(),
                "{w}x{h}: collapsing log did not shrink bottom panel ({:.1} vs {:.1})",
                mc.log.height(),
                m.log.height()
            );
            assert!(
                collapsed_central_h > usable_central_h,
                "{w}x{h}: collapsing log did not grow central area"
            );
        }
    }

    /// Verify actual button rects (every mode button, StopAll, every service start/stop),
    /// not just outer panel bounds, stay inside the viewport width and meet touch height >= 30px.
    #[test]
    fn headless_buttons_stay_within_viewport_and_touch_height() {
        let snap = comic_snapshot();
        // The 로컬 AI 모델 page (default): engine controls, plus three buttons per
        // `tab: "local"` resident item in the bottom card (none until the config
        // has one); the 시스템 웹 page is checked below.
        let expected_count = Mode::all().len() + 1 + services().len() * 2 + local_count(shipped_items()) * 3;
        let viewports = [
            (980.0, 820.0),
            (820.0, 600.0),
            (850.0, 380.0),
            (640.0, 360.0),
            (480.0, 320.0),
            (360.0, 300.0),
            (520.0, 640.0), // Pairs1Col narrow-tall case
        ];
        for theme_mode in [theme::ThemeMode::Light, theme::ThemeMode::Dark] {
            for (w, h) in viewports {
                let ctx = egui::Context::default();
                install_fonts(&ctx);
                let mut app = test_app();
                app.theme = theme_mode;
                app.mode_took = Some(("스튜디오 모드", 45.2));
                let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
                let m = run_headless_frame(&ctx, &mut app, &snap, w, h);

                assert_eq!(
                    m.buttons.len(),
                    expected_count,
                    "{theme_mode:?} {w}x{h}: expected {expected_count} action buttons, got {}",
                    m.buttons.len()
                );
                for (name, rect) in &m.buttons {
                    assert!(
                        rect.min.x >= -1.0 && rect.max.x <= w + 1.0,
                        "{theme_mode:?} {w}x{h}: button '{name}' overflowed horizontally: {rect:?}"
                    );
                    assert!(
                        rect.height() >= theme::Metrics::BTN_MIN_H - 0.5,
                        "{theme_mode:?} {w}x{h}: button '{name}' shorter than 30px: {:.1}px ({rect:?})",
                        rect.height()
                    );
                    assert!(
                        rect.width() >= 36.0,
                        "{theme_mode:?} {w}x{h}: button '{name}' collapsed too narrow: {:.1}px",
                        rect.width()
                    );
                }
                // Only `tab: "local"` resident items may show on this page.
                for (n, _) in m.buttons.iter().filter(|(n, _)| n.starts_with("resident:")) {
                    assert!(
                        app.resident_items.iter().any(|r| r.tab == resident::TabPlacement::Local && n.starts_with(&format!("resident:{}:", r.id))),
                        "{w}x{h}: {n} on 로컬 AI 모델"
                    );
                }
                for tab in ["tab:local", "tab:web", "tab:res"] {
                    let r = m.aux_buttons.iter().find(|(n, _)| n == tab).expect(tab).1;
                    assert!(r.min.x >= -1.0 && r.max.x <= w + 1.0, "{w}x{h}: {tab} overflowed: {r:?}");
                    assert!(r.height() >= theme::Metrics::BTN_MIN_H - 0.5, "{w}x{h}: {tab} too short");
                }
                // Three actions per registered service and a history link on the board.
                app.tab = Tab::Web;
                let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
                let mw = run_headless_frame(&ctx, &mut app, &snap, w, h);
                let residents: Vec<_> = mw.buttons.iter().filter(|(n, _)| n.starts_with("resident:")).collect();
                let count = web_count(app.resident_items) * 3 + 1;
                assert!(residents.iter().any(|(n, _)| n == "resident:board:history"));
                assert_eq!(residents.len(), count, "{w}x{h}: 시스템 웹 buttons");
                assert_eq!(mw.buttons.len(), count, "{w}x{h}: no engine buttons on 시스템 웹");
                for (i, (name, rect)) in residents.iter().enumerate() {
                    assert!(
                        rect.min.x >= -1.0 && rect.max.x <= w + 1.0,
                        "{theme_mode:?} {w}x{h}: button '{name}' overflowed horizontally: {rect:?}"
                    );
                    assert!(rect.height() >= theme::Metrics::BTN_MIN_H - 0.5, "{w}x{h}: {name} too short");
                    for (other, bounds) in &residents[..i] {
                        assert!(!rect.intersects(*bounds), "{w}x{h}: {name} overlaps {other}");
                    }
                }
                app.tab = Tab::Local;
                if (w - 980.0).abs() < 0.5 && (h - 820.0).abs() < 0.5 {
                    let max_btn_y = m
                        .buttons
                        .iter()
                        // The engine controls fit above the fold on their own page
                        // (the NPU card is pinned below them, inside the scroll area).
                        .filter(|(n, _)| !n.starts_with("resident:"))
                        .map(|(_, r)| r.max.y)
                        .fold(0.0_f32, f32::max);
                    if theme_mode == theme::ThemeMode::Light {
                        println!(
                            "PC 980x820 vertical fit: last button max.y={max_btn_y:.1} vs central.max.y={:.1}",
                            m.central.max.y
                        );
                    }
                    assert!(
                        max_btn_y <= m.central.max.y + 1.0,
                        "{theme_mode:?} 980x820: Mode + Apps buttons overflowed central viewport vertically ({max_btn_y:.1} > {:.1})",
                        m.central.max.y
                    );
                }
            }
        }

        // Also verify config-lock + low-integrity Berth banners do not overflow horizontally.
        let mut warn_snap = comic_snapshot();
        warn_snap.config_changed = true;
        warn_snap.cli = Some(false);
        warn_snap.elevated = Some(false);
        for (w, h) in [(980.0, 820.0), (640.0, 360.0), (360.0, 300.0)] {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let mut app = test_app();
            app.locked = true;
            let _ = run_headless_frame(&ctx, &mut app, &warn_snap, w, h);
            let m = run_headless_frame(&ctx, &mut app, &warn_snap, w, h);
            assert!(
                m.head.max.x <= w + 1.0,
                "warning banners {w}x{h}: head overflowed horizontally: {:?}",
                m.head
            );
            for (name, rect) in &m.buttons {
                assert!(
                    rect.min.x >= -1.0 && rect.max.x <= w + 1.0,
                    "warning banners {w}x{h}: button '{name}' overflowed horizontally: {rect:?}"
                );
            }
        }
    }

    fn run_frame_events(
        ctx: &egui::Context,
        app: &mut App,
        snap: &Snapshot,
        w: f32,
        h: f32,
        events: Vec<egui::Event>,
    ) -> PanelMetrics {
        theme::apply_visuals(ctx, app.theme);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
            events,
            ..Default::default()
        };
        let mut metrics = None;
        let mut out = ctx.run_ui(raw, |ui| {
            metrics = Some(app.render_panels(ui, snap));
        });
        out.textures_delta.clear();
        metrics.unwrap()
    }

    fn click_llm(ctx: &egui::Context, app: &mut App, snap: &Snapshot, name: &str) {
        // Tall enough that the list card is on screen too: a click outside the
        // visible scroll area never reaches a widget.
        let (w, h) = (980.0, 2400.0);
        let _ = run_frame_events(ctx, app, snap, w, h, vec![]);
        let m = run_frame_events(ctx, app, snap, w, h, vec![]);
        let pos = m.buttons.iter().find(|(n, _)| n == name).unwrap_or_else(|| panic!("{name}")).1.center();
        for pressed in [true, false] {
            let _ = run_frame_events(
                ctx,
                app,
                snap,
                w,
                h,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE },
                ],
            );
        }
    }

    /// 프로그램 강제종료 (user 12-20): the rows and controls fit at PC and phone
    /// sizes, system processes offer no kill, and a kill goes through the dialog —
    /// the tree choice ends the parent first and never an older look-alike child.
    #[test]
    fn procs_view_fits_protects_the_system_and_kills_through_the_dialog() {
        let snap = comic_snapshot();
        let fill = |app: &mut App| {
            let mut g = app.procs.snap.lock().unwrap();
            g.rows = procs::tests::sample_rows();
            g.at = Some(std::time::Instant::now());
            g.totals.ram_total = 95 << 30;
            g.totals.ram_avail = 60 << 30;
            g.totals.kernel_nonpaged = 3 << 30;
            g.totals.vram_used = Some(7 << 30);
            g.totals.vram_total = Some(16 << 30);
            g.integrity = Some(0x3000);
        };
        let shown = [
            "llm:page:approvals", "llm:page:lists", "llm:page:procs",
            "procs:sort:mem", "procs:sort:cpu", "procs:sort:vram", "procs:sort:name", "procs:only_bg", "procs:refresh",
            "procs:kill:3000", "procs:kill:1200", "procs:kill:3100", "procs:locked:900", "procs:locked:4",
        ];
        for theme_mode in [theme::ThemeMode::Light, theme::ThemeMode::Dark] {
            for (w, h) in [(980.0, 820.0), (640.0, 360.0), (360.0, 300.0)] {
                let ctx = egui::Context::default();
                install_fonts(&ctx);
                let mut app = test_app();
                app.theme = theme_mode;
                app.tab = Tab::Res;
                app.llm.view = llm::LlmView::Procs;
                fill(&mut app);
                let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
                let m = run_headless_frame(&ctx, &mut app, &snap, w, h);
                for key in shown {
                    assert!(m.buttons.iter().any(|(n, _)| n == key), "{w}x{h}: {key} missing");
                }
                for key in ["llm:on", "llm:off", "procs:kill:900", "procs:kill:4"] {
                    assert!(!m.buttons.iter().any(|(n, _)| n == key), "{w}x{h}: {key} must not be offered");
                }
                assert!(m.overlaps.is_empty(), "{w}x{h}: {:?}", m.overlaps);
                let btns: Vec<_> = m.buttons.iter().filter(|(n, _)| !n.contains(":box:")).cloned().collect();
                for (i, (name, rect)) in btns.iter().enumerate() {
                    assert!(rect.min.x >= -1.0 && rect.max.x <= w + 1.0, "{theme_mode:?} {w}x{h}: {name} overflowed: {rect:?}");
                    assert!(rect.height() >= theme::Metrics::BTN_MIN_H - 0.5, "{w}x{h}: {name} too short");
                    for (other, r2) in &btns[..i] {
                        assert!(!rect.intersects(*r2), "{w}x{h}: {name} overlaps {other}");
                    }
                }
            }
        }

        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut app = test_app();
        app.tab = Tab::Res;
        app.llm.view = llm::LlmView::Procs;
        fill(&mut app);
        let ended = Arc::new(Mutex::new(Vec::new()));
        let e2 = ended.clone();
        app.procs.kill_fn = Some(Box::new(move |pid, _| {
            e2.lock().unwrap().push(pid);
            Ok(())
        }));
        click_llm(&ctx, &mut app, &snap, "procs:kill:1200");
        let ask = app.procs.ask.clone().expect("the dialog opens");
        assert_eq!(ask.row.pid, 1200);
        assert!(ended.lock().unwrap().is_empty(), "nothing ends before the dialog");
        click_llm(&ctx, &mut app, &snap, "procs:confirm:tree");
        let got = ended.lock().unwrap().clone();
        assert_eq!(got[0], 1200, "parent first");
        let mut kids = got[1..].to_vec();
        kids.sort();
        assert_eq!(kids, vec![1300, 1301], "children, never the older 'stranger' 1400");
        assert!(app.procs.ask.is_none());
        assert!(app.procs.result.as_ref().is_some_and(|(ok, m)| *ok && m.contains("하위 2개 중 2개")));

        // A press on one row, the list re-sorts so two rows swap places, then the
        // release: no dialog opens for the process now under the pointer (review 2-9).
        {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let mut app = test_app();
            app.tab = Tab::Res;
            app.llm.view = llm::LlmView::Procs;
            app.procs.sort = procs::Sort::Name;
            let a = procs::tests::row(6001, 1, "aaa", 10);
            let b = procs::tests::row(6002, 1, "aab", 10);
            let put = |app: &mut App, first: &procs::ProcRow, second: &procs::ProcRow| {
                let mut g = app.procs.snap.lock().unwrap();
                g.rows = vec![first.clone(), second.clone()];
                g.at = Some(std::time::Instant::now());
            };
            put(&mut app, &a, &b);
            let (w, h) = (980.0, 2400.0);
            let _ = run_frame_events(&ctx, &mut app, &snap, w, h, vec![]);
            let m = run_frame_events(&ctx, &mut app, &snap, w, h, vec![]);
            let pos = m.buttons.iter().find(|(n, _)| n == "procs:kill:6001").expect("row a").1.center();
            let press = |pressed| {
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE },
                ]
            };
            let _ = run_frame_events(&ctx, &mut app, &snap, w, h, press(true));
            // Same names, other order: b is now where a was.
            let mut b2 = b.clone();
            b2.name = "aaa".into();
            let mut a2 = a.clone();
            a2.name = "aab".into();
            put(&mut app, &b2, &a2);
            let m = run_frame_events(&ctx, &mut app, &snap, w, h, press(false));
            assert_eq!(m.buttons.iter().find(|(n, _)| n == "procs:kill:6002").map(|r| r.1.center()), Some(pos), "b moved under the pointer");
            assert!(app.procs.ask.is_none(), "a press on one process opened the dialog for another: {:?}", app.procs.ask.as_ref().map(|a| a.row.pid));
        }

        // [이것만 종료] ends just the one; [취소] ends nothing.
        ended.lock().unwrap().clear();
        click_llm(&ctx, &mut app, &snap, "procs:kill:3100");
        click_llm(&ctx, &mut app, &snap, "procs:confirm:one");
        assert_eq!(*ended.lock().unwrap(), vec![3100]);
        click_llm(&ctx, &mut app, &snap, "procs:kill:3000");
        click_llm(&ctx, &mut app, &snap, "procs:cancel");
        assert_eq!(*ended.lock().unwrap(), vec![3100]);
        assert!(app.procs.ask.is_none());
    }

    /// 컴퓨터 자원 관리: every control fits the width at PC and phone sizes,
    /// nothing overlaps, and the buttons send exactly the job they name.
    #[test]
    fn llm_page_fits_and_its_buttons_send_the_right_jobs() {
        let snap = comic_snapshot();
        let status = Arc::new(llm::parse_status(llm::tests::SAMPLE).unwrap());
        let both = [
            "llm:page:approvals", "llm:page:lists",
            "llm:on", "llm:off", "llm:reapply", "llm:apply", "llm:status", "llm:refresh",
        ];
        let approvals = [
            "llm:approve:TabTip", "llm:pin:TabTip", "llm:unlist:TabTip",
            "llm:approve:SearchHost", "llm:pin:SearchHost",
            "llm:revoke:PhoneExperienceHost", "llm:pin:PhoneExperienceHost", "llm:unlist:PhoneExperienceHost",
            "llm:unpin:KakaoTalk",
        ];
        let lists = [
            "llm:list:kill", "llm:list:services", "llm:list:startup_keep", "llm:list:kill_paths", "llm:list:pinned",
            "llm:add", "llm:pick", "llm:remove:kill:chrome", "llm:remove:kill:TabTip",
        ];
        // A closed startup folder is no list value to take out; a pinned app is in
        // its own section only.
        let never = ["llm:unlist:SearchHost", "llm:approve:KakaoTalk", "llm:revoke:KakaoTalk", "llm:pin:KakaoTalk"];
        for theme_mode in [theme::ThemeMode::Light, theme::ThemeMode::Dark] {
            for (w, h) in [(980.0, 820.0), (820.0, 600.0), (640.0, 360.0), (480.0, 320.0), (360.0, 300.0)] {
              for view in [llm::LlmView::Approvals, llm::LlmView::Lists] {
                let ctx = egui::Context::default();
                install_fonts(&ctx);
                let mut app = test_app();
                app.theme = theme_mode;
                app.tab = Tab::Res;
                app.llm.view = view;
                app.llm.snap.lock().unwrap().status = Some(status.clone());
                let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
                let m = run_headless_frame(&ctx, &mut app, &snap, w, h);
                // One half at a time: the other half's rows are not on the page.
                let (shown, hidden): (&[&str], &[&str]) = match view {
                    llm::LlmView::Approvals => (&approvals, &lists),
                    llm::LlmView::Lists => (&lists, &approvals),
                    llm::LlmView::Procs => unreachable!(),
                };
                for key in both.iter().chain(shown) {
                    assert!(m.buttons.iter().any(|(n, _)| n == key), "{view:?} {w}x{h}: {key} missing");
                }
                for key in hidden.iter().chain(&never) {
                    assert!(!m.buttons.iter().any(|(n, _)| n == key), "{view:?} {w}x{h}: {key} shown where it does not belong");
                }
                assert!(m.buttons.iter().all(|(n, _)| n.starts_with("llm:")), "{w}x{h}: other pages' buttons on 컴퓨터 자원 관리");
                assert!(m.overlaps.is_empty(), "{w}x{h}: {:?}", m.overlaps);
                let btns: Vec<_> = m.buttons.iter().filter(|(n, _)| !n.starts_with("llm:box:")).cloned().collect();
                for (i, (name, rect)) in btns.iter().enumerate() {
                    assert!(rect.min.x >= -1.0 && rect.max.x <= w + 1.0, "{theme_mode:?} {w}x{h}: {name} overflowed: {rect:?}");
                    assert!(rect.height() >= theme::Metrics::BTN_MIN_H - 0.5, "{w}x{h}: {name} too short");
                    assert!(rect.width() >= 36.0, "{w}x{h}: {name} too narrow: {rect:?}");
                    for (other, r2) in &btns[..i] {
                        assert!(!rect.intersects(*r2), "{w}x{h}: {name} overlaps {other}");
                    }
                }
                let tab = m.aux_buttons.iter().find(|(n, _)| n == "tab:res").expect("tab:res").1;
                assert!(tab.max.x <= w + 1.0, "{w}x{h}: tab:res overflowed");
                // The switch sits above the LLM 모드 card's buttons.
                let page = m.buttons.iter().find(|(n, _)| n == "llm:page:lists").unwrap().1;
                let on = m.buttons.iter().find(|(n, _)| n == "llm:on").unwrap().1;
                assert!(page.max.y <= on.min.y, "{view:?} {w}x{h}: the switch is not above the card");
              }
            }
        }

        // A long list (the shipped kill list has 67) lies on the page itself: no
        // scroll box of its own to wheel through inside the page's (user, 12-18 —
        // first it shrank to two rows, then two scroll bars had to move together).
        let mut long = llm::parse_status(llm::tests::SAMPLE).unwrap();
        long.lists.kill = (0..67).map(|i| llm::Entry { value: format!("app{i:02}"), note: String::new() }).collect();
        let long = Arc::new(long);
        for (w, h) in [(980.0, 820.0), (640.0, 360.0), (360.0, 300.0)] {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let mut app = test_app();
            app.tab = Tab::Res;
            app.llm.view = llm::LlmView::Lists;
            app.llm.snap.lock().unwrap().status = Some(long.clone());
            let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
            let m = run_headless_frame(&ctx, &mut app, &snap, w, h);
            let card = m.buttons.iter().find(|(n, _)| n == "llm:box:list").expect("llm:box:list").1;
            assert!(
                card.height() >= 67.0 * theme::Metrics::BTN_MIN_H,
                "{w}x{h}: the list card is {:.0} px — rows are in a box of their own",
                card.height()
            );
            let first = m.buttons.iter().find(|(n, _)| n == "llm:remove:kill:app00").unwrap().1;
            let last = m.buttons.iter().find(|(n, _)| n == "llm:remove:kill:app66").unwrap().1;
            assert!(last.min.y - first.min.y >= 66.0 * theme::Metrics::BTN_MIN_H, "{w}x{h}: rows overlap");
        }

        // Buttons send exactly one job each; nothing is sent while one runs.
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut app = test_app();
        app.tab = Tab::Res;
        app.llm.snap.lock().unwrap().status = Some(status.clone());
        let (tx, rx) = channel();
        app.llm.jobs = tx;
        click_llm(&ctx, &mut app, &snap, "llm:approve:TabTip");
        assert_eq!(rx.try_recv().ok(), Some(llm::Job::Approve("TabTip".into())));
        // Busy: every action is off until the worker reports the end.
        click_llm(&ctx, &mut app, &snap, "llm:revoke:PhoneExperienceHost");
        assert!(rx.try_recv().is_err(), "a second job was sent while one ran");
        app.llm.busy = None;
        click_llm(&ctx, &mut app, &snap, "llm:revoke:PhoneExperienceHost");
        assert_eq!(rx.try_recv().ok(), Some(llm::Job::Revoke("PhoneExperienceHost".into())));
        app.llm.busy = None;
        // [고정] pins the name; [목록에서 빼기] takes out the rule that matched it —
        // the wildcard one for PhoneExperienceHost, not its name (user, 12-18).
        click_llm(&ctx, &mut app, &snap, "llm:pin:TabTip");
        assert_eq!(
            rx.try_recv().ok(),
            Some(llm::Job::Add { list: llm::ListKind::Pinned, value: "TabTip".into(), note: String::new() })
        );
        app.llm.busy = None;
        click_llm(&ctx, &mut app, &snap, "llm:unlist:TabTip");
        assert_eq!(rx.try_recv().ok(), Some(llm::Job::Remove { list: llm::ListKind::Kill, value: "TabTip".into() }));
        app.llm.busy = None;
        click_llm(&ctx, &mut app, &snap, "llm:unlist:PhoneExperienceHost");
        assert_eq!(rx.try_recv().ok(), Some(llm::Job::Remove { list: llm::ListKind::Kill, value: "Phone*".into() }));
        app.llm.busy = None;
        click_llm(&ctx, &mut app, &snap, "llm:pin:PhoneExperienceHost");
        assert_eq!(
            rx.try_recv().ok(),
            Some(llm::Job::Add { list: llm::ListKind::Pinned, value: "PhoneExperienceHost".into(), note: String::new() })
        );
        app.llm.busy = None;
        click_llm(&ctx, &mut app, &snap, "llm:unpin:KakaoTalk");
        assert_eq!(rx.try_recv().ok(), Some(llm::Job::Remove { list: llm::ListKind::Pinned, value: "KakaoTalk".into() }));
        app.llm.busy = None;
        // 끄기 asks first; only the confirm button sends it.
        click_llm(&ctx, &mut app, &snap, "llm:off");
        assert_eq!(app.llm.confirm, Some(llm::Confirm::Off));
        assert!(rx.try_recv().is_err());
        click_llm(&ctx, &mut app, &snap, "llm:confirm");
        assert_eq!(rx.try_recv().ok(), Some(llm::Job::Off));
        assert_eq!(app.llm.confirm, None);
        app.llm.busy = None;
        // 추가: the box goes to the script as one value; a leading '-' never leaves the window.
        click_llm(&ctx, &mut app, &snap, "llm:page:lists");
        assert_eq!(app.llm.view, llm::LlmView::Lists);
        app.llm.input = "-Mode".into();
        click_llm(&ctx, &mut app, &snap, "llm:add");
        assert!(rx.try_recv().is_err());
        assert!(matches!(&app.llm.result, Some((false, _))));
        app.llm.input = "Some App".into();
        app.llm.note = "메모".into();
        click_llm(&ctx, &mut app, &snap, "llm:add");
        assert_eq!(
            rx.try_recv().ok(),
            Some(llm::Job::Add { list: llm::ListKind::Kill, value: "Some App".into(), note: "메모".into() })
        );
        app.llm.busy = None;
        click_llm(&ctx, &mut app, &snap, "llm:list:services");
        click_llm(&ctx, &mut app, &snap, "llm:remove:services:SysMain");
        assert_eq!(rx.try_recv().ok(), Some(llm::Job::Remove { list: llm::ListKind::Services, value: "SysMain".into() }));
        app.llm.busy = None;
        // 바뀐 설정 적용 carries the 켠 시각 it was opened for.
        click_llm(&ctx, &mut app, &snap, "llm:apply");
        assert_eq!(app.llm.confirm, Some(llm::Confirm::Apply("2026-12-18T11:06:12".into())));
        click_llm(&ctx, &mut app, &snap, "llm:confirm");
        assert_eq!(rx.try_recv().ok(), Some(llm::Job::Apply("2026-12-18T11:06:12".into())));
        app.llm.busy = None;
        // Turned off and on again elsewhere while the dialog was open: it closes unsent.
        click_llm(&ctx, &mut app, &snap, "llm:apply");
        assert!(app.llm.confirm.is_some());
        let mut again = (*status).clone();
        again.since = Some("2026-12-18T12:00:00".into());
        app.llm.snap.lock().unwrap().status = Some(Arc::new(again));
        let _ = run_frame_events(&ctx, &mut app, &snap, 980.0, 2400.0, vec![]);
        assert!(app.llm.confirm.is_none() && rx.try_recv().is_err(), "a stale dialog was left open or sent");
        app.llm.snap.lock().unwrap().status = Some(status.clone());
        // Right after a job ends, the state shown is from before it: locked until a newer read.
        click_llm(&ctx, &mut app, &snap, "llm:page:approvals");
        assert_eq!(app.llm.view, llm::LlmView::Approvals);
        app.llm.job_end = Some(std::time::Instant::now());
        app.llm.snap.lock().unwrap().read_started = Some(app.llm.job_end.unwrap() - std::time::Duration::from_millis(1));
        click_llm(&ctx, &mut app, &snap, "llm:approve:TabTip");
        assert!(rx.try_recv().is_err(), "acted on a state older than the last job");
        app.llm.snap.lock().unwrap().read_started = Some(std::time::Instant::now());
        click_llm(&ctx, &mut app, &snap, "llm:approve:TabTip");
        assert_eq!(rx.try_recv().ok(), Some(llm::Job::Approve("TabTip".into())));
        app.llm.busy = None;
        // Could not judge: no rows to approve, the reason instead.
        let mut unknown = (*status).clone();
        unknown.pending = None;
        unknown.pending_error = Some("x".into());
        app.llm.snap.lock().unwrap().status = Some(Arc::new(unknown));
        let m = run_frame_events(&ctx, &mut app, &snap, 980.0, 2400.0, vec![]);
        assert!(!m.buttons.iter().any(|(n, _)| n.starts_with("llm:approve:")), "rows shown for a list that could not be judged");
        app.llm.snap.lock().unwrap().status = Some(status.clone());
        // 끄기 not finished (review 2-1·2): 지금 정리 and 바뀐 설정 적용 send nothing;
        // [이대로 끄기] carries the 켠 시각 and 지난 끄기 시각 it showed.
        let mut pending = (*status).clone();
        pending.off_failed = vec!["BadSvc → auto + 시작 — x".into()];
        pending.off_tried = Some("2026-12-20T19:30:05".into());
        app.llm.snap.lock().unwrap().status = Some(Arc::new(pending.clone()));
        click_llm(&ctx, &mut app, &snap, "llm:reapply");
        click_llm(&ctx, &mut app, &snap, "llm:apply");
        assert!(rx.try_recv().is_err() && app.llm.confirm.is_none(), "정리·적용 ran while 끄기 was unfinished");
        click_llm(&ctx, &mut app, &snap, "llm:offforce");
        assert!(matches!(&app.llm.confirm, Some(llm::Confirm::OffForce { tried, .. }) if tried == "2026-12-20T19:30:05"));
        click_llm(&ctx, &mut app, &snap, "llm:confirm");
        assert_eq!(
            rx.try_recv().ok(),
            Some(llm::Job::OffForce { since: "2026-12-18T11:06:12".into(), tried: "2026-12-20T19:30:05".into() })
        );
        app.llm.busy = None;
        app.llm.snap.lock().unwrap().status = Some(status.clone());
        // 켜기 is off while LLM 모드 is on; a window without admin rights acts on nothing.
        let mut off = (*status).clone();
        off.elevated = false;
        app.llm.snap.lock().unwrap().status = Some(Arc::new(off));
        for name in ["llm:off", "llm:reapply", "llm:approve:TabTip"] {
            click_llm(&ctx, &mut app, &snap, name);
            assert!(rx.try_recv().is_err() && app.llm.confirm.is_none(), "{name} acted without admin");
        }
        // ...but a pin is a list edit, and list edits need no admin rights.
        click_llm(&ctx, &mut app, &snap, "llm:pin:TabTip");
        assert_eq!(
            rx.try_recv().ok(),
            Some(llm::Job::Add { list: llm::ListKind::Pinned, value: "TabTip".into(), note: String::new() })
        );
    }

    /// Pure wrapping planner must fit every row within `avail_w` for 1..=8 modes
    /// (+ StopAll = 2..=9 buttons) across widths 360..=1920.
    #[test]
    fn mode_grid_wrapping_fits_for_1_to_8_modes() {
        let widths = [320.0, 360.0, 420.0, 480.0, 560.0, 640.0, 740.0, 820.0, 980.0, 1280.0, 1920.0];
        for modes_count in 1..=8usize {
            let total = modes_count + 1; // modes + 전체 정지
            for &w in &widths {
                let gap = if w < 420.0 { 4.0 } else { 6.0 };
                let min_w = if w < 420.0 { 96.0 } else { 104.0 };
                let plan = plan_button_grid(total, w, min_w, 150.0, gap);
                assert!(!plan.rows.is_empty());
                assert_eq!(
                    plan.rows.iter().sum::<usize>(),
                    total,
                    "modes={modes_count} w={w}: row counts {:?} != total {total}",
                    plan.rows
                );
                assert!(plan.btn_w > 0.0);
                for &row_len in &plan.rows {
                    assert!(row_len >= 1 && row_len <= plan.cols);
                    let row_w =
                        (row_len as f32) * plan.btn_w + ((row_len.saturating_sub(1)) as f32) * gap;
                    assert!(
                        row_w <= w + 0.01,
                        "modes={modes_count} w={w}: row_len={row_len} btn_w={} gap={gap} -> row_w={row_w} > {w}",
                        plan.btn_w
                    );
                }
            }
        }
        // Wide viewport fits all 9 buttons (8 modes + StopAll) in one row.
        let wide = plan_button_grid(9, 1920.0, 104.0, 150.0, 6.0);
        assert_eq!(wide.rows, vec![9]);
        // Narrow phone viewport wraps 9 buttons across multiple rows.
        let narrow = plan_button_grid(9, 320.0, 96.0, 150.0, 4.0);
        assert!(narrow.rows.len() >= 3, "expected >=3 rows at 320px, got {:?}", narrow.rows);
    }

    /// Log line classification and display-only filtering tested against verbatim
    /// action-script and `logs\gui-action.log` formats without mutating the source log buffer.
    #[test]
    fn log_classification_and_filtering_preserve_original_buffer() {
        let samples: Vec<String> = vec![
            "준비됨. 모드를 고르거나 앱을 개별로 켜고 끄세요.".into(),
            ">> 스튜디오 모드 요청".into(),
            "=== 스튜디오 모드 로 전환 ===".into(),
            "--- start comfyui --- (operation 18e63bca7e618830)".into(),
            "    UAC 창이 뜨면 [예]를 눌러 주세요".into(),
            "종료: 중지 요청으로 취소됨".into(),
            "=== 전체 정지 완료 ===".into(),
            "== Web UI 시작 12.3초 ==".into(),
            "    ... ComfyUI 대기 15초".into(),
            "    OK ComfyUI 준비됨".into(),
            "    OK ComfyUI 정지됨".into(),
            "=== 스튜디오 모드 준비 완료 ===".into(),
            "[실패] ComfyUI 기동 시간 초과".into(),
            "[경고] Web UI 포트 응답 지연".into(),
            "[거부] 설정 파일이 바뀌었습니다".into(),
            "[cancellation-unconfirmed] Web UI 정지 미확인".into(),
            "종료: 정지를 확인하지 못했습니다 (cancellation-unconfirmed)".into(),
            "종료: 서비스가 시작되지 않았습니다".into(),
            "    berth 데몬에 연결할 수 없음 — 이 엔진을 정지할 수 있는 것은 berthd 뿐입니다".into(),
            "  ComfyUI — 포트는 닫혔습니다. berthd가 안전 경계를 확인할 수 없었으므로 정지 완료로 단정하지 않습니다".into(),
            "wait gui-comfyui-1 — 취소를 확인하지 못했습니다 (cancellation-unconfirmed)".into(),
            "unknown mode: nosuch".into(),
            "gate: GATE_OP missing".into(),
            "collect comfyui — 작업 기록 실패: access denied".into(),
            "collect comfyui — 남은 엔진 프로세스 1234".into(),
            "=== 전체 정지 완료되지 않음 ===".into(),
            "  berth PID 29196 (running)".into(),
        ];
        let snapshot_before = samples.clone();

        // Info (0..=5, 7)
        for i in [0, 1, 2, 3, 4, 5, 7] {
            assert_eq!(classify_log_line(&samples[i]), LogKind::Info, "idx={i}: {}", samples[i]);
        }
        // Other (8, 26)
        assert_eq!(classify_log_line(&samples[8]), LogKind::Other);
        assert_eq!(classify_log_line(&samples[26]), LogKind::Other);
        // Done (6, 9..=11) — strictly verified success-only lines
        for i in [6, 9, 10, 11] {
            assert_eq!(classify_log_line(&samples[i]), LogKind::Done, "idx={i}: {}", samples[i]);
        }
        // Error (12..=25)
        for i in 12..=25 {
            assert_eq!(classify_log_line(&samples[i]), LogKind::Error, "idx={i}: {}", samples[i]);
        }

        assert_eq!(filter_log_lines(&samples, LogFilter::All).len(), samples.len());
        let errors = filter_log_lines(&samples, LogFilter::Error);
        assert_eq!(errors.len(), 14);
        assert_eq!(errors.last().copied(), Some("=== 전체 정지 완료되지 않음 ==="));
        assert_eq!(
            filter_log_lines(&samples, LogFilter::Done),
            vec![
                "=== 전체 정지 완료 ===",
                "    OK ComfyUI 준비됨",
                "    OK ComfyUI 정지됨",
                "=== 스튜디오 모드 준비 완료 ===",
            ]
        );
        assert_eq!(
            filter_log_lines(&samples, LogFilter::Info),
            vec![
                "준비됨. 모드를 고르거나 앱을 개별로 켜고 끄세요.",
                ">> 스튜디오 모드 요청",
                "=== 스튜디오 모드 로 전환 ===",
                "--- start comfyui --- (operation 18e63bca7e618830)",
                "    UAC 창이 뜨면 [예]를 눌러 주세요",
                "종료: 중지 요청으로 취소됨",
                "== Web UI 시작 12.3초 ==",
            ]
        );
        assert_eq!(samples, snapshot_before, "filtering must never mutate the log buffer");
    }

    #[test]
    fn stop_all_summary_matches_action_result_and_log_kind() {
        let done = stop_all_summary(true);
        assert_eq!(done, "=== 전체 정지 완료 ===");
        assert_eq!(classify_log_line(done), LogKind::Done);

        let unconfirmed = stop_all_summary(false);
        assert_eq!(unconfirmed, "=== 전체 정지 완료되지 않음 ===");
        assert_eq!(classify_log_line(unconfirmed), LogKind::Error);

        // Only the exact line counts (surrounding spaces are trimmed); anything appended
        // falls back to the generic `===` rule instead of claiming success.
        assert_eq!(classify_log_line("  === 전체 정지 완료 ===  "), LogKind::Done);
        assert_eq!(classify_log_line("=== 전체 정지 완료 === 추가"), LogKind::Info);
    }

    /// Verify Berth badge text/tone, warning banner visibility, and berthd row label
    /// across the full 3x3 matrix of `cli` x `elevated` (`Some(true)/Some(false)/None`).
    #[test]
    fn berth_display_covers_all_cli_and_elevated_combinations() {
        let states = [Some(true), Some(false), None];
        for cli in states {
            for elevated in states {
                let mut snap = Snapshot::default();
                // The action script sets `berthd.up` and `cli` from the same CLI check.
                if let Some(v) = cli {
                    snap.running.insert("berthd", v);
                }
                snap.cli = cli;
                snap.elevated = elevated;

                let (tone, short, full) =
                    berth_badge_info(snap.service_state("berthd"), snap.cli, snap.elevated);
                let banner = show_berth_warning_banner(&snap);

                match (cli, elevated) {
                    (Some(true), _) => {
                        assert_eq!(tone, BerthBadgeTone::Info);
                        assert_eq!(full, "Berth 연결됨");
                        assert_eq!(short, "Berth 연결됨");
                        assert!(!banner);
                    }
                    (Some(false), Some(true)) => {
                        assert_eq!(tone, BerthBadgeTone::Neutral);
                        assert_eq!(short, "Berth 연결 안 됨");
                        assert_eq!(full, "Berth 연결 안 됨 — 꺼져 있거나 응답 없음");
                        assert!(!banner, "elevated=true must not show low-integrity warning banner");
                    }
                    (Some(false), Some(false)) | (Some(false), None) => {
                        assert_eq!(tone, BerthBadgeTone::Warn);
                        assert_eq!(short, "Berth 연결 안 됨");
                        assert_eq!(full, "Berth 연결 안 됨 — 권한 때문에 실행 여부 확인 불가");
                        assert!(banner, "cli=false & elevated!=true must show warning banner");
                    }
                    (None, _) => {
                        assert_eq!(tone, BerthBadgeTone::Neutral);
                        assert_eq!(full, "Berth 확인 중");
                        assert!(!banner);
                    }
                }
            }
        }

        // `berthd` row never claims "꺼짐" on `Some(false)`; other services still show "○ 꺼짐".
        assert_eq!(service_status_label("berthd", Some(true)), "● 실행 중");
        assert_eq!(service_status_label("berthd", Some(false)), "○ 연결 안 됨");
        assert_eq!(service_status_label("berthd", None), "? 확인 불가");
        assert_eq!(service_status_label("comfyui", Some(false)), "○ 꺼짐");
    }

    /// Verify action button heights >= 30px (including `restart_admin`),
    /// auxiliary bar control heights >= 24px across all 6 viewports,
    /// `Berth 상세` filter reset in both open/collapsed log states,
    /// and WCAG AA >= 4.5:1 contrast on Light/Dark primary active mode buttons.
    #[test]
    fn button_heights_berth_detail_filter_and_dark_contrast() {
        let mut snap = Snapshot::default();
        for s in services() {
            snap.running.insert(s.id, false);
        }
        snap.cli = Some(false);
        snap.elevated = Some(false);
        snap.update_mode();

        let viewports = [
            (980.0, 820.0),
            (820.0, 600.0),
            (850.0, 380.0),
            (640.0, 360.0),
            (480.0, 320.0),
            (360.0, 300.0),
        ];
        for (w, h) in viewports {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let mut app = test_app();
            app.busy = true;
            app.mode_now = Some(("스튜디오 모드", std::time::Instant::now()));
            let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
            let m = run_headless_frame(&ctx, &mut app, &snap, w, h);

            assert!(
                m.buttons.iter().any(|(n, _)| n == "restart_admin"),
                "{w}x{h}: restart_admin button must render when cli=false & elevated=false"
            );
            for (name, rect) in &m.buttons {
                assert!(
                    rect.height() >= 30.0 - 0.5,
                    "{w}x{h}: action button '{name}' shorter than 30px: {:.1}",
                    rect.height()
                );
            }
            assert!(
                m.aux_buttons.len() >= 9,
                "{w}x{h}: expected >=9 aux controls (theme + log bar), got {}",
                m.aux_buttons.len()
            );
            for (name, rect) in &m.aux_buttons {
                assert!(
                    rect.height() >= 24.0 - 0.5,
                    "{w}x{h}: aux button '{name}' shorter than 24px: {:.1}",
                    rect.height()
                );
            }
            assert!(
                m.overlaps.is_empty(),
                "{w}x{h} (cli=false, elevated=false): unexpected overlaps {:?}",
                m.overlaps
            );
        }

        // Opening Berth detail resets filter to All whether log is open or collapsed.
        let mut app = test_app();
        app.log_open = true;
        app.show_berth = false;
        app.log_filter = LogFilter::Error;
        app.toggle_berth_detail();
        assert!(app.log_open && app.show_berth && app.log_filter == LogFilter::All);
        app.toggle_berth_detail();
        assert!(!app.show_berth);

        app.log_open = false;
        app.log_filter = LogFilter::Done;
        app.toggle_berth_detail();
        assert!(app.log_open && app.show_berth && app.log_filter == LogFilter::All);

        // WCAG relative luminance contrast ratio check (>= 4.5:1 on both Light & Dark active mode).
        let rel_lum = |c: egui::Color32| -> f64 {
            let lin = |u: u8| {
                let s = (u as f64) / 255.0;
                if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
        };
        let contrast = |a: egui::Color32, b: egui::Color32| -> f64 {
            let (l1, l2) = (rel_lum(a), rel_lum(b));
            (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
        };
        for (label, pal) in [("LIGHT", &theme::LIGHT), ("DARK", &theme::DARK)] {
            let cr = contrast(pal.primary_bg, pal.primary_fg);
            assert!(cr >= 4.5, "{label} active mode contrast {cr:.2}:1 < 4.5:1");
        }
        let dark_dis = contrast(theme::DARK.btn_disabled_bg, theme::DARK.btn_disabled_fg);
        assert!(dark_dis >= 4.5, "DARK disabled button contrast {dark_dis:.2}:1 < 4.5:1");
    }

    /// Regression test for earlier layout review findings #1~#3:
    /// - 8 modes with long labels + 10 services with long names
    /// - Current shipped config with long Korean log lines when log bar is collapsed
    /// Across 17 viewports (1920x1080 .. 360x300 and 360x640), zero buttons may
    /// overflow horizontally and zero left/right overlaps may occur in header,
    /// log bar (expanded or collapsed), or narrow service rows.
    #[test]
    fn long_names_and_8_modes_never_overflow_or_overlap() {
        let modes_8 = [
            ModeItem { id: "studio", label: "스튜디오 모드", short: "스튜디오", desc: "ComfyUI + Ollama + Web UI — 이미지 작업", active: false },
            ModeItem { id: "art", label: "그림 모드", short: "그림", desc: "Forge Neo 만 — 그림 UI (7860)", active: false },
            ModeItem { id: "llm", label: "LLM 서버 모드", short: "LLM", desc: "로컬 LLM 서버가 카드 전체 — 채팅", active: false },
            ModeItem { id: "vllm", label: "vLLM 32B 모델 모드", short: "vLLM", desc: "vLLM 서버만 — 카드 전체를 씀 (긴 설명 줄바꿈 시험)", active: false },
            ModeItem { id: "voice", label: "음성 받아쓰기·읽기 모드", short: "음성", desc: "Whisper + Kokoro — CPU 파이프라인", active: true },
            ModeItem { id: "npu", label: "NPU 비서 모드", short: "NPU", desc: "LFM2 on NPU", active: false },
            ModeItem { id: "night", label: "야간 일괄 작업 모드", short: "야간", desc: "대기열 일괄 처리", active: false },
            ModeItem { id: "minimal", label: "최소 모드", short: "최소", desc: "Berth 데몬만 — GPU 비움", active: false },
        ];
        let svcs_10 = [
            ServiceItem { id: "berthd", name: "Berth 데몬", note: "GPU 임대 중재 · 관리자", warn: None, port: None, on: Some(true) },
            ServiceItem { id: "comfyui", name: "ComfyUI", note: "Anima 그림 · 8188", warn: None, port: Some(8188), on: Some(false) },
            ServiceItem { id: "ollama", name: "Ollama", note: "vision model · 11434", warn: None, port: Some(11434), on: Some(false) },
            ServiceItem { id: "workshop", name: "Web UI", note: "project web UI · 8765", warn: None, port: Some(8765), on: Some(false) },
            ServiceItem { id: "llm", name: "Local LLM Server", note: "OpenAI-compatible chat · 8080", warn: None, port: Some(8080), on: Some(false) },
            ServiceItem { id: "forge", name: "Forge Neo", note: "그림 UI · 7860", warn: Some("ComfyUI와 VRAM을 나눠 씁니다 (동시 사용 불가)"), port: Some(7860), on: Some(false) },
            ServiceItem { id: "vllm", name: "vLLM (32B 모델 서버)", note: "OpenAI 호환 · 긴 이름 시험용", warn: None, port: Some(8100), on: Some(false) },
            ServiceItem { id: "tts", name: "음성 합성 (Kokoro TTS)", note: "CPU 파이프라인", warn: Some("CPU 8스레드를 씁니다"), port: Some(8200), on: Some(true) },
            ServiceItem { id: "asr", name: "받아쓰기 (Whisper large-v3)", note: "CPU", warn: None, port: Some(8300), on: Some(true) },
            ServiceItem { id: "npu", name: "NPU 비서 (LFM2 OpenVINO)", note: "Intel NPU", warn: None, port: Some(8400), on: Some(false) },
        ];
        let long_lines = [
            "[실패] 설정 파일이 GPU 모드 창을 연 뒤에 바뀌었습니다 — 아무것도 시작·정지하지 않습니다. 창을 닫고 다시 여세요.",
            "=== 최소 모드 준비되지 않음: berthd (시작 실패) ===",
            "  [주의] ComfyUI (227 MiB) 가 지금 GPU 를 쓰고 있습니다",
        ];
        let viewports = [
            (1920.0, 1080.0),
            (1280.0, 720.0),
            (980.0, 820.0),
            (900.0, 700.0),
            (820.0, 600.0),
            (760.0, 700.0),
            (700.0, 820.0),
            (680.0, 700.0),
            (679.0, 700.0),
            (600.0, 700.0),
            (580.0, 700.0),
            (579.0, 700.0),
            (520.0, 640.0),
            (850.0, 380.0),
            (640.0, 360.0),
            (600.0, 400.0),
            (480.0, 320.0),
            (360.0, 300.0),
            (360.0, 640.0),
        ];
        let snap = comic_snapshot();
        // Custom-mix snapshot ("○ 사용자 조합") to verify header `mode_took`
        // never overlaps the title/subtitle even with long mode names (579..700px).
        let mut custom_snap = Snapshot::default();
        for s in services() {
            custom_snap.running.insert(s.id, matches!(s.id, "berthd" | "comfyui"));
        }
        custom_snap.cli = Some(true);
        custom_snap.elevated = Some(true);
        custom_snap.update_mode();
        assert_eq!(custom_snap.mode, None);
        assert!(custom_snap.states_known());

        // 로컬 AI 모델 page (the resident buttons live on 시스템 웹, except the
        // `tab: "local"` ones pinned at the bottom of this page).
        let expected_stress_btns = modes_8.len() + 1 + svcs_10.len() * 2 + local_count(shipped_items()) * 3;

        // 1) Stress config (8 long modes + 10 long services) & 2) Shipped config
        // Reuse one `egui::Context` per viewport so `install_fonts` only parses
        // system fonts once per viewport.
        for &(w, h) in &viewports {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            for (tag, cur_snap) in [("studio", &snap), ("custom", &custom_snap)] {
                for busy in [false, true] {
                    for log_open in [true, false] {
                        for line in long_lines {
                            let mut app = test_app();
                            app.log_open = log_open;
                            app.log.push(line.to_string());
                            app.mode_took = Some(("음성 받아쓰기·읽기 모드", 145.2));
                            if busy {
                                app.busy = true;
                                app.mode_now = Some(("음성 받아쓰기·읽기 모드", std::time::Instant::now()));
                            }
                            let _ = run_headless_frame_with(&ctx, &mut app, cur_snap, &modes_8, &svcs_10, w, h);
                            let m = run_headless_frame_with(&ctx, &mut app, cur_snap, &modes_8, &svcs_10, w, h);

                            assert_eq!(m.buttons.len(), expected_stress_btns);
                            for (name, rect) in &m.buttons {
                                assert!(
                                    rect.min.x >= -1.0 && rect.max.x <= w + 1.0,
                                    "stress {tag} busy={busy} log_open={log_open} {w}x{h}: btn '{name}' overflow {rect:?}"
                                );
                                assert!(
                                    rect.height() >= theme::Metrics::BTN_MIN_H - 0.5,
                                    "stress {tag} busy={busy} log_open={log_open} {w}x{h}: btn '{name}' too short {:.1}",
                                    rect.height()
                                );
                            }
                            assert!(
                                m.overlaps.is_empty(),
                                "stress {tag} busy={busy} log_open={log_open} {w}x{h} line='{line}': {:?}",
                                m.overlaps
                            );
                        }
                    }
                }
            }

            // Shipped config with collapsed/expanded log bar & long real log lines
            for log_open in [true, false] {
                for line in long_lines {
                    let mut app = test_app();
                    app.log_open = log_open;
                    app.log.push(line.to_string());
                    let _ = run_headless_frame(&ctx, &mut app, &snap, w, h);
                    let m = run_headless_frame(&ctx, &mut app, &snap, w, h);
                    assert!(
                        m.overlaps.is_empty(),
                        "shipped log_open={log_open} {w}x{h} line='{line}': {:?}",
                        m.overlaps
                    );
                }
            }
        }
    }

    #[test]
    fn pc_to_phone_shrink_clamps_bottom_log_panel() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut app = test_app();
        let snap = comic_snapshot();

        // Start on PC (980x820) so egui stores the PC log height, then shrink to 640x360.
        let _ = run_headless_frame(&ctx, &mut app, &snap, 980.0, 820.0);
        let m_pc = run_headless_frame(&ctx, &mut app, &snap, 980.0, 820.0);
        assert!(m_pc.log.height() >= 200.0, "PC log height: {:.1}", m_pc.log.height());

        let _ = run_headless_frame(&ctx, &mut app, &snap, 640.0, 360.0);
        let m_p = run_headless_frame(&ctx, &mut app, &snap, 640.0, 360.0);
        assert!(
            m_p.log.height() <= 140.0,
            "640x360 log panel stayed too tall after shrink: {:.1}px",
            m_p.log.height()
        );
        assert!(
            360.0 - m_p.head.height() - m_p.log.height() >= 130.0,
            "640x360 central area starved after shrink: head={:.1}, log={:.1}",
            m_p.head.height(),
            m_p.log.height()
        );
    }
}
