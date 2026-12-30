# Security Policy

## Reporting a vulnerability

Please report security issues **privately** through GitHub's "Report a vulnerability" (Security Advisories) on this
repository. Do not open a public issue for security problems, and never include real host names, paths, API keys or
personal data in a report — use placeholders. We aim to acknowledge reports within 7 days.

## Supported versions

Only the latest commit on the default branch is supported.

## Security model

- **The window does not start or stop programs itself.** Every start/stop/mode button runs your action script
  (`scripts\gui-action.ps1`) with fixed arguments. Whatever that script does runs with the window's privileges —
  review it like any other script you run.
- **Config is data, not code.** `config\stack.json` is validated strictly (ids, kinds, ports, health URLs, wait times,
  mode references). `resident[].launcher`/`args` may not contain `"`, `%`, control characters or a trailing backslash,
  because a script may build a `cmd /c` line from them. Health URLs must be `http://127.0.0.1:<own port>/path`.
- **No secrets in config.** LLM APIs reference the *name* of an environment variable (`key_env`); a value that looks
  like a key is rejected.
- **Stale-config guard.** Start/stop/mode send `-ConfigStamp`; a script should refuse to act when the file changed
  after the window loaded it. The window also locks its buttons in that case.
- **Process kill page.** Critical Windows processes (session, logon, shell, Defender, input method, remote desktop) are
  blocked; processes on configured ports, services and shells come with warnings. Ending a process is always the
  user's explicit action.

## Out of scope

- Behaviour of your own action/resident/LLM-mode scripts and of the engines they launch.
- Secrets you put into your own `config\stack.json` or scripts.
