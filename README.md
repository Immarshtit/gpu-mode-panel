# gpu-mode-panel

A Windows control panel (Rust + egui) for **one PC with one GPU that runs several local AI engines in turn** —
e.g. ComfyUI + Ollama for image work, a large LLM server that needs the whole card, or Forge.
Instead of starting and killing engines by hand, you define **services** and **modes** (sets of services) in a JSON
file; one click switches the machine to a mode.

- Engines, modes, LLM APIs and always-on helper services are **data** (`config\stack.json`), not code.
- The window **never starts or kills an engine itself**: every button runs *your* PowerShell action script with fixed
  arguments, so the GUI and the command line can never disagree. A minimal sample script is included.
- Works offline; `--check-config` and `--selftest` run without any script.
- UI text is Korean (한국어); identifiers, config and docs are English.

> 한국어 요약은 맨 아래에 있습니다.

## Pages

| Page | What it does |
|---|---|
| **로컬 AI 모델** (local AI models) | Mode cards (one click = switch), per-service on/off with live timing, LLM API status, and an optional bottom card for "local" resident items (e.g. an NPU-hosted assistant). |
| **시스템 웹** (system web) | Always-on items from `resident[]` (a reverse-proxy gateway, a status board, a notes app, a scheduled task …): start, stop, "clean up then start", cancel, open log. A mode switch never touches them. |
| **컴퓨터 자원 관리** (resources) | Optional "LLM mode" page driven by `scripts\llm-mode.ps1` (close listed apps, stop services, keep an allow-list) plus a process list with RAM/VRAM and a guarded kill dialog. |

## Quick start

```powershell
git clone <this repo> C:\gpu-mode-panel
cd C:\gpu-mode-panel
copy config\stack.example.json config\stack.json        # edit ports, launchers, modes
copy scripts\sample-action.ps1 scripts\gui-action.ps1    # adapt to your machine
cargo build --release
.\target\release\gpu-mode-panel.exe                      # or --root <dir>
```

### Where files are found

| What | Path |
|---|---|
| root | `--root <dir>` > env `GPU_MODE_PANEL_ROOT` > the exe's folder (a `…\target\<profile>\` build uses the repo folder) |
| config | env `GPU_MODE_PANEL_CONFIG` > `<root>\config\stack.json` |
| action script | `<root>\scripts\gui-action.ps1` |
| resident script | `<root>\scripts\resident.ps1` (optional; env `GPU_MODE_PANEL_RESIDENT_ROOT` previews another checkout read-only) |
| LLM-mode script | `<root>\scripts\llm-mode.ps1` (optional) |
| logs | `<root>\logs\` (`gui.log`, `gui-action.log`, `gui-resident.log`, `svc-<id>.log`) |
| GPU lease daemon CLI (optional) | env `GPU_MODE_PANEL_BERTH` > `<root>\berth\berth.exe` |

If `config\stack.json` is missing or invalid, the window still opens with the compiled-in example and **locks every
start/stop/mode button**, showing why.

## Config (`config\stack.json`)

See [`config/stack.example.json`](config/stack.example.json). Summary of the rules (`src/model.rs`, `src/resident.rs`):

- `schema`: `1`.
- `services[]`: `id` (lowercase, digits, `_`, `-`), `name`, `note`, `kind`, `port`, optional `health` (`http(s)://`),
  `wait_secs` (1–3600), `warn`.
  - `kind: "berthd"` — exactly one, `id` `"berthd"`, port 0: an optional GPU lease daemon that arbitrates the card.
    If you do not use one, keep the entry anyway (modes reference it) and let your script report it as up.
  - `kind: "berth"` — an engine started through that daemon; needs `berth_as` and `signature` (a regex matching the
    engine's command line).
  - `kind: "direct"` — a plain process; needs `launcher` (relative to root or absolute), `signature`, and
    `stop: "owned" | "port"`.
- `modes[]`: `id`, `label`, `short`, `desc`, `services` (must include `"berthd"`), `detect { priority, on, off }`.
  Detection tries modes by ascending `priority`; the first whose `on` services all run and whose `off` services are all
  stopped wins. `"off": ["*"]` means "every service except the daemon and this mode's `on`". A mode `minimal` with
  `services: ["berthd"]` is required (전체 정지 / stop-all uses it).
- `apis[]`: `id`, `name`, `base_url`, optional `health`, `key_env` — the **name** of an environment variable, never a
  key.
- `resident[]`: `id`, `name`, `kind: "process" | "task"`.
  - `process`: `launcher`, `signature`, `ports` (unique, not used by `services`), optional `args`, `keep`,
    `wait_secs`, `confirm_stop` (asks before stopping), `tab: "web" | "local"`, `health_url`
    (`http://127.0.0.1:<one of ports>/path` only).
  - `task`: `task` = a scheduled-task path such as `\Maintenance\cleanup-tick`.
  - `launcher`/`args` may not contain `"`, `%`, control characters or a trailing backslash.

Check a file exactly as the window does:

```powershell
gpu-mode-panel.exe --check-config config\stack.json   # exit 0 = accepted, 1 = refused (reason printed)
```

## Action script interface (`scripts\gui-action.ps1`)

The window runs `powershell.exe -NoProfile -ExecutionPolicy Bypass -File <root>\scripts\gui-action.ps1` with:

| Call | Expected behaviour |
|---|---|
| `-Action status` | Print one JSON object on stdout: `{"svc":{"<id>":{"up":true\|false\|null,"ms":n},…},"cli":bool\|null,"elevated":bool\|null}`. A missing id or `null` means *unknown*, never *stopped*. Polled every 2 s. If the script fails, the window falls back to TCP port probes. |
| `-Action start\|stop -Target <service id> -OperationId <10 hex> -ConfigStamp <stamp>` | Do the work, append progress to `<root>\logs\gui-action.log` (UTF-8; the window tails it), exit 0 only when confirmed. |
| `-Action mode -Target <mode id> -OperationId … -ConfigStamp …` | Stop what the mode does not want, start what it wants. Print `--- start <id> ---` / `--- stop <id> ---` before each service so the window can time it. |

Lines starting with `[완료]` (done), `[실패]` (failed) and `[경고]` (warning) are highlighted. `-ConfigStamp` is
`<file length>-<LastWriteTimeUtc in 100 ns units since 1970-01-01>`; refuse to act when it differs from the file on
disk. [`scripts/sample-action.ps1`](scripts/sample-action.ps1) implements all of this for `direct` services (runs the
launcher and verifies the listener's command line against `signature` before either `owned` or `port` stops).
The sample checks for the `berthd` socket and rejects modes requiring `berth` engines before changing services.

**Never stop `python`, `node` or `powershell` by name** — other tools on the same PC use them. Identify processes by
port owner and command line.

### Optional scripts

- `scripts\resident.ps1`: `-Action status` prints `{"ok":true,"items":{"<id>":{"state":"on|off|starting|partial|conflict","detail":"…","block":"…"}}}`;
  `-Action start|stop|restart -Target <id> [-ConfigStamp …] [-CancelToken <token>]` appends to
  `logs\gui-resident.log`; a start may be cancelled by the window writing `logs\svc-<id>-<token>.cancel`.
- `scripts\llm-mode.ps1`: verbs `Json`, `Status`, `On`, `Off`, `Reapply`, `Approve -Name`, `Revoke -Name`,
  `ListAdd -List <kill|kill_paths|services|startup_keep|pinned> -Value [-Note]`, `ListRemove -List -Value`
  (all with `-Utf8`). `Json` returns the state shape in `src/llm.rs` (`Status`).

Without these scripts the corresponding cards show an error and stay inert; the engine page still works.

## Command line

| Switch | Purpose |
|---|---|
| `--root <dir>` | working root (see above) |
| `--check-config [path]` | validate a config file, exit 0/1 |
| `--selftest` | print root, script/daemon paths, config summary, per-service port state and the detected mode |
| `--do <status\|start\|stop\|mode> <target>` | run the exact button code path from a console |
| `--probe` | print this process's token groups (diagnose a restricted token) |

## Build & test

```powershell
cargo build --release
cargo test        # 78 offline unit tests: config parser (incl. randomized mutations), mode detection,
                  # status parsing, resident rules, headless layout at PC and phone sizes, process-kill guards
```

Unit tests never touch a real install: they use `config\stack.example.json` as the config and a scratch root under
`target\test-root`.

## License

MIT — see [LICENSE](LICENSE). The binary embeds egui's default fonts (OFL-1.1 / Ubuntu Font Licence 1.0 / MIT); see
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

---

## 한국어 요약

**gpu-mode-panel** 은 GPU 하나로 여러 로컬 AI 엔진(ComfyUI·Ollama·LLM 서버·Forge 등)을 번갈아 쓰는 Windows PC 용
제어판입니다. 엔진(`services`)과 모드(서비스 묶음, `modes`)를 `config\stack.json` 에 적으면 버튼 하나로 모드를 바꿉니다.

- **창은 직접 프로그램을 켜거나 끄지 않습니다.** 모든 버튼은 사용자의 `scripts\gui-action.ps1` 을 정해진 인자로
  부릅니다 (`-Action status|start|stop|mode -Target <id> -OperationId … -ConfigStamp …`). 최소 샘플
  `scripts\sample-action.ps1` 을 복사해 고쳐 쓰세요.
- 경로: `--root` > 환경 변수 `GPU_MODE_PANEL_ROOT` > exe 폴더. 설정은 `GPU_MODE_PANEL_CONFIG` 또는
  `<root>\config\stack.json`. 설정이 없거나 틀리면 내장 예시로 열고 켜기·끄기·모드 버튼을 잠급니다.
- 상시 서비스(`resident[]`, 게이트웨이·진행판·메모 앱·예약 작업 등)는 모드 전환과 따로 켜고 끕니다
  (`scripts\resident.ps1`, 선택). '컴퓨터 자원 관리' 의 LLM 모드는 `scripts\llm-mode.ps1` (선택).
- 시험: `cargo test` (오프라인 78개). 설정 검사 `--check-config`, 진단 `--selftest` 는 스크립트 없이도 동작합니다.
- python·node·powershell 을 이름으로 일괄 종료하지 마세요 — 포트 소유 PID 나 명령줄로만 식별합니다.
