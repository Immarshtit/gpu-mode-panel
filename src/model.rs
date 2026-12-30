//! The service registry and the mode definitions.
//!
//! Everything the GUI can do is one of these services. A mode is just a set of
//! them, so "switch mode" and "toggle one app" are the same operation with a
//! different target set.
//!
//! The definitions live in `config\stack.json` (example: `config\stack.example.json`),
//! which the action script reads too, so adding an engine or a mode is one block
//! in one file instead of edits in two languages. The file is read once at start.
//! A copy of it is compiled in: when the file is missing or invalid the window
//! still opens with that copy and says so, but the action script refuses to act,
//! so a broken file can never make the two sides disagree silently.

use serde::Deserialize;
use std::collections::HashSet;
use std::sync::OnceLock;

/// Environment variable with an explicit config file path.
pub const ENV_CONFIG: &str = "GPU_MODE_PANEL_CONFIG";

/// The config file: `GPU_MODE_PANEL_CONFIG`, else `<root>\config\stack.json`.
pub fn config_path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        // Unit tests read the shipped example as "the file".
        if cfg!(test) {
            return format!(r"{}\config\stack.example.json", env!("CARGO_MANIFEST_DIR"));
        }
        std::env::var(ENV_CONFIG)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| crate::os::under_root(r"config\stack.json"))
    })
}

/// The shipped example, compiled in as the fallback when the file is missing or invalid.
pub(crate) const BUILTIN: &str = include_str!("../config/stack.example.json");

#[derive(Debug)]
pub struct Service {
    pub id: &'static str,
    pub name: &'static str,
    pub note: &'static str,
    pub port: Option<u16>,
    /// `berthd` (the daemon), `berth` (a Berth engine) or `direct` (a plain
    /// process). Only the action script acts on it; the GUI shows the data.
    #[allow(dead_code)]
    pub kind: &'static str,
    /// Shown in the UI as a caution when the service is not lease-managed.
    pub warn: Option<&'static str>,
}

#[derive(Debug)]
pub struct ModeDef {
    pub id: &'static str,
    pub label: &'static str,
    pub short: &'static str,
    pub desc: &'static str,
    pub services: Vec<&'static str>,
    priority: i64,
    on: Vec<&'static str>,
    off: Vec<&'static str>,
}

/// An LLM API the window can show the state of. Holds the NAME of the
/// environment variable with the key, never the key.
#[derive(Debug)]
#[allow(dead_code)]
pub struct Api {
    pub id: &'static str,
    pub name: &'static str,
    pub note: &'static str,
    pub base_url: &'static str,
    pub health: Option<&'static str>,
    pub key_env: Option<&'static str>,
}

#[derive(Debug)]
pub struct Registry {
    pub services: Vec<Service>,
    pub modes: Vec<ModeDef>,
    #[allow(dead_code)]
    pub apis: Vec<Api>,
    /// Why the file was not used, when the built-in copy stands in for it.
    pub error: Option<String>,
    /// `<length>-<mtime in 100 ns since 1970>` of the file this registry was read
    /// from (None for the built-in copy). Sent with every start/stop/mode as
    /// `-ConfigStamp`, so the script refuses to act on a file that changed after
    /// the window loaded it.
    pub stamp: Option<String>,
}

// ---------------------------------------------------------------- raw file shape

#[derive(Deserialize)]
struct RawFile {
    schema: i64,
    services: Vec<RawService>,
    modes: Vec<RawMode>,
    #[serde(default)]
    apis: Vec<RawApi>,
}

#[derive(Deserialize)]
struct RawService {
    id: String,
    name: String,
    #[serde(default)]
    note: String,
    kind: String,
    #[serde(default)]
    port: i64,
    #[serde(default)]
    berth_as: Option<String>,
    #[serde(default)]
    stop: Option<String>,
    #[serde(default)]
    launcher: Option<String>,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    warn: Option<String>,
    // Read only by the action script, but checked here too so both sides accept
    // exactly the same files.
    #[serde(default)]
    health: Option<String>,
    // Type-checked by serde only (an array of strings / a string).
    #[serde(default)]
    #[allow(dead_code)]
    args: Option<Vec<String>>,
    #[serde(default)]
    wait_secs: Option<i64>,
    #[serde(default)]
    #[allow(dead_code)]
    record_tree: Option<String>,
}

#[derive(Deserialize)]
struct RawMode {
    id: String,
    label: String,
    short: String,
    #[serde(default)]
    desc: String,
    services: Vec<String>,
    detect: RawDetect,
}

#[derive(Deserialize)]
struct RawDetect {
    priority: i64,
    #[serde(default)]
    on: Vec<String>,
    #[serde(default)]
    off: Vec<String>,
}

#[derive(Deserialize)]
struct RawApi {
    id: String,
    name: String,
    #[serde(default)]
    note: String,
    base_url: String,
    #[serde(default)]
    health: Option<String>,
    #[serde(default)]
    key_env: Option<String>,
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn leak_opt(s: Option<String>) -> Option<&'static str> {
    s.filter(|v| !v.trim().is_empty()).map(leak)
}

fn is_id(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn is_env_name(s: &str) -> bool {
    let mut cs = s.chars();
    matches!(cs.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn nonempty(v: &Option<String>) -> bool {
    v.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
}

/// Parse and check one config text. An action script that reads the same file
/// should apply the same rules; `gpu-mode-panel.exe --check-config <path>` lets
/// a parity test feed both sides the same mutated files.
pub fn parse(text: &str) -> Result<Registry, String> {
    let raw: RawFile = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("JSON 오류: {e}"))?;
    if raw.schema != 1 {
        return Err(format!("schema {} 는 모릅니다 (1 만 지원)", raw.schema));
    }
    if raw.services.is_empty() || raw.modes.is_empty() {
        return Err("services 와 modes 가 비어 있으면 안 됩니다".into());
    }

    let mut ids = HashSet::new();
    for s in &raw.services {
        if !is_id(&s.id) {
            return Err(format!("서비스 id '{}' 는 소문자·숫자·_·- 만 됩니다", s.id));
        }
        if !ids.insert(s.id.clone()) {
            return Err(format!("서비스 id '{}' 가 두 번 있습니다", s.id));
        }
        if s.name.trim().is_empty() {
            return Err(format!("서비스 '{}' 의 name 이 비었습니다", s.id));
        }
        if (s.id == "berthd") != (s.kind == "berthd") {
            // The GUI and the script both special-case the id; kind must agree.
            return Err(format!("id 'berthd' 와 kind berthd 는 짝이어야 합니다 ('{}' / '{}')", s.id, s.kind));
        }
        match s.kind.as_str() {
            "berthd" => {
                if s.port != 0 {
                    // berthd lives on a socket; a port would make the GUI and the
                    // script judge it differently.
                    return Err("berthd 의 port 는 0 이거나 없어야 합니다".into());
                }
            }
            "berth" => {
                // The engine command lives in berth.toml (`start`); `launcher` is
                // not run for a Berth engine, so it is not required.
                if !nonempty(&s.berth_as) || !nonempty(&s.signature) {
                    return Err(format!("서비스 '{}' (berth) 에 berth_as·signature 가 필요합니다", s.id));
                }
            }
            "direct" => {
                // A plain process IS started from its launcher.
                if !nonempty(&s.launcher) || !nonempty(&s.signature) {
                    return Err(format!("서비스 '{}' (direct) 에 launcher·signature 가 필요합니다", s.id));
                }
                match s.stop.as_deref() {
                    Some("owned") | Some("port") => {}
                    _ => return Err(format!("서비스 '{}' (direct) 의 stop 은 owned 또는 port", s.id)),
                }
            }
            other => return Err(format!("서비스 '{}' 의 kind '{other}' 는 모릅니다 (berthd/berth/direct)", s.id)),
        }
        if s.kind != "berthd" && !(1..=65535).contains(&s.port) {
            return Err(format!("서비스 '{}' 의 port 가 1~65535 가 아닙니다", s.id));
        }
        if let Some(h) = s.health.as_deref().filter(|h| !h.is_empty()) {
            if !(h.starts_with("http://") || h.starts_with("https://")) {
                return Err(format!("서비스 '{}' 의 health 는 http(s):// 로 시작해야 합니다", s.id));
            }
        }
        if let Some(w) = s.wait_secs {
            if !(1..=3600).contains(&w) {
                return Err(format!("서비스 '{}' 의 wait_secs 는 1~3600 이어야 합니다", s.id));
            }
        }
    }
    if !ids.contains("berthd") {
        return Err("id 'berthd' (kind berthd) 서비스가 꼭 있어야 합니다".into());
    }

    let mut mode_ids = HashSet::new();
    let mut priorities = HashSet::new();
    for m in &raw.modes {
        if !is_id(&m.id) {
            return Err(format!("모드 id '{}' 는 소문자·숫자·_·- 만 됩니다", m.id));
        }
        if !mode_ids.insert(m.id.clone()) {
            return Err(format!("모드 id '{}' 가 두 번 있습니다", m.id));
        }
        if m.label.trim().is_empty() || m.short.trim().is_empty() {
            return Err(format!("모드 '{}' 의 label·short 가 비었습니다", m.id));
        }
        if !m.services.iter().any(|s| s == "berthd") {
            // A mode switch never stops the arbiter, so every mode says it wants it.
            return Err(format!("모드 '{}' 의 services 에 berthd 가 있어야 합니다", m.id));
        }
        if m.detect.off.iter().any(|s| s == "*") && m.detect.off.len() != 1 {
            return Err(format!("모드 '{}' 의 detect.off 에 \"*\" 는 혼자만 씁니다", m.id));
        }
        let is_star = |s: &String| s == "*";
        for s in m.services.iter().chain(&m.detect.on).chain(m.detect.off.iter().filter(|s| !is_star(s))) {
            if !ids.contains(s) {
                return Err(format!("모드 '{}' 가 없는 서비스 '{s}' 를 가리킵니다", m.id));
            }
        }
        if m.detect.on.iter().chain(&m.detect.off).any(|s| s == "berthd") {
            return Err(format!("모드 '{}' 의 detect 에 berthd 를 쓰지 않습니다", m.id));
        }
        if m.detect.on.is_empty() && m.detect.off.is_empty() {
            return Err(format!("모드 '{}' 의 detect 가 비어 있으면 항상 맞습니다", m.id));
        }
        if !priorities.insert(m.detect.priority) {
            return Err(format!("detect.priority {} 가 두 번 있습니다", m.detect.priority));
        }
    }

    // 전체 정지 runs `-Action mode -Target minimal`, so that mode must exist and mean
    // "nothing but the daemon".
    match raw.modes.iter().find(|m| m.id == "minimal") {
        Some(m) if m.services == ["berthd"] => {}
        Some(_) => return Err("모드 'minimal' 의 services 는 [\"berthd\"] 하나여야 합니다 (전체 정지가 씀)".into()),
        None => return Err("모드 'minimal' 이 꼭 있어야 합니다 (전체 정지가 씀)".into()),
    }

    let mut api_ids = HashSet::new();
    for a in &raw.apis {
        if !is_id(&a.id) || !api_ids.insert(a.id.clone()) {
            return Err(format!("API id '{}' 가 잘못됐거나 두 번 있습니다", a.id));
        }
        if a.name.trim().is_empty() {
            return Err(format!("API '{}' 의 name 이 비었습니다", a.id));
        }
        if a.base_url.chars().any(|c| {
            c.is_whitespace() || c.is_control() || r#"&|^%"'<>;`"#.contains(c)
        }) {
            return Err(format!("API '{}' 의 base_url 에 허용되지 않는 문자가 있습니다", a.id));
        }
        if !(a.base_url.starts_with("http://") || a.base_url.starts_with("https://")) {
            return Err(format!("API '{}' 의 base_url 은 http(s):// 로 시작해야 합니다", a.id));
        }
        if let Some(k) = a.key_env.as_deref().filter(|k| !k.is_empty()) {
            if !is_env_name(k) {
                return Err(format!("API '{}' 의 key_env 는 환경 변수 이름이어야 합니다 (값을 쓰지 마세요)", a.id));
            }
        }
    }

    // "off": ["*"] = every service except the daemon and the mode's own `on`, so a
    // mode like 최소 stays right when an engine is added later.
    let all_ids: Vec<String> = raw.services.iter().map(|s| s.id.clone()).collect();
    let mut raw = raw;
    for m in &mut raw.modes {
        if m.detect.off.iter().any(|s| s == "*") {
            m.detect.off = all_ids
                .iter()
                .filter(|id| *id != "berthd" && !m.detect.on.contains(id))
                .cloned()
                .collect();
        }
    }

    Ok(Registry {
        services: raw
            .services
            .into_iter()
            .map(|s| Service {
                id: leak(s.id),
                name: leak(s.name),
                note: leak(s.note),
                port: u16::try_from(s.port).ok().filter(|p| *p > 0),
                kind: leak(s.kind),
                warn: leak_opt(s.warn),
            })
            .collect(),
        modes: raw
            .modes
            .into_iter()
            .map(|m| ModeDef {
                id: leak(m.id),
                label: leak(m.label),
                short: leak(m.short),
                desc: leak(m.desc),
                services: m.services.into_iter().map(leak).collect(),
                priority: m.detect.priority,
                on: m.detect.on.into_iter().map(leak).collect(),
                off: m.detect.off.into_iter().map(leak).collect(),
            })
            .collect(),
        apis: raw
            .apis
            .into_iter()
            .map(|a| Api {
                id: leak(a.id),
                name: leak(a.name),
                note: leak(a.note),
                base_url: leak(a.base_url),
                health: leak_opt(a.health),
                key_env: leak_opt(a.key_env),
            })
            .collect(),
        error: None,
        stamp: None,
    })
}

/// The file's current stamp (see `Registry::stamp`), or None if it cannot be read.
/// The script computes the same string from `Length` and `LastWriteTimeUtc`.
pub fn stamp_of(path: &str) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let since = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("{}-{}", meta.len(), since.as_nanos() / 100))
}

/// Read and check one config file: what the window does at start, and what
/// `gpu-mode-panel.exe --check-config <path>` prints.
pub fn load_file(path: &str) -> Result<Registry, String> {
    // Stamp before and after the read, so a file saved mid-read is not paired
    // with the wrong stamp.
    for _ in 0..3 {
        let before = stamp_of(path);
        let text = std::fs::read_to_string(path).map_err(|e| format!("{path} 를 읽을 수 없습니다: {e}"))?;
        if before.is_some() && before == stamp_of(path) {
            let mut r = parse(&text).map_err(|e| format!("{path}: {e}"))?;
            r.stamp = before;
            return Ok(r);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(format!("{path}: 읽는 동안 파일이 계속 바뀝니다"))
}

static REGISTRY: OnceLock<Registry> = OnceLock::new();

pub fn registry() -> &'static Registry {
    REGISTRY.get_or_init(|| match load_file(config_path()) {
        Ok(r) => r,
        Err(why) => {
            // The compiled-in copy is checked by a unit test, so this cannot fail.
            let mut r = parse(BUILTIN).expect("built-in config must be valid");
            r.error = Some(why);
            r
        }
    })
}

/// True when the file on disk is no longer the one the window loaded: the
/// buttons are then locked until the window is reopened.
pub fn config_changed() -> bool {
    match &registry().stamp {
        Some(loaded) => stamp_of(config_path()).as_deref() != Some(loaded.as_str()),
        None => false, // already showing the built-in copy with its own error
    }
}

/// The window may run start/stop/mode only with a file it loaded and that is
/// still the same on disk.
pub fn can_act() -> bool {
    registry().error.is_none() && !config_changed()
}

/// Services in start order (the order of the file).
pub fn services() -> &'static [Service] {
    &registry().services
}

pub fn service(id: &str) -> Option<&'static Service> {
    services().iter().find(|s| s.id == id)
}

/// Index in the service list doubles as the start order.
#[allow(dead_code)]
pub fn start_order(id: &str) -> usize {
    services().iter().position(|s| s.id == id).unwrap_or(usize::MAX)
}

/// A mode, by its position in the file (which is also the button order).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Mode(usize);

impl Mode {
    pub fn all() -> Vec<Mode> {
        (0..registry().modes.len()).map(Mode).collect()
    }

    #[allow(dead_code)]
    pub fn by_id(id: &str) -> Option<Mode> {
        registry().modes.iter().position(|m| m.id == id).map(Mode)
    }

    fn def(self) -> &'static ModeDef {
        &registry().modes[self.0]
    }

    /// The key `gui-action.ps1 -Action mode -Target <key>` takes.
    pub fn id(self) -> &'static str {
        self.def().id
    }

    pub fn label(self) -> &'static str {
        self.def().label
    }

    #[allow(dead_code)]
    pub fn short(self) -> &'static str {
        self.def().short
    }

    pub fn desc(self) -> &'static str {
        self.def().desc
    }

    /// The services this mode wants running.
    pub fn services(self) -> &'static [&'static str] {
        &self.def().services
    }

    #[allow(dead_code)]
    pub fn wants(self, id: &str) -> bool {
        self.services().contains(&id)
    }
}

/// What the machine looks like right now, derived from which ports answer.
///
/// Modes are tried in `detect.priority` order; the first whose `on` services are
/// all running and whose `off` services are all stopped wins. With the shipped
/// example file this is: LLM server on → LLM; ComfyUI+Ollama+Web UI → 스튜디오;
/// Forge without ComfyUI and the LLM server → 그림; nothing but the daemon → 최소;
/// anything else → no mode.
pub fn detect_mode(running: &dyn Fn(&str) -> bool) -> Option<Mode> {
    detect_in(registry(), running).map(Mode)
}

fn detect_in(reg: &Registry, running: &dyn Fn(&str) -> bool) -> Option<usize> {
    let mut order: Vec<usize> = (0..reg.modes.len()).collect();
    order.sort_by_key(|&i| reg.modes[i].priority);
    order.into_iter().find(|&i| {
        let d = &reg.modes[i];
        d.on.iter().all(|id| running(id)) && d.off.iter().all(|id| !running(id))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_copy_is_valid_and_matches_the_file() {
        let builtin = parse(BUILTIN).expect("built-in config");
        assert!(registry().error.is_none(), "config file rejected: {:?}", registry().error);
        let ids = |r: &Registry| r.services.iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(&builtin), ids(registry()));
    }

    #[test]
    fn start_order_is_unchanged() {
        let ids: Vec<_> = services().iter().map(|s| s.id).collect();
        assert_eq!(ids, ["berthd", "comfyui", "ollama", "workshop", "llm", "forge"]);
        let modes: Vec<_> = Mode::all().into_iter().map(|m| m.id()).collect();
        assert_eq!(modes, ["studio", "art", "llm", "minimal"]);
    }

    /// The same rule written out by hand, kept here as the reference.
    fn old_detect(on: &dyn Fn(&str) -> bool) -> Option<&'static str> {
        if on("llm") {
            return Some("llm");
        }
        if on("comfyui") && on("ollama") && on("workshop") {
            return Some("studio");
        }
        if on("forge") && !on("comfyui") && !on("llm") {
            return Some("art");
        }
        if !on("comfyui") && !on("ollama") && !on("workshop") && !on("llm") && !on("forge") {
            return Some("minimal");
        }
        None
    }

    #[test]
    fn detection_matches_the_old_hard_coded_rule_for_every_combination() {
        let ids = ["berthd", "comfyui", "ollama", "workshop", "llm", "forge"];
        for bits in 0u32..(1 << ids.len()) {
            let on = |id: &str| ids.iter().position(|x| *x == id).map(|i| bits & (1 << i) != 0).unwrap_or(false);
            assert_eq!(detect_mode(&on).map(|m| m.id()), old_detect(&on), "bits {bits:06b}");
        }
    }

    #[test]
    fn shipped_text_is_the_same_as_before() {
        let s = service("forge").unwrap();
        assert_eq!((s.name, s.note, s.port), ("Forge Neo", "image UI · 7860", Some(7860)));
        assert_eq!(s.warn, Some("Shares VRAM with ComfyUI (do not run both)"));
        assert_eq!(service("berthd").unwrap().port, None);
        let m = Mode::by_id("studio").unwrap();
        assert_eq!((m.label(), m.short(), m.desc()), ("스튜디오 모드", "스튜디오", "ComfyUI + Ollama + Web UI — 이미지 작업"));
    }

    fn with(edit: impl Fn(&mut serde_json::Value)) -> Result<Registry, String> {
        let mut v: serde_json::Value = serde_json::from_str(BUILTIN).unwrap();
        edit(&mut v);
        parse(&v.to_string())
    }

    #[test]
    fn invalid_files_are_refused_with_a_reason() {
        assert!(parse("{").is_err());
        assert!(with(|v| v["schema"] = 2.into()).is_err());
        assert!(with(|v| v["services"][1]["id"] = "ollama".into()).unwrap_err().contains("두 번"));
        assert!(with(|v| v["services"][1]["id"] = "Comfy UI".into()).is_err());
        assert!(with(|v| v["services"][1]["kind"] = "docker".into()).is_err());
        assert!(with(|v| v["services"][1]["port"] = 0.into()).is_err());
        assert!(with(|v| v["services"][3]["stop"] = "kill".into()).is_err());
        assert!(with(|v| v["services"][2]["signature"] = "".into()).is_err());
        assert!(with(|v| v["modes"][0]["services"][1] = "nope".into()).is_err());
        assert!(with(|v| v["modes"][1]["services"] = serde_json::json!(["forge"])).is_err());
        assert!(with(|v| v["modes"][1]["detect"]["priority"] = 1.into()).is_err());
        assert!(with(|v| v["modes"][1]["detect"] = serde_json::json!({ "priority": 9 })).is_err());
        assert!(with(|v| v["apis"] = serde_json::json!([{ "id": "x", "name": "X", "base_url": "https://a", "key_env": "sk-123 abc" }])).is_err());
        assert!(with(|v| v["apis"] = serde_json::json!([{ "id": "x", "name": "X", "base_url": "https://a", "key_env": "EXAMPLE_API_KEY" }])).is_ok());
    }

    #[test]
    fn stamp_changes_when_the_file_is_saved_again() {
        // Under target\, which the build already writes (the temp folder can be
        // closed to a sandboxed test run).
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("stamp-test-{}.json", std::process::id()));
        let p = path.to_str().unwrap();
        std::fs::write(&path, BUILTIN).unwrap();
        let loaded = load_file(p).expect("valid copy").stamp.expect("stamp");
        assert_eq!(stamp_of(p).as_deref(), Some(loaded.as_str()));
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, BUILTIN).unwrap(); // same bytes, saved again
        assert_ne!(stamp_of(p).as_deref(), Some(loaded.as_str()));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn type_and_pairing_rules() {
        // #1 types the PowerShell side used to coerce
        assert!(with(|v| v["schema"] = "1".into()).is_err());
        assert!(with(|v| v["services"][1]["port"] = "8188".into()).is_err());
        assert!(with(|v| v["modes"][0]["detect"]["priority"] = 1.5.into()).is_err());
        assert!(with(|v| v["modes"][0]["detect"]["on"] = "comfyui".into()).is_err());
        assert!(with(|v| v["services"].as_array_mut().unwrap().push(serde_json::Value::Null)).is_err());
        let api = |f: &dyn Fn(&mut serde_json::Value)| {
            with(|v| {
                let mut a = serde_json::json!({ "id": "x", "name": "X", "base_url": "https://a" });
                f(&mut a);
                v["apis"] = serde_json::json!([a]);
            })
        };
        assert!(api(&|a| { a.as_object_mut().unwrap().remove("name"); }).is_err());
        assert!(api(&|a| a["name"] = " ".into()).is_err());
        for c in " \t\n\0&|^%\"'<>;`".chars() {
            assert!(api(&|a| a["base_url"] = format!("https://a/{c}").into()).is_err());
        }
        assert!(api(&|a| a["base_url"] = "HTTPS://a".into()).is_err());
        assert!(api(&|a| a["key_env"] = "   ".into()).is_err());
        assert!(api(&|a| a["key_env"] = "".into()).is_ok());
        // #2 berthd pairs with its kind and has no port
        assert!(with(|v| v["services"][0]["kind"] = "direct".into()).is_err());
        assert!(with(|v| v["services"][0]["port"] = 9999.into()).is_err());
        // #4 a Berth engine needs no launcher (berth.toml starts it)
        assert!(with(|v| { v["services"][1].as_object_mut().unwrap().remove("launcher"); }).is_ok());
        assert!(with(|v| { v["services"][3].as_object_mut().unwrap().remove("launcher"); }).is_err());
        // 전체 정지 needs minimal = [berthd]
        assert!(with(|v| v["modes"][3]["id"] = "empty".into()).is_err());
        assert!(with(|v| v["modes"][3]["services"] = serde_json::json!(["berthd", "forge"])).is_err());
        // wait_secs / health
        assert!(with(|v| v["services"][4]["wait_secs"] = 0.into()).is_err());
        assert!(with(|v| v["services"][4]["wait_secs"] = "fast".into()).is_err());
        assert!(with(|v| v["services"][1]["health"] = "127.0.0.1:8188".into()).is_err());
    }

    #[test]
    fn a_new_engine_and_mode_need_only_the_file() {
        let r = with(|v| {
            v["services"].as_array_mut().unwrap().push(serde_json::json!({
                "id": "vllm", "name": "vLLM", "kind": "berth", "berth_as": "vllm", "port": 8001,
                "launcher": "x\\_start-vllm.ps1", "signature": "_start-vllm\\.ps1"
            }));
            v["modes"].as_array_mut().unwrap().push(serde_json::json!({
                "id": "vllm", "label": "vLLM 모드", "short": "vLLM", "services": ["berthd", "vllm"],
                "detect": { "priority": 5, "on": ["vllm"] }
            }));
        })
        .unwrap();
        assert_eq!(r.services.len(), 7);
        assert_eq!(r.modes.last().unwrap().label, "vLLM 모드");
        // 최소 uses "off": ["*"], so it does not swallow the new engine...
        let only_vllm = |id: &str| id == "vllm" || id == "berthd";
        assert_eq!(detect_in(&r, &only_vllm).map(|i| r.modes[i].id), Some("vllm"));
        // ...and still means "nothing but the daemon".
        let nothing = |id: &str| id == "berthd";
        assert_eq!(detect_in(&r, &nothing).map(|i| r.modes[i].id), Some("minimal"));
        assert!(with(|v| v["modes"][3]["detect"]["off"] = serde_json::json!(["*", "forge"])).is_err());
    }

    // Deterministic SplitMix64 PRNG for zero-dependency property-based parser tests.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
            &items[(self.next() as usize) % items.len()]
        }
    }

    fn assert_registry_invariants(reg: &Registry) {
        let mut svc_ids = HashSet::new();
        assert!(!reg.services.is_empty());
        assert!(!reg.modes.is_empty());
        for s in &reg.services {
            assert!(is_id(s.id), "invalid service id accepted: {}", s.id);
            assert!(svc_ids.insert(s.id), "duplicate service id accepted: {}", s.id);
            assert!(!s.name.trim().is_empty(), "blank service name accepted: {}", s.id);
            assert_eq!(s.id == "berthd", s.kind == "berthd");
            if s.kind == "berthd" {
                assert_eq!(s.port, None);
            } else {
                assert!(s.port.is_some());
            }
        }
        assert!(svc_ids.contains("berthd"));

        let mut mode_ids = HashSet::new();
        let mut prios = HashSet::new();
        let mut saw_minimal = false;
        for m in &reg.modes {
            assert!(is_id(m.id), "invalid mode id accepted: {}", m.id);
            assert!(mode_ids.insert(m.id), "duplicate mode id accepted: {}", m.id);
            assert!(prios.insert(m.priority), "duplicate priority accepted: {}", m.priority);
            assert!(!m.label.trim().is_empty() && !m.short.trim().is_empty());
            assert!(m.services.contains(&"berthd"));
            assert!(!m.on.contains(&"berthd") && !m.off.contains(&"berthd"));
            assert!(!m.off.contains(&"*"), "wildcard '*' must be expanded");
            for id in m.services.iter().chain(&m.on).chain(&m.off) {
                assert!(svc_ids.contains(id), "mode '{}' references unknown '{}'", m.id, id);
            }
            if m.id == "minimal" {
                assert_eq!(m.services, vec!["berthd"]);
                saw_minimal = true;
            }
        }
        assert!(saw_minimal);

        let mut api_ids = HashSet::new();
        for a in &reg.apis {
            assert!(is_id(a.id) && api_ids.insert(a.id));
            assert!(!a.name.trim().is_empty());
            assert!(a.base_url.starts_with("http://") || a.base_url.starts_with("https://"));
            if let Some(k) = a.key_env {
                assert!(is_env_name(k), "invalid key_env accepted: {k}");
            }
        }
    }

    #[test]
    fn prop_parse_randomized_mutations_enforce_invariants_without_panics() {
        let mut rng = Rng(0x2026_1206_CAFE_BABEu64);
        let base: serde_json::Value = serde_json::from_str(BUILTIN).unwrap();
        let bad_ids = ["", " ", "BadId", "a/b", "a\n", "한글", "berthd", "ok_id-1", "x2"];
        let kinds = ["berthd", "berth", "direct", "unknown", ""];
        let ports: [i64; 8] = [-1, 0, 1, 80, 65535, 65536, 99999, i64::MAX];
        let urls = ["http://127.0.0.1:8080", "https://example.invalid", "HTTPS://x", "ftp://x", "", "   "];
        let env_names = ["", "   ", "VALID_KEY_1", "1BAD", "sk-secret", "KEY\n"];
        let stops = ["owned", "port", "kill", ""];

        let mut ok_count = 0usize;
        let mut err_count = 0usize;

        for case in 0..320 {
            let mut v = base.clone();
            let mutations = 1 + (rng.next() as usize % 3);
            for _ in 0..mutations {
                match rng.next() % 11 {
                    0 => v["schema"] = serde_json::json!(*rng.pick(&[0, 1, 2, -1])),
                    1 => {
                        let idx = (rng.next() as usize) % v["services"].as_array().unwrap().len();
                        v["services"][idx]["id"] = serde_json::json!(*rng.pick(&bad_ids));
                    }
                    2 => {
                        let idx = (rng.next() as usize) % v["services"].as_array().unwrap().len();
                        v["services"][idx]["kind"] = serde_json::json!(*rng.pick(&kinds));
                    }
                    3 => {
                        let idx = (rng.next() as usize) % v["services"].as_array().unwrap().len();
                        v["services"][idx]["port"] = serde_json::json!(*rng.pick(&ports));
                    }
                    4 => {
                        let idx = (rng.next() as usize) % v["services"].as_array().unwrap().len();
                        v["services"][idx]["wait_secs"] = serde_json::json!(*rng.pick(&[-5, 0, 1, 3600, 3601]));
                    }
                    5 => {
                        let idx = (rng.next() as usize) % v["services"].as_array().unwrap().len();
                        v["services"][idx]["health"] = serde_json::json!(*rng.pick(&urls));
                    }
                    6 => {
                        let idx = (rng.next() as usize) % v["services"].as_array().unwrap().len();
                        v["services"][idx]["stop"] = serde_json::json!(*rng.pick(&stops));
                    }
                    7 => {
                        let idx = (rng.next() as usize) % v["modes"].as_array().unwrap().len();
                        v["modes"][idx]["detect"]["priority"] = serde_json::json!(*rng.pick(&[1, 2, 3, 4, 99, -1]));
                    }
                    8 => {
                        let idx = (rng.next() as usize) % v["modes"].as_array().unwrap().len();
                        v["modes"][idx]["detect"]["off"] = serde_json::json!(vec![*rng.pick(&["*", "berthd", "forge", "nope"])]);
                    }
                    9 => {
                        v["apis"] = serde_json::json!([{
                            "id": *rng.pick(&bad_ids),
                            "name": *rng.pick(&["A", " ", ""]),
                            "base_url": *rng.pick(&urls),
                            "key_env": *rng.pick(&env_names)
                        }]);
                    }
                    _ => {
                        if let Some(arr) = v["modes"].as_array_mut() {
                            if arr.len() > 1 {
                                arr.pop();
                            }
                        }
                    }
                }
            }
            let text = if case % 7 == 0 {
                format!("\u{feff}{}", v)
            } else {
                v.to_string()
            };
            match parse(&text) {
                Ok(reg) => {
                    ok_count += 1;
                    assert_registry_invariants(&reg);
                    // Verify detect_in honors smallest-priority-number invariant (both Some and None).
                    let mask = rng.next();
                    let running = |id: &str| {
                        reg.services
                            .iter()
                            .position(|s| s.id == id)
                            .map(|i| (mask >> (i % 63)) & 1 == 1)
                            .unwrap_or(false)
                    };
                    if let Some(chosen) = detect_in(&reg, &running) {
                        let m = &reg.modes[chosen];
                        assert!(m.on.iter().all(|id| running(id)));
                        assert!(m.off.iter().all(|id| !running(id)));
                        for (i, other) in reg.modes.iter().enumerate() {
                            if i != chosen
                                && other.on.iter().all(|id| running(id))
                                && other.off.iter().all(|id| !running(id))
                            {
                                assert!(m.priority < other.priority);
                            }
                        }
                    } else {
                        for m in &reg.modes {
                            let matched = m.on.iter().all(|id| running(id)) && m.off.iter().all(|id| !running(id));
                            assert!(!matched, "detect_in returned None even though mode '{}' matched", m.id);
                        }
                    }
                }
                Err(msg) => {
                    err_count += 1;
                    assert!(!msg.trim().is_empty(), "rejection must carry a non-empty reason");
                }
            }
        }
        assert!(ok_count > 0 && err_count > 0, "expected both accepted and rejected cases ({ok_count}/{err_count})");

        // Single-fault rejection oracle: invalid wait_secs/health/stop/port/schema must always fail.
        for bad_port in [-1i64, 0, 65536, 99999] {
            assert!(with(|v| v["services"][1]["port"] = bad_port.into()).is_err());
        }
        for bad_wait in [-5i64, 0, 3601, 99999] {
            assert!(with(|v| v["services"][1]["wait_secs"] = bad_wait.into()).is_err());
        }
        for bad_health in ["ftp://x", "HTTPS://x", "127.0.0.1:8188", "   "] {
            assert!(with(|v| v["services"][1]["health"] = bad_health.into()).is_err());
        }
        for bad_stop in ["kill", "", "force"] {
            assert!(with(|v| v["services"][3]["stop"] = bad_stop.into()).is_err());
        }

        // Arbitrary malformed/fuzz strings must fail cleanly without panicking.
        let garbage = ["", " ", "{", "[]", "null", "true", "\"str\"", "\u{feff}{}", "{\"schema\":1,\"services\":null}"];
        for g in garbage {
            assert!(parse(g).is_err(), "garbage should be refused: {g:?}");
        }
    }
}
