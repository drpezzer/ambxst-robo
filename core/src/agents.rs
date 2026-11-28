// Hook and plugin installers for every agent other than Claude Code (hooks.rs).
//
// Each agent is a list of file edits handed to config_file.rs, which applies the
// CLAUDE.md rules once for all of them: strict read, refuse unexpected types,
// diff, dated backup that must succeed, fingerprint check, atomic write. What
// lives here is only *what* changes in each agent's config, and the command
// line that starts the relay in the shell that agent uses.
//
// Formats and paths follow the Mac app (NotchBuddy/Sources/App/HookServer.swift)
// so a config shared between machines (dotfiles) looks the same everywhere.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::config_file::{self, FileEdit, Plan};
use crate::{platform, settings};

/// Marker that identifies a Coucou entry: the relay's file name.
const MARKER: &str = "ambxst-robo-hook";

// ── The relay command line ────────────────────────────────────────────────────

/// The shell an agent runs its hook commands through on Windows. On Linux every
/// agent uses `sh` (or bash), so there is only one way to quote.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shell {
    /// Git Bash on Windows (Claude Code), `sh` on Linux.
    Sh,
    /// `powershell -Command` (Gemini CLI, Copilot CLI's `powershell` field).
    PowerShell,
    /// `cmd /C`, or a process started directly (Codex, Cursor, Antigravity, Muse).
    Cmd,
}

/// Where the relay is and which OS the command is for. Kept apart from the
/// real install so tests can build both the Windows and the Linux command.
pub struct Relay {
    pub exe: String,
    pub windows: bool,
}

impl Relay {
    pub fn current() -> Self {
        Self {
            exe: settings::hook_exe_path().to_string_lossy().to_string(),
            windows: cfg!(windows),
        }
    }

    /// The relay followed by `args`, as one command line for `shell`.
    pub fn command(&self, shell: Shell, args: &str) -> String {
        if !self.windows {
            return format!("{} {args}", sh_quote(&self.exe));
        }
        let exe = match shell {
            // Git Bash reads backslashes as escapes: forward slashes, quoted.
            Shell::Sh => format!("\"{}\"", self.exe.replace('\\', "/")),
            // A quoted string alone is an expression in PowerShell: `&` runs it.
            // Inside single quotes only `'` is special, and it doubles.
            Shell::PowerShell => format!("& '{}'", self.exe.replace('\'', "''")),
            // cmd /C keeps the quotes of a lone quoted program name; a plain path
            // goes unquoted so it also works if the agent turns out to use
            // PowerShell. A Windows path cannot contain `"`.
            Shell::Cmd if is_plain(&self.exe) => self.exe.clone(),
            Shell::Cmd => format!("\"{}\"", self.exe),
        };
        format!("{exe} {args}")
    }
}

/// The relay command for the running OS, for `args`.
pub fn relay_command(shell: Shell, args: &str) -> String {
    Relay::current().command(shell, args)
}

/// `s` as one single-quoted POSIX shell word: `'` becomes `'\''`, nothing else
/// is special inside single quotes.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A path no Windows shell would split or interpret.
fn is_plain(path: &str) -> bool {
    path.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '\\' | ':' | '.' | '_' | '-'))
}

// ── Agents ────────────────────────────────────────────────────────────────────

type JsonChange = Box<dyn Fn(&Value) -> Result<Option<Value>, String>>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Agent {
    Gemini,
    Antigravity,
    Cursor,
    Codex,
    Copilot,
    Muse,
    OpenCode,
    Amp,
    Hermes,
}

impl Agent {
    pub const ALL: &'static [Agent] = &[
        Agent::Codex,
        Agent::Copilot,
        Agent::Muse,
        Agent::Gemini,
        Agent::Antigravity,
        Agent::Cursor,
        Agent::OpenCode,
        Agent::Amp,
        Agent::Hermes,
    ];

    /// The `--agent` name; the pill is `agent_<id>` (PillCatalog.swift).
    pub fn id(self) -> &'static str {
        match self {
            Agent::Gemini => "gemini",
            Agent::Antigravity => "antigravity",
            Agent::Cursor => "cursor",
            Agent::Codex => "codex",
            Agent::Copilot => "copilot",
            Agent::Muse => "muse",
            Agent::OpenCode => "opencode",
            Agent::Amp => "amp",
            Agent::Hermes => "hermes",
        }
    }

    pub fn from_id(id: &str) -> Option<Agent> {
        Self::ALL.iter().copied().find(|a| a.id() == id)
    }

    /// The files this agent's install touches, under `home`.
    fn files(self, home: &Path) -> Vec<PathBuf> {
        match self {
            Agent::Gemini => vec![home.join(".gemini").join("settings.json")],
            Agent::Antigravity => vec![home.join(".gemini").join("config").join("hooks.json")],
            Agent::Cursor => vec![home.join(".cursor").join("hooks.json")],
            Agent::Codex => vec![home.join(".codex").join("hooks.json")],
            Agent::Copilot => vec![home.join(".copilot").join("hooks").join("ambxst-robo.json")],
            Agent::Muse => vec![home.join(".config").join("muse").join("settings.json")],
            // OpenCode and Amp read ~/.config on Windows too.
            Agent::OpenCode => vec![home.join(".config").join("opencode").join("plugins").join("ambxst-robo.js")],
            Agent::Amp => vec![home.join(".config").join("amp").join("plugins").join("ambxst-robo.ts")],
            Agent::Hermes => {
                let dir = home.join(".hermes").join("plugins").join("ambxst_robo");
                vec![dir.join("__init__.py"), dir.join("plugin.yaml")]
            }
        }
    }

    /// The edits that install (or remove) Coucou for this agent.
    fn edits(self, home: &Path, relay: &Relay, install: bool) -> Vec<FileEdit<'static>> {
        let files = self.files(home);
        if let Some(contents) = self.plugin(relay) {
            return files.into_iter().zip(contents).map(|(path, text)| plugin_edit(path, text, install)).collect();
        }
        let path = files[0].clone();
        let label = path.display().to_string();
        let change = self.json_change(relay, install);
        vec![FileEdit { path, edit: config_file::json_edit(label, change) }]
    }

    /// For an agent that loads a plugin rather than running hook commands, the
    /// contents of each of its files (same order as `files`).
    fn plugin(self, relay: &Relay) -> Option<Vec<String>> {
        // A JSON string is also a valid JavaScript, TypeScript and Python one.
        let hook = serde_json::to_string(&relay.exe).unwrap_or_default();
        match self {
            Agent::OpenCode => Some(vec![OPENCODE_PLUGIN.replace("{HOOK}", &hook)]),
            Agent::Amp => Some(vec![AMP_PLUGIN.replace("{HOOK}", &hook)]),
            Agent::Hermes => Some(vec![HERMES_PLUGIN.replace("{HOOK}", &hook), HERMES_PLUGIN_YAML.to_string()]),
            _ => None,
        }
    }

    /// The change to this agent's JSON config: the new object, or `None` to
    /// remove a file that is Coucou's alone. Command lines are built here, up
    /// front, so the change itself is pure.
    fn json_change(self, relay: &Relay, install: bool) -> JsonChange {
        match (self, install) {
            (Agent::Gemini, false) => Box::new(|v| groups_uninstall(v, "gemini").map(Some)),
            (Agent::Gemini, true) => {
                let commands: Vec<(String, String, u64)> = GEMINI_EVENTS
                    .iter()
                    .map(|(event, said, timeout)| {
                        let command = relay.command(Shell::PowerShell, &format!("--agent gemini {said}"));
                        (event.to_string(), command, *timeout)
                    })
                    .collect();
                Box::new(move |v| gemini_install(v, &commands).map(Some))
            }
            (Agent::Antigravity, false) => Box::new(|v| antigravity_uninstall(v).map(Some)),
            (Agent::Antigravity, true) => {
                let block = antigravity_block(relay);
                Box::new(move |v| antigravity_install(v, &block).map(Some))
            }
            (Agent::Cursor, false) => Box::new(|v| groups_uninstall(v, "cursor").map(Some)),
            (Agent::Cursor, true) => {
                let command = relay.command(Shell::Cmd, "--agent cursor");
                Box::new(move |v| cursor_install(v, &command).map(Some))
            }
            (Agent::Codex, false) => Box::new(|v| groups_uninstall(v, "codex").map(Some)),
            (Agent::Codex, true) => {
                let command = relay.command(Shell::Cmd, "--agent codex");
                Box::new(move |v| codex_install(v, &command).map(Some))
            }
            (Agent::Copilot, false) => Box::new(copilot_uninstall),
            (Agent::Copilot, true) => {
                let entries: Vec<(String, Value)> = COPILOT_EVENTS
                    .iter()
                    .map(|(event, timeout)| (event.to_string(), copilot_entry(relay, event, *timeout)))
                    .collect();
                Box::new(move |v| copilot_install(v, &entries).map(Some))
            }
            (Agent::Muse, false) => Box::new(|v| groups_uninstall(v, "muse").map(Some)),
            (Agent::Muse, true) => {
                let commands: Vec<(String, String, u64)> = MUSE_EVENTS
                    .iter()
                    .map(|(event, seconds)| {
                        let command = relay.command(Shell::Cmd, &format!("--agent muse {event}"));
                        (event.to_string(), command, seconds * 1000)
                    })
                    .collect();
                Box::new(move |v| muse_install(v, &commands).map(Some))
            }
            // Plugins are whole files (see `plugin`), never merged into JSON.
            (Agent::OpenCode | Agent::Amp | Agent::Hermes, _) => {
                Box::new(|_| Err(crate::i18n::t("This agent takes a plugin, not hook entries.")))
            }
        }
    }

    /// True when the agent's config already routes to Coucou. Never fails: a
    /// file we cannot read just reads as "not installed".
    fn installed(self, home: &Path) -> bool {
        let files = self.files(home);
        if matches!(self, Agent::OpenCode | Agent::Amp | Agent::Hermes) {
            return std::fs::read_to_string(&files[0]).is_ok_and(|text| is_our_plugin(&text));
        }
        let json = || {
            config_file::read(&files[0])
                .ok()
                .flatten()
                .and_then(|b| config_file::parse_json(Some(&b), "").ok())
                .unwrap_or_else(|| json!({}))
        };
        match self {
            Agent::Gemini => groups_have_ours(&json(), "gemini"),
            Agent::Antigravity => json().get("ambxst-robo").is_some_and(antigravity_is_ours),
            Agent::Cursor => groups_have_ours(&json(), "cursor"),
            Agent::Codex => groups_have_ours(&json(), "codex"),
            Agent::Copilot => json()
                .get("hooks")
                .and_then(Value::as_object)
                .is_some_and(|h| h.values().filter_map(Value::as_array).flatten().any(copilot_entry_is_ours)),
            Agent::Muse => groups_have_ours(&json(), "muse"),
            Agent::OpenCode | Agent::Amp | Agent::Hermes => false,
        }
    }

    /// Whether the island can answer this agent's permission requests. Must
    /// match `takes_decisions` in the relay (hook/src/reply.rs).
    fn approvals(self) -> bool {
        matches!(self, Agent::Codex | Agent::Copilot | Agent::Muse | Agent::Hermes)
    }
}

// ── Strings shown in Settings ─────────────────────────────────────────────────

// English keys, shown in the interface language (i18n.rs). Agent names are not translated.

impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Agent::Gemini => "Gemini CLI",
            Agent::Antigravity => "Antigravity",
            Agent::Cursor => "Cursor Agent",
            Agent::Codex => "Codex",
            Agent::Copilot => "GitHub Copilot CLI",
            Agent::Muse => "Muse Code",
            Agent::OpenCode => "OpenCode",
            Agent::Amp => "Amp",
            Agent::Hermes => "Hermes Agent",
        }
    }

    /// What to do once the file is written, shown with the result.
    fn note(self) -> String {
        use crate::i18n::t;
        match self {
            Agent::Gemini => t("Start a new Gemini CLI session to pick the hooks up."),
            Agent::Antigravity => t("Start a new Antigravity conversation to pick the hooks up."),
            Agent::Cursor => t("Restart Cursor to pick the hooks up."),
            Agent::Codex => t("Codex runs new hooks only once you trust them: start Codex and review them once with /hooks."),
            Agent::Copilot => t("Start a new Copilot CLI session to pick the hooks up."),
            Agent::Muse => t("Start a new Muse Code session to pick the hooks up."),
            Agent::OpenCode => t("Restart OpenCode to load the plugin."),
            Agent::Amp => t("Restart Amp to load the plugin."),
            // Robo turns the plugin on itself when it finds the hermes command (hermes_activate).
            Agent::Hermes if find_hermes(&platform::home_dir()).is_some() => {
                t("Start a new Hermes session to pick the plugin up.")
            }
            Agent::Hermes => t("Turn it on once with `hermes plugins enable ambxst_robo`, then start a new Hermes session."),
        }
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    pub id: &'static str,
    pub name: &'static str,
    pub installed: bool,
    /// The file (or files, one per line) Coucou writes.
    pub path: String,
    pub hook_ready: bool,
    /// The island can allow or deny this agent's permission requests.
    pub approvals: bool,
    pub note: String,
}

fn find(id: &str) -> Result<Agent, String> {
    Agent::from_id(id).ok_or_else(|| crate::i18n::tf("Unknown agent \"{id}\".", &[("id", id)]))
}

pub fn list() -> Vec<AgentStatus> {
    let home = platform::home_dir();
    let hook_ready = settings::hook_exe_path().exists();
    Agent::ALL
        .iter()
        .map(|&a| AgentStatus {
            id: a.id(),
            name: a.name(),
            installed: a.installed(&home),
            path: a.files(&home).iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n"),
            hook_ready,
            approvals: a.approvals(),
            note: a.note(),
        })
        .collect()
}

pub fn preview(id: &str, install: bool) -> Result<Plan, String> {
    let agent = find(id)?;
    config_file::preview(&agent.edits(&platform::home_dir(), &Relay::current(), install))
}

/// Only ever called from an explicit click. Returns the backups taken, one per line.
pub fn apply(id: &str, install: bool, fingerprint: &str) -> Result<String, String> {
    let agent = find(id)?;
    let home = platform::home_dir();
    let backups = apply_in(agent, &home, &Relay::current(), install, fingerprint)?;
    // The plugin does nothing until Hermes enables it and selects its approval
    // transport: done here when the hermes command is found, so one click is
    // all it takes. Removing undoes exactly that.
    if agent == Agent::Hermes {
        if let Some(bin) = find_hermes(&home) {
            hermes_activate(install, &|args| run_hermes(&bin, args));
        }
    }
    Ok(backups)
}

fn apply_in(agent: Agent, home: &Path, relay: &Relay, install: bool, fingerprint: &str) -> Result<String, String> {
    let backups = config_file::apply(&agent.edits(home, relay, install), fingerprint)?;
    // Hermes loads every folder under plugins/: an empty `coucou` one goes too.
    if agent == Agent::Hermes && !install {
        if let Some(dir) = agent.files(home)[0].parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
    Ok(backups.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n"))
}

// ── Hermes: enabling the plugin and its approval transport ───────────────────

/// The plugin's key and the transport name it registers (HERMES_PLUGIN).
const HERMES_PLUGIN_KEY: &str = "ambxst_robo";
const HERMES_TRANSPORT_KEY: &str = "security.approval.transport";
const HERMES_FALLBACK_KEY: &str = "security.approval.transport_fallback";
/// Hermes's own default (hermes_cli/config_defaults.py "security"."approval").
const HERMES_TRANSPORT_DEFAULT: &str = "builtin";
/// How long one hermes command may take (enable reloads a running gateway).
const HERMES_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The `hermes` command: on PATH, else where its installer links it.
pub(crate) fn find_hermes(home: &Path) -> Option<PathBuf> {
    let is_exec = |p: &Path| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    };
    if let Some(path) = std::env::var_os("PATH") {
        if let Some(found) = std::env::split_paths(&path).map(|d| d.join("hermes")).find(|p| is_exec(p)) {
            return Some(found);
        }
    }
    Some(home.join(".local/bin/hermes")).filter(|p| is_exec(p))
}

/// Runs `hermes <args>` with no terminal to prompt on (stdin closed) and a
/// time limit. Its trimmed stdout, or why it failed.
fn run_hermes(bin: &Path, args: &[&str]) -> Result<String, String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("NO_COLOR", "1")
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + HERMES_COMMAND_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    use std::io::Read;
                    let _ = pipe.read_to_string(&mut out);
                }
                return if status.success() { Ok(out.trim().to_string()) } else { Err(format!("exit {status}")) };
            }
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timed out".into());
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Install: enable the plugin, select its approval transport, and fall back to
/// Hermes's own prompt when Robo gives no answer. A transport another plugin
/// already has is left alone. Remove: unset both keys (Hermes's defaults come
/// back) while the transport is still ours, and disable the plugin. Failures
/// are logged, never fatal: the plugin files are already right, and the note
/// says how to turn it on by hand.
fn hermes_activate(install: bool, run: &dyn Fn(&[&str]) -> Result<String, String>) {
    let step = |args: &[&str]| {
        if let Err(e) = run(args) {
            crate::log::line(format!("agent hooks: `hermes {}` failed: {e}", args.join(" ")));
        }
    };
    // `config get` prints the resolved value (Hermes's default when unset); a
    // failure reads as unset.
    let transport = run(&["config", "get", HERMES_TRANSPORT_KEY])
        .map(|v| v.trim().trim_matches('"').to_lowercase())
        .unwrap_or_default();
    let ours = transport == HERMES_PLUGIN_KEY;
    if install {
        step(&["plugins", "enable", HERMES_PLUGIN_KEY]);
        if ours || transport.is_empty() || transport == HERMES_TRANSPORT_DEFAULT {
            step(&["config", "set", HERMES_TRANSPORT_KEY, HERMES_PLUGIN_KEY]);
            step(&["config", "set", HERMES_FALLBACK_KEY, "builtin"]);
        } else {
            crate::log::line(format!("agent hooks: Hermes already uses the approval transport {transport:?}: left alone"));
        }
        return;
    }
    if ours {
        step(&["config", "unset", HERMES_TRANSPORT_KEY]);
        step(&["config", "unset", HERMES_FALLBACK_KEY]);
    }
    step(&["plugins", "disable", HERMES_PLUGIN_KEY]);
}

// ── Shared JSON helpers ───────────────────────────────────────────────────────

fn unexpected(what: &str) -> String {
    crate::i18n::tf("{what} has an unexpected type — Robo has not touched it.", &[("what", what)])
}

/// `root[key]` as an object to edit: absent is empty, anything else is refused.
fn object_at(root: &Map<String, Value>, key: &str) -> Result<Map<String, Value>, String> {
    match root.get(key) {
        None => Ok(Map::new()),
        Some(Value::Object(m)) => Ok(m.clone()),
        Some(_) => Err(unexpected(&format!("\"{key}\""))),
    }
}

/// `hooks[event]` as a list to edit: absent is empty, anything else is refused.
fn list_at(hooks: &Map<String, Value>, event: &str) -> Result<Vec<Value>, String> {
    match hooks.get(event) {
        None => Ok(Vec::new()),
        Some(Value::Array(list)) => Ok(list.clone()),
        Some(_) => Err(unexpected(&format!("\"hooks\".\"{event}\""))),
    }
}

/// A command line written by Coucou for `agent`.
fn is_our_command(command: Option<&Value>, agent: &str) -> bool {
    command
        .and_then(Value::as_str)
        .is_some_and(|c| c.contains(MARKER) && c.contains(&format!("--agent {agent}")))
}

/// Claude-style groups (`{"matcher"?, "hooks": [{"command"}]}`, or a legacy
/// flat `{"command"}`) without Coucou's entries for `agent`. A group left
/// empty goes; everything else stays exactly as it was.
fn without_ours_in_groups(groups: &[Value], agent: &str) -> Vec<Value> {
    groups
        .iter()
        .filter_map(|group| {
            if is_our_command(group.get("command"), agent) {
                return None;
            }
            let Some(inner) = group.get("hooks").and_then(Value::as_array) else {
                return Some(group.clone());
            };
            let kept: Vec<Value> =
                inner.iter().filter(|h| !is_our_command(h.get("command"), agent)).cloned().collect();
            if kept.len() == inner.len() {
                return Some(group.clone());
            }
            if kept.is_empty() {
                return None;
            }
            let mut group = group.clone();
            group["hooks"] = Value::Array(kept);
            Some(group)
        })
        .collect()
}

/// `root` with one Coucou group per event, built by `group(event)`. Earlier
/// Coucou entries for `agent` are replaced; nobody else's are touched.
fn groups_install(
    root: &Value,
    agent: &str,
    events: impl IntoIterator<Item = (String, Value)>,
) -> Result<Map<String, Value>, String> {
    let mut root = root.as_object().cloned().unwrap_or_default();
    let mut hooks = object_at(&root, "hooks")?;
    for (event, group) in events {
        let mut list = without_ours_in_groups(&list_at(&hooks, &event)?, agent);
        list.push(group);
        hooks.insert(event, Value::Array(list));
    }
    root.insert("hooks".into(), Value::Object(hooks));
    Ok(root)
}

/// `root` without any Coucou group for `agent`; an event left empty goes, and
/// so does `hooks` when nothing is left in it.
fn groups_uninstall(root: &Value, agent: &str) -> Result<Value, String> {
    let mut root = root.as_object().cloned().unwrap_or_default();
    if !root.contains_key("hooks") {
        return Ok(Value::Object(root));
    }
    let hooks = object_at(&root, "hooks")?;
    let mut out = Map::new();
    for (event, value) in hooks {
        match value.as_array() {
            Some(list) => {
                let kept = without_ours_in_groups(list, agent);
                if !kept.is_empty() {
                    out.insert(event, Value::Array(kept));
                }
            }
            None => {
                out.insert(event, value);
            }
        }
    }
    if out.is_empty() {
        root.remove("hooks");
    } else {
        root.insert("hooks".into(), Value::Object(out));
    }
    Ok(Value::Object(root))
}

fn groups_have_ours(root: &Value, agent: &str) -> bool {
    let ours = |group: &Value| {
        is_our_command(group.get("command"), agent)
            || group
                .get("hooks")
                .and_then(Value::as_array)
                .is_some_and(|inner| inner.iter().any(|h| is_our_command(h.get("command"), agent)))
    };
    root.get("hooks")
        .and_then(Value::as_object)
        .is_some_and(|hooks| hooks.values().filter_map(Value::as_array).flatten().any(ours))
}

// ── Gemini CLI — ~/.gemini/settings.json ──────────────────────────────────────
//
// Claude-style groups with a `*` matcher and timeouts in milliseconds. The
// event name the relay should report goes on the command line. On Windows,
// Gemini CLI runs hooks with `powershell -Command`. AfterModel is left out: it
// fires on every response chunk and would flood the island.

const GEMINI_EVENTS: &[(&str, &str, u64)] = &[
    ("SessionStart", "SessionStart", 10000),
    ("SessionEnd", "SessionEnd", 10000),
    ("BeforeTool", "PreToolUse", 5000),
    ("AfterTool", "PostToolUse", 5000),
    ("BeforeAgent", "UserPromptSubmit", 5000),
    ("AfterAgent", "Stop", 5000),
];

fn gemini_install(root: &Value, commands: &[(String, String, u64)]) -> Result<Value, String> {
    let events = commands.iter().map(|(event, command, timeout)| {
        (
            event.clone(),
            json!({ "matcher": "*", "hooks": [{ "type": "command", "command": command, "timeout": timeout }] }),
        )
    });
    groups_install(root, "gemini", events).map(Value::Object)
}

// ── Antigravity — ~/.gemini/config/hooks.json ─────────────────────────────────
//
// Hooks are named groups at the top level; Coucou's is `coucou`. Tool events
// take matcher groups, lifecycle events take handlers directly; timeouts are
// in seconds. Merge and removal come from #298 (kobaltgit). The relay answers
// PreToolUse with "{}" — no decision — never with an allow: Antigravity's own
// permission rules stay in charge.

const ANTIGRAVITY_TOOL_EVENTS: &[&str] = &["PreToolUse", "PostToolUse"];
const ANTIGRAVITY_LIFECYCLE_EVENTS: &[&str] = &["PreInvocation", "PostInvocation", "Stop"];

fn antigravity_block(relay: &Relay) -> Value {
    let handler = |event: &str| {
        json!({
            "type": "command",
            "command": relay.command(Shell::Cmd, &format!("--agent antigravity {event}")),
            "timeout": 10,
        })
    };
    let mut block = Map::new();
    for event in ANTIGRAVITY_TOOL_EVENTS {
        block.insert((*event).into(), json!([{ "matcher": "*", "hooks": [handler(event)] }]));
    }
    for event in ANTIGRAVITY_LIFECYCLE_EVENTS {
        block.insert((*event).into(), json!([handler(event)]));
    }
    Value::Object(block)
}

/// A `coucou` group Coucou wrote (it runs the relay as `--agent antigravity`).
fn antigravity_is_ours(group: &Value) -> bool {
    let text = group.to_string();
    text.contains(MARKER) && text.contains("--agent antigravity")
}

fn antigravity_install(root: &Value, block: &Value) -> Result<Value, String> {
    let mut root = root.as_object().cloned().unwrap_or_default();
    if root.get("ambxst-robo").is_some_and(|g| !antigravity_is_ours(g)) {
        return Err(crate::i18n::t("A hook group named \"ambxst-robo\" that Robo did not write is already there — Robo has not touched it."));
    }
    root.insert("ambxst-robo".into(), block.clone());
    Ok(Value::Object(root))
}

/// Removes Coucou's group, and only if it is Coucou's.
fn antigravity_uninstall(root: &Value) -> Result<Value, String> {
    let mut root = root.as_object().cloned().unwrap_or_default();
    if root.get("ambxst-robo").is_some_and(antigravity_is_ours) {
        root.remove("ambxst-robo");
    }
    Ok(Value::Object(root))
}

// ── Cursor Agent — ~/.cursor/hooks.json ───────────────────────────────────────
//
// `{"version": 1, "hooks": {"<event>": [{"command": …}]}}`, camelCase events
// (from #231, BeyondBirthday07). The relay maps them, turns a stop with
// `status: "error"` into StopFailure, and prints nothing back: no permission is
// ever given on Cursor's behalf. Every session lands on the one `agent_cursor`
// pill.

const CURSOR_EVENTS: &[&str] = &[
    "sessionStart",
    "sessionEnd",
    "beforeSubmitPrompt",
    "preToolUse",
    "postToolUse",
    "postToolUseFailure",
    "stop",
];

fn cursor_install(root: &Value, command: &str) -> Result<Value, String> {
    let events = CURSOR_EVENTS.iter().map(|e| (e.to_string(), json!({ "command": command })));
    let mut root = groups_install(root, "cursor", events)?;
    root.entry("version").or_insert(json!(1));
    Ok(Value::Object(root))
}

// ── Codex — ~/.codex/hooks.json ───────────────────────────────────────────────
//
// Claude-style groups without a matcher, timeouts in seconds; Codex sends the
// event name in the payload. PermissionRequest waits for the island (120 s,
// with a status line shown in Codex meanwhile) and is answered with Claude
// Code's hookSpecificOutput — only after a click. Codex runs hook commands with
// `cmd /C` on Windows and `$SHELL -lc` elsewhere, and only once the user has
// trusted them with /hooks.

const CODEX_EVENTS: &[(&str, u64)] = &[
    ("SessionStart", 10),
    ("UserPromptSubmit", 10),
    ("PreToolUse", 10),
    ("PermissionRequest", 120),
    ("PostToolUse", 10),
    ("Stop", 10),
    ("SubagentStart", 10),
    ("SubagentStop", 10),
    ("Interrupt", 3),
    ("SessionEnd", 3),
];

const CODEX_WAITING: &str = "Waiting for your answer in the island (Robo)";

fn codex_install(root: &Value, command: &str) -> Result<Value, String> {
    let events = CODEX_EVENTS.iter().map(|(event, timeout)| {
        let mut hook = json!({ "type": "command", "command": command, "timeout": timeout });
        if *event == "PermissionRequest" {
            hook["statusMessage"] = json!(CODEX_WAITING);
        }
        (event.to_string(), json!({ "hooks": [hook] }))
    });
    groups_install(root, "codex", events).map(Value::Object)
}

// ── GitHub Copilot CLI — ~/.copilot/hooks/coucou.json ─────────────────────────
//
// A file of Coucou's own in Copilot's hooks folder: camelCase events, each
// entry `{"type": "command", "bash": …, "timeoutSec": N}`, plus `powershell`
// on Windows, where Copilot runs that one. The event goes on the command line
// because Copilot does not put it in the payload. Copilot is fail-closed on
// permissionRequest: the relay always answers it with valid JSON — "ask" when
// nobody clicked. Removing the last of Coucou's entries removes the file.

const COPILOT_EVENTS: &[(&str, u64)] = &[
    ("sessionStart", 10),
    ("userPromptSubmitted", 10),
    ("preToolUse", 10),
    ("permissionRequest", 120),
    ("postToolUse", 10),
    ("agentStop", 10),
    ("sessionEnd", 3),
    ("notification", 10),
];

fn copilot_entry(relay: &Relay, event: &str, timeout: u64) -> Value {
    let args = format!("--agent copilot {event}");
    let mut entry = json!({ "type": "command", "bash": relay.command(Shell::Sh, &args), "timeoutSec": timeout });
    if relay.windows {
        entry["powershell"] = json!(relay.command(Shell::PowerShell, &args));
    }
    entry
}

fn copilot_entry_is_ours(entry: &Value) -> bool {
    ["bash", "powershell", "command"].iter().any(|k| is_our_command(entry.get(*k), "copilot"))
}

fn copilot_install(root: &Value, entries: &[(String, Value)]) -> Result<Value, String> {
    let mut root = root.as_object().cloned().unwrap_or_default();
    let mut hooks = object_at(&root, "hooks")?;
    for (event, entry) in entries {
        let mut list = list_at(&hooks, event)?;
        list.retain(|e| !copilot_entry_is_ours(e));
        list.push(entry.clone());
        hooks.insert(event.clone(), Value::Array(list));
    }
    root.insert("hooks".into(), Value::Object(hooks));
    root.insert("version".into(), json!(1));
    Ok(Value::Object(root))
}

fn copilot_uninstall(root: &Value) -> Result<Option<Value>, String> {
    let mut root = root.as_object().cloned().unwrap_or_default();
    if root.contains_key("hooks") {
        let mut hooks = object_at(&root, "hooks")?;
        for list in hooks.values_mut() {
            if let Value::Array(entries) = list {
                entries.retain(|e| !copilot_entry_is_ours(e));
            }
        }
        hooks.retain(|_, v| !v.as_array().is_some_and(Vec::is_empty));
        if hooks.is_empty() {
            root.remove("hooks");
        } else {
            root.insert("hooks".into(), Value::Object(hooks));
        }
    }
    // Nothing of anyone else's left: the file was Coucou's, and goes.
    if root.keys().all(|k| k == "version") {
        return Ok(None);
    }
    Ok(Some(Value::Object(root)))
}

// ── Muse Code — ~/.config/muse/settings.json ──────────────────────────────────
//
// Claude-style groups with a `*` matcher, PascalCase events, timeouts in
// milliseconds. Permission requests get the island's card and a bare
// permissionDecision back.

const MUSE_EVENTS: &[(&str, u64)] = &[
    ("SessionStart", 10),
    ("UserPromptSubmit", 5),
    ("PreToolUse", 5),
    ("PermissionRequest", 120),
    ("PostToolUse", 5),
    ("Stop", 5),
    ("SessionEnd", 3),
];

fn muse_install(root: &Value, commands: &[(String, String, u64)]) -> Result<Value, String> {
    let fresh = root.as_object().is_none_or(Map::is_empty);
    let events = commands.iter().map(|(event, command, timeout)| {
        (
            event.clone(),
            json!({ "matcher": "*", "hooks": [{ "type": "command", "command": command, "timeout": timeout }] }),
        )
    });
    let mut root = groups_install(root, "muse", events)?;
    if fresh {
        root.insert("schema_version".into(), json!(1));
    }
    Ok(Value::Object(root))
}

// ── Plugins: OpenCode, Amp, Hermes ────────────────────────────────────────────
//
// These agents load code rather than run hook commands. The Mac's plugins
// start `/bin/sh` on a script at a macOS path; these start the relay itself,
// at this machine's path, with no shell in between. Every one is
// fire-and-forget: the agent never waits on Coucou, and if Coucou is closed
// nothing happens. None of them ever answers a permission: Hermes keeps its
// approvals (as on the Mac), and Amp's steps come from `tool.result` so the
// plugin never has to return a verdict from `tool.call`.

/// Every plugin file Coucou writes says so; only such a file is replaced or removed.
const GENERATED: &str = "generated by Ambxst Robo";

fn is_our_plugin(text: &str) -> bool {
    text.contains(GENERATED)
}

fn plugin_edit(path: PathBuf, content: String, install: bool) -> FileEdit<'static> {
    let label = path.display().to_string();
    let name = label.clone();
    let edit = config_file::text_edit(label, move |current| match (install, current) {
        (_, Some(text)) if !is_our_plugin(text) => {
            Err(crate::i18n::tf("{name} wasn't written by Robo — Robo has not touched it.", &[("name", &name.to_string())]))
        }
        (true, _) => Ok(Some(content.clone())),
        (false, _) => Ok(None),
    });
    FileEdit { path, edit }
}

const OPENCODE_PLUGIN: &str = r#"// Ambxst Robo plugin for OpenCode — generated by Ambxst Robo.
// Forwards OpenCode's events to Coucou's relay (ambxst-robo-hook), fire-and-forget:
// OpenCode never waits on it, and nothing happens when Coucou is closed.
import { spawn } from 'node:child_process';

const HOOK = {HOOK};
const EVENT_MAP = {
  'session.created': 'SessionStart',
  'session.idle': 'Stop',
  'session.error': 'StopFailure',
  'session.deleted': 'SessionEnd',
};

function forward(hook_event_name, payload) {
  try {
    const p = spawn(HOOK, ['--agent', 'opencode'], {
      stdio: ['pipe', 'ignore', 'ignore'],
      detached: process.platform !== 'win32',
      windowsHide: true,
    });
    p.on('error', () => {});
    p.stdin.on('error', () => {});
    p.stdin.end(JSON.stringify({ hook_event_name, ...payload }) + '\n');
    p.unref();
  } catch {}
}

export const AmbxstRoboPlugin = async ({ directory } = {}) => ({
  event: async ({ event }) => {
    const hook_event_name = EVENT_MAP[event?.type];
    if (!hook_event_name) return;
    const props = event?.properties || {};
    forward(hook_event_name, {
      session_id: props.sessionID || props.info?.id || event?.sessionID || '',
      cwd: directory || '',
    });
  },
  'tool.execute.before': async (input, output) => {
    forward('PreToolUse', {
      session_id: input?.sessionID || '',
      cwd: directory || '',
      tool_name: typeof input?.tool === 'string' ? input.tool : '',
      tool_input: output?.args ?? input?.input ?? null,
    });
  },
  'tool.execute.after': async (input) => {
    forward('PostToolUse', {
      session_id: input?.sessionID || '',
      cwd: directory || '',
      tool_name: typeof input?.tool === 'string' ? input.tool : '',
    });
  },
});

// OpenCode 2 only loads a plugin from plugins/ through a default export with
// an `id` and a `setup` (upstream 3b14a8f). Where its context offers the v2
// tool hooks and event stream, those carry the events and are left out of the
// returned v1 hooks, so nothing arrives twice.
export default {
  id: 'ambxst-robo',
  setup: async (ctx = {}) => {
    const hooks = await AmbxstRoboPlugin(ctx);
    if (typeof ctx.tool?.hook === 'function') {
      try {
        ctx.tool.hook('execute.before', hooks['tool.execute.before']);
        ctx.tool.hook('execute.after', hooks['tool.execute.after']);
        delete hooks['tool.execute.before'];
        delete hooks['tool.execute.after'];
      } catch {}
    }
    if (typeof ctx.event?.subscribe === 'function') {
      const onEvent = hooks.event;
      delete hooks.event;
      (async () => {
        try {
          for await (const event of ctx.event.subscribe()) await onEvent({ event });
        } catch {}
      })();
    }
    return hooks;
  },
  server: AmbxstRoboPlugin,
};
"#;

const AMP_PLUGIN: &str = r#"// Ambxst Robo plugin for Amp — generated by Ambxst Robo.
// Forwards Amp's events to Coucou's relay (ambxst-robo-hook), fire-and-forget and
// display only: Amp never waits on it, and it never decides anything for Amp.
import { spawn } from 'node:child_process';

const HOOK = {HOOK};

function forward(hook_event_name: string, fields: Record<string, unknown>): void {
  try {
    const p = spawn(HOOK, ['--agent', 'amp'], {
      stdio: ['pipe', 'ignore', 'ignore'],
      detached: process.platform !== 'win32',
      windowsHide: true,
    });
    p.on('error', () => {});
    p.stdin?.on('error', () => {});
    p.stdin?.end(JSON.stringify({ hook_event_name, ...fields }) + '\n');
    p.unref();
  } catch {}
}

export default function (amp: any): void {
  const session = (e: any) => ({ session_id: e?.thread?.id ?? '' });
  amp.on('session.start', (e: any) => { forward('SessionStart', session(e)); });
  amp.on('agent.start', (e: any) => {
    forward('UserPromptSubmit', { ...session(e), prompt: typeof e?.message === 'string' ? e.message : '' });
  });
  // A step per tool once it has run: listening to tool.call would mean
  // returning a verdict for Amp, and Coucou never makes one.
  amp.on('tool.result', (e: any) => {
    forward('PreToolUse', { ...session(e), tool_name: typeof e?.tool === 'string' ? e.tool : '', tool_input: e?.input ?? null });
  });
  amp.on('agent.end', (e: any) => { forward('Stop', { ...session(e), status: e?.status ?? '' }); });
}
"#;

const HERMES_PLUGIN: &str = r#"# Ambxst Robo plugin for Hermes Agent — generated by Ambxst Robo.
# Session and tool events go to Robo's relay (ambxst-robo-hook), fire-and-forget:
# Hermes never waits on them.
# Approvals: the plugin registers the approval transport "ambxst_robo" (Robo
# selects it in config.yaml with transport_fallback: builtin). A flagged command
# then comes up as a card in the notch; Allow answers "once", Deny "deny". With
# no answer (Robo closed, card dismissed, relay missing) present() raises, and
# Hermes asks in its own prompt as if Robo were not installed.
import json, os, subprocess, threading

HOOK = {HOOK}
TRANSPORT = 'ambxst_robo'
_current_session_id = ''
# request_id -> (session_id, surface), from pre_approval_request (fired just before
# present, on the approval's own thread: present runs on a worker thread that does
# not see the turn's context, so the surface is read there).
_approval_sessions = {}
# Local clients: a person at this machine, who can see the notch. Anything else
# (telegram, discord, ...) is answered on that platform, never kept waiting here.
LOCAL_SURFACES = ('cli', 'tui', 'desktop', 'acp')
_has_transport = False


def _spawn():
    extra = {'start_new_session': True} if os.name != 'nt' else {
        'creationflags': getattr(subprocess, 'CREATE_NO_WINDOW', 0)}
    return subprocess.Popen([HOOK, '--agent', 'hermes'], stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, **extra)


def _fire(fields):
    """Non-blocking: start the relay and return at once. Reaps it in a thread."""
    def _run():
        try:
            p = _spawn()
            p.communicate(json.dumps(fields).encode() + b'\n', timeout=5)
        except Exception:
            pass
    threading.Thread(target=_run, daemon=True).start()


def _ask(fields, timeout):
    """Blocking: the relay's answer line ({"choice": ...}), or None."""
    p = _spawn()
    try:
        out, _ = p.communicate(json.dumps(fields).encode() + b'\n', timeout=timeout)
    except subprocess.TimeoutExpired:
        p.kill()
        p.communicate()
        return None
    for line in out.decode('utf-8', 'replace').splitlines():
        line = line.strip()
        if line.startswith('{'):
            try:
                return json.loads(line).get('choice')
            except Exception:
                return None
    return None


def _choice(answer, allowed):
    """The island's answer as one of the host's allowed choices, or None."""
    if answer == 'deny':
        return 'deny' if 'deny' in allowed else None
    if answer in ('once', 'session', 'always'):
        for c in (answer, 'session', 'once') if answer == 'always' else (answer, 'once'):
            if c in allowed:
                return c
    return None


def present(request):
    sid, surface = _approval_sessions.pop(request.request_id, ('', ''))
    sid = sid or _current_session_id
    # Hermes's request.surface says only "cli" or "gateway" (every gateway client,
    # local or not); without the session's own surface only "cli" counts as local.
    local = surface in LOCAL_SURFACES if surface else request.surface == 'cli'
    if not local:
        raise RuntimeError('not a local session: Hermes asks on its own surface')
    # Leave the host a little time to fall back to its own prompt.
    timeout = max(1.0, min(float(request.timeout_seconds or 120) - 5.0, 115.0))
    answer = _ask({'hook_event_name': 'PermissionRequest', 'session_id': sid,
                   'tool_name': 'terminal',
                   'tool_input': {'command': request.command, 'description': request.description}},
                  timeout)
    choice = _choice(answer, tuple(request.allowed_choices))
    if choice is None:
        # No decision: with transport_fallback: builtin Hermes asks in its own prompt.
        raise RuntimeError('Ambxst Robo gave no decision')
    return request.respond(choice)


def register(ctx):
    global _has_transport

    def _surface():
        try:
            return (ctx.session_surface() or '').lower() if hasattr(ctx, 'session_surface') else ''
        except Exception:
            return ''

    if hasattr(ctx, 'register_approval_transport'):
        try:
            ctx.register_approval_transport(TRANSPORT, present)
            _has_transport = True
        except Exception:
            _has_transport = False

    def on_session_start(**kwargs):
        global _current_session_id
        sid = kwargs.get('session_id', '')
        _current_session_id = sid
        platform = kwargs.get('platform', 'cli') or 'cli'
        _fire({'hook_event_name': 'SessionStart', 'session_id': sid, 'platform': platform})

    def on_session_end(**kwargs):
        # Stop comes from post_llm_call, which has the last answer.
        if kwargs.get('interrupted'):
            _fire({'hook_event_name': 'StopFailure', 'session_id': kwargs.get('session_id', '')})

    def post_llm_call(**kwargs):
        _fire({'hook_event_name': 'Stop',
               'session_id': kwargs.get('session_id', '') or _current_session_id,
               'last_assistant_message': kwargs.get('assistant_response', '')})

    def pre_tool_call(**kwargs):
        _fire({'hook_event_name': 'PreToolUse',
               'session_id': kwargs.get('session_id', '') or _current_session_id,
               'tool_name': kwargs.get('tool_name', ''),
               'tool_input': kwargs.get('args') or {}})

    def post_tool_call(**kwargs):
        _fire({'hook_event_name': 'PostToolUse',
               'session_id': kwargs.get('session_id', '') or _current_session_id,
               'tool_name': kwargs.get('tool_name', '')})

    def pre_approval_request(**kwargs):
        sid = kwargs.get('session_id', '') or kwargs.get('session_key', '') or _current_session_id
        if _has_transport and kwargs.get('surface') == 'transport:' + TRANSPORT:
            # Our own transport presents it next: remember whose it is.
            if kwargs.get('request_id'):
                _approval_sessions[kwargs['request_id']] = (sid, _surface())
            return
        # Another surface asks (older Hermes, or a different transport): observer only.
        _fire({'hook_event_name': 'PreToolUse',
               'session_id': sid,
               'tool_name': '⏳ Approval pending in Hermes',
               'tool_input': {'command': kwargs.get('command', ''),
                              'description': kwargs.get('description', '')}})

    ctx.register_hook('on_session_start', on_session_start)
    ctx.register_hook('on_session_end', on_session_end)
    ctx.register_hook('post_llm_call', post_llm_call)
    ctx.register_hook('pre_tool_call', pre_tool_call)
    ctx.register_hook('post_tool_call', post_tool_call)
    ctx.register_hook('pre_approval_request', pre_approval_request)
"#;

const HERMES_PLUGIN_YAML: &str = r#"name: ambxst_robo
version: "1.1"
description: Ambxst Robo island integration — generated by Ambxst Robo
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_file::tests::scratch;

    fn linux() -> Relay {
        Relay { exe: "/home/me/.local/share/ambxst-robo/bin/ambxst-robo-hook".into(), windows: false }
    }

    fn windows(exe: &str) -> Relay {
        Relay { exe: exe.into(), windows: true }
    }

    const WIN: &str = r"C:\Users\me\AppData\Local\Robo\bin\ambxst-robo-hook.exe";
    const WIN_SPACE: &str = r"C:\Users\Jane O'Neil\AppData\Local\Robo\bin\ambxst-robo-hook.exe";

    /// Installs then uninstalls `agent` in a fresh home holding `existing` in
    /// its first file, and returns (installed file, uninstalled file).
    fn round_trip(agent: Agent, existing: Option<&str>) -> (PathBuf, Value, Option<Value>) {
        // Tests run in parallel: every round trip gets a home of its own.
        static RUN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let run = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let home = scratch(&format!("agent-{}-{run}", agent.id()));
        let file = agent.files(&home)[0].clone();
        if let Some(text) = existing {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, text).unwrap();
        }
        let relay = linux();
        let plan = config_file::preview(&agent.edits(&home, &relay, true)).unwrap();
        assert!(plan.diff.contains(MARKER), "{}", plan.diff);
        apply_in(agent, &home, &relay, true, &plan.fingerprint).unwrap();
        assert!(agent.installed(&home), "{agent:?} should read as installed");
        let installed = read_json(&file);

        let plan = config_file::preview(&agent.edits(&home, &relay, false)).unwrap();
        apply_in(agent, &home, &relay, false, &plan.fingerprint).unwrap();
        assert!(!agent.installed(&home), "{agent:?} should read as removed");
        let removed = file.exists().then(|| read_json(&file));
        (home, installed, removed)
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn the_command_is_quoted_for_the_shell_that_runs_it() {
        assert_eq!(
            linux().command(Shell::Cmd, "--agent codex"),
            "'/home/me/.local/share/ambxst-robo/bin/ambxst-robo-hook' --agent codex"
        );
        let w = windows(WIN);
        assert_eq!(
            w.command(Shell::Sh, "Stop"),
            "\"C:/Users/me/AppData/Local/Robo/bin/ambxst-robo-hook.exe\" Stop"
        );
        assert_eq!(
            w.command(Shell::PowerShell, "--agent gemini Stop"),
            format!("& '{WIN}' --agent gemini Stop")
        );
        // A plain path is left bare, so cmd and PowerShell both run it.
        assert_eq!(w.command(Shell::Cmd, "--agent cursor"), format!("{WIN} --agent cursor"));

        let spaced = windows(WIN_SPACE);
        assert_eq!(spaced.command(Shell::Cmd, "x"), format!("\"{WIN_SPACE}\" x"));
        assert_eq!(
            spaced.command(Shell::PowerShell, "x"),
            r"& 'C:\Users\Jane O''Neil\AppData\Local\Robo\bin\ambxst-robo-hook.exe' x"
        );
    }

    #[test]
    fn the_hook_path_is_one_shell_word_whatever_it_contains() {
        assert_eq!(sh_quote("/home/a b/x"), "'/home/a b/x'");
        assert_eq!(sh_quote(r#"/h/$(id)`x`\"y"#), r#"'/h/$(id)`x`\"y'"#);
        assert_eq!(sh_quote("/h/it's"), r"'/h/it'\''s'");
    }

    #[test]
    fn every_agent_id_is_a_valid_pill_name() {
        for agent in Agent::ALL {
            let id = agent.id();
            assert!(id.len() <= 24 && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
            assert_eq!(Agent::from_id(id), Some(*agent));
        }
        assert!(find("claude").is_err());
    }

    #[test]
    fn gemini_keeps_foreign_hooks_and_removes_only_its_own() {
        let existing = r#"{"theme":"dark","hooks":{"BeforeTool":[{"matcher":"other","hooks":[{"type":"command","command":"custom.exe"}]}]}}"#;
        let (home, installed, removed) = round_trip(Agent::Gemini, Some(existing));
        assert_eq!(installed["theme"], "dark");
        let before_tool = installed["hooks"]["BeforeTool"].as_array().unwrap();
        assert_eq!(before_tool.len(), 2);
        assert_eq!(before_tool[0]["matcher"], "other");
        assert_eq!(before_tool[1]["matcher"], "*");
        assert_eq!(before_tool[1]["hooks"][0]["timeout"], 5000);
        let cmd = before_tool[1]["hooks"][0]["command"].as_str().unwrap();
        assert!(cmd.ends_with("--agent gemini PreToolUse"), "{cmd}");
        assert!(installed["hooks"]["AfterModel"].is_null());
        assert_eq!(removed.unwrap(), serde_json::from_str::<Value>(existing).unwrap());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn installing_twice_leaves_one_entry_per_event() {
        let once = gemini_install(&json!({}), &[("BeforeTool".into(), "'x/ambxst-robo-hook' --agent gemini PreToolUse".into(), 5000)]).unwrap();
        let twice = gemini_install(&once, &[("BeforeTool".into(), "'y/ambxst-robo-hook' --agent gemini PreToolUse".into(), 5000)]).unwrap();
        assert_eq!(twice["hooks"]["BeforeTool"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn unexpected_types_are_refused_for_every_json_agent() {
        for agent in Agent::ALL {
            let home = scratch(&format!("odd-{}", agent.id()));
            let file = agent.files(&home)[0].clone();
            if file.extension().is_some_and(|e| e == "json") {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                let shaped: &[&str] = match agent {
                    Agent::Antigravity => &[r#"{"ambxst-robo":"nope"}"#],
                    _ => &[r#"{"hooks":"nope"}"#, r#"{"hooks":[1]}"#],
                };
                for odd in shaped.iter().copied().chain(["[1,2]", "{ broken", "\"text\""]) {
                    std::fs::write(&file, odd).unwrap();
                    let edits = agent.edits(&home, &linux(), true);
                    assert!(config_file::preview(&edits).is_err(), "{agent:?} accepted {odd}");
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), odd);
                }
            }
            let _ = std::fs::remove_dir_all(home);
        }
    }

    #[test]
    fn antigravity_gets_its_own_named_group_and_nothing_else_changes() {
        let existing = r#"{"my-guard":{"PreToolUse":[{"matcher":"run_command","hooks":[{"command":"/bin/guard"}]}]}}"#;
        let (home, installed, removed) = round_trip(Agent::Antigravity, Some(existing));
        assert_eq!(installed["my-guard"]["PreToolUse"][0]["matcher"], "run_command");
        let ours = &installed["ambxst-robo"];
        for event in ANTIGRAVITY_TOOL_EVENTS {
            assert_eq!(ours[event][0]["matcher"], "*");
            let cmd = ours[event][0]["hooks"][0]["command"].as_str().unwrap();
            assert!(cmd.ends_with(&format!("--agent antigravity {event}")), "{cmd}");
        }
        for event in ANTIGRAVITY_LIFECYCLE_EVENTS {
            assert_eq!(ours[event][0]["timeout"], 10);
            assert!(ours[event][0]["command"].as_str().unwrap().contains(MARKER));
        }
        assert_eq!(removed.unwrap(), serde_json::from_str::<Value>(existing).unwrap());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_robo_group_someone_else_wrote_is_neither_replaced_nor_removed() {
        let theirs = json!({ "ambxst-robo": { "Stop": [{ "command": "/bin/notify" }] } });
        assert!(antigravity_install(&theirs, &antigravity_block(&linux())).is_err());
        assert_eq!(antigravity_uninstall(&theirs).unwrap(), theirs);
    }

    #[test]
    fn on_windows_antigravity_runs_the_relay_path_quoted_only_when_needed() {
        let block = antigravity_block(&windows(WIN));
        assert_eq!(block["Stop"][0]["command"], format!("{WIN} --agent antigravity Stop"));
        let block = antigravity_block(&windows(WIN_SPACE));
        assert_eq!(block["Stop"][0]["command"], format!("\"{WIN_SPACE}\" --agent antigravity Stop"));
    }

    #[test]
    fn cursor_uses_its_native_format_and_keeps_the_users_hooks() {
        let existing = r#"{"version":1,"hooks":{"afterFileEdit":[{"command":"./format.sh"}],"stop":[{"command":"./notify.sh"}]}}"#;
        let (home, installed, removed) = round_trip(Agent::Cursor, Some(existing));
        assert_eq!(installed["version"], 1);
        for event in CURSOR_EVENTS {
            let last = installed["hooks"][event].as_array().unwrap().last().unwrap().clone();
            assert!(last["command"].as_str().unwrap().ends_with("--agent cursor"), "{event}");
        }
        assert_eq!(installed["hooks"]["stop"][0]["command"], "./notify.sh");
        assert_eq!(installed["hooks"]["afterFileEdit"][0]["command"], "./format.sh");
        assert_eq!(removed.unwrap(), serde_json::from_str::<Value>(existing).unwrap());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_new_cursor_file_gets_its_version() {
        let after = cursor_install(&json!({}), "'x/ambxst-robo-hook' --agent cursor").unwrap();
        assert_eq!(after["version"], 1);
        // A version the user set is theirs.
        let after = cursor_install(&json!({ "version": 2 }), "c").unwrap();
        assert_eq!(after["version"], 2);
    }

    #[test]
    fn codex_hooks_match_the_macs_and_leave_the_rest_alone() {
        let existing = r#"{"description":"mine","hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"guard.sh"}]}]}}"#;
        let (home, installed, removed) = round_trip(Agent::Codex, Some(existing));
        assert_eq!(installed["description"], "mine");
        for (event, timeout) in CODEX_EVENTS {
            let ours = installed["hooks"][event].as_array().unwrap().last().unwrap()["hooks"][0].clone();
            assert_eq!(ours["timeout"], *timeout, "{event}");
            assert!(ours["command"].as_str().unwrap().ends_with("--agent codex"), "{event}");
            assert_eq!(ours.get("statusMessage").is_some(), *event == "PermissionRequest");
        }
        assert_eq!(installed["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert_eq!(removed.unwrap(), serde_json::from_str::<Value>(existing).unwrap());
        assert!(Agent::Codex.approvals());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn on_windows_codex_gets_a_command_cmd_can_run() {
        let after = codex_install(&json!({}), &windows(WIN_SPACE).command(Shell::Cmd, "--agent codex")).unwrap();
        assert_eq!(after["hooks"]["Stop"][0]["hooks"][0]["command"], format!("\"{WIN_SPACE}\" --agent codex"));
    }

    #[test]
    fn copilot_gets_a_file_of_its_own_which_goes_when_robo_leaves() {
        let (home, installed, removed) = round_trip(Agent::Copilot, None);
        assert_eq!(installed["version"], 1);
        for (event, timeout) in COPILOT_EVENTS {
            let entry = &installed["hooks"][event][0];
            assert_eq!(entry["timeoutSec"], *timeout);
            assert!(entry["bash"].as_str().unwrap().ends_with(&format!("--agent copilot {event}")));
            // No PowerShell line on Linux.
            assert!(entry.get("powershell").is_none());
        }
        assert!(removed.is_none(), "the file should be gone");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn copilot_keeps_what_someone_else_added_to_the_file() {
        let existing = r#"{"version":1,"hooks":{"sessionStart":[{"type":"command","bash":"echo hi","timeoutSec":5}]}}"#;
        let (home, installed, removed) = round_trip(Agent::Copilot, Some(existing));
        assert_eq!(installed["hooks"]["sessionStart"].as_array().unwrap().len(), 2);
        assert_eq!(removed.unwrap(), serde_json::from_str::<Value>(existing).unwrap());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn on_windows_copilot_gets_a_powershell_line_too() {
        let entry = copilot_entry(&windows(WIN), "preToolUse", 10);
        assert_eq!(entry["powershell"], format!("& '{WIN}' --agent copilot preToolUse"));
        assert_eq!(
            entry["bash"],
            "\"C:/Users/me/AppData/Local/Robo/bin/ambxst-robo-hook.exe\" --agent copilot preToolUse"
        );
    }

    #[test]
    fn muse_hooks_use_milliseconds_and_a_schema_version_for_a_new_file() {
        let (home, installed, removed) = round_trip(Agent::Muse, None);
        assert_eq!(installed["schema_version"], 1);
        assert_eq!(installed["hooks"]["PermissionRequest"][0]["hooks"][0]["timeout"], 120_000);
        assert_eq!(installed["hooks"]["PreToolUse"][0]["matcher"], "*");
        assert!(installed["hooks"]["Stop"][0]["hooks"][0]["command"].as_str().unwrap().ends_with("--agent muse Stop"));
        // Only Coucou's hooks go; the file and its schema_version stay.
        assert_eq!(removed.unwrap(), json!({ "schema_version": 1 }));
        let _ = std::fs::remove_dir_all(home);

        let existing = r#"{"model":"m","hooks":{"Stop":[{"matcher":"*","hooks":[{"type":"command","command":"say done"}]}]}}"#;
        let (home, installed, removed) = round_trip(Agent::Muse, Some(existing));
        assert!(installed.get("schema_version").is_none());
        assert_eq!(removed.unwrap(), serde_json::from_str::<Value>(existing).unwrap());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn only_codex_copilot_muse_and_hermes_take_approvals() {
        let with: Vec<&str> = Agent::ALL.iter().filter(|a| a.approvals()).map(|a| a.id()).collect();
        assert_eq!(with, ["codex", "copilot", "muse", "hermes"]);
    }

    #[test]
    fn plugins_call_the_relay_directly_and_go_away_whole() {
        for agent in [Agent::OpenCode, Agent::Amp, Agent::Hermes] {
            let home = scratch(&format!("plugin-{}", agent.id()));
            let relay = linux();
            let plan = config_file::preview(&agent.edits(&home, &relay, true)).unwrap();
            apply_in(agent, &home, &relay, true, &plan.fingerprint).unwrap();
            assert!(agent.installed(&home), "{agent:?}");
            let main = std::fs::read_to_string(&agent.files(&home)[0]).unwrap();
            // The relay itself, at this machine's path, as a string literal: no
            // shell, no macOS path.
            assert!(main.contains(r#""/home/me/.local/share/ambxst-robo/bin/ambxst-robo-hook""#), "{agent:?}");
            assert!(!main.contains("/bin/sh") && !main.contains("nb-hook"), "{agent:?}");
            assert!(main.contains(&format!("'--agent', '{}'", agent.id())), "{agent:?}");
            // Never a verdict for the agent. Hermes's only one is the transport's,
            // answering a human's click (see the Python test below).
            assert!(!main.contains("action: 'allow'"));
            assert_eq!(main.contains("register_approval_transport"), agent == Agent::Hermes, "{agent:?}");

            let plan = config_file::preview(&agent.edits(&home, &relay, false)).unwrap();
            apply_in(agent, &home, &relay, false, &plan.fingerprint).unwrap();
            assert!(!agent.installed(&home));
            for file in agent.files(&home) {
                assert!(!file.exists(), "{}", file.display());
            }
            let _ = std::fs::remove_dir_all(home);
        }
    }

    #[test]
    fn a_plugin_file_robo_did_not_write_is_left_alone() {
        let home = scratch("plugin-foreign");
        let file = Agent::OpenCode.files(&home)[0].clone();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "export const Mine = async () => ({});\n").unwrap();
        for install in [true, false] {
            let err = config_file::preview(&Agent::OpenCode.edits(&home, &linux(), install)).unwrap_err();
            assert!(err.contains("wasn't written by Robo"), "{err}");
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "export const Mine = async () => ({});\n");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_windows_path_is_a_valid_string_in_every_plugin() {
        let plugins = Agent::Hermes.plugin(&windows(WIN_SPACE)).unwrap();
        let literal = serde_json::to_string(WIN_SPACE).unwrap();
        assert!(plugins[0].contains(&format!("HOOK = {literal}")));
        assert!(literal.contains(r"C:\\Users\\Jane O'Neil"));
        // plugin.yaml is ours too, so removing it is allowed.
        assert!(is_our_plugin(&plugins[1]));
    }

    #[test]
    fn another_tools_entry_for_an_event_with_the_wrong_shape_is_refused() {
        let odd = json!({ "hooks": { "BeforeTool": { "matcher": "x" } } });
        assert!(gemini_install(&odd, &[("BeforeTool".into(), "c".into(), 1)]).is_err());
    }

    /// Every `hermes` command hermes_activate runs, with canned `config get` output.
    fn hermes_commands(install: bool, transport: Result<&str, &str>) -> Vec<String> {
        let ran = std::cell::RefCell::new(Vec::new());
        hermes_activate(install, &|args| {
            ran.borrow_mut().push(args.join(" "));
            if args[..2] == ["config", "get"] {
                return transport.map(str::to_string).map_err(str::to_string);
            }
            Ok(String::new())
        });
        ran.into_inner()
    }

    #[test]
    fn installing_hermes_enables_the_plugin_and_selects_its_transport() {
        let set = [
            "config get security.approval.transport",
            "plugins enable ambxst_robo",
            "config set security.approval.transport ambxst_robo",
            "config set security.approval.transport_fallback builtin",
        ];
        assert_eq!(hermes_commands(true, Ok("builtin")), set);
        assert_eq!(hermes_commands(true, Ok("ambxst_robo\n")), set);
        assert_eq!(hermes_commands(true, Err("Config key not set")), set);
        // Another plugin's transport is left alone; the plugin is still enabled.
        assert_eq!(
            hermes_commands(true, Ok("slack_approvals")),
            ["config get security.approval.transport", "plugins enable ambxst_robo"]
        );
    }

    #[test]
    fn removing_hermes_undoes_only_what_is_still_ours() {
        assert_eq!(
            hermes_commands(false, Ok("ambxst_robo")),
            [
                "config get security.approval.transport",
                "config unset security.approval.transport",
                "config unset security.approval.transport_fallback",
                "plugins disable ambxst_robo",
            ]
        );
        for other in [Ok("builtin"), Ok("slack_approvals"), Err("failed")] {
            assert_eq!(
                hermes_commands(false, other),
                ["config get security.approval.transport", "plugins disable ambxst_robo"]
            );
        }
    }

    #[test]
    fn run_hermes_returns_stdout_and_never_waits_on_a_prompt() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("hermes-bin");
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("hermes");
        // Reads stdin like a prompt would: closed stdin must not hang it.
        std::fs::write(&bin, "#!/bin/sh\nread answer\necho \"got:$1 $2 [$answer]\"\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(run_hermes(&bin, &["config", "get"]).unwrap(), "got:config get []");
        std::fs::write(&bin, "#!/bin/sh\nexit 3\n").unwrap();
        assert!(run_hermes(&bin, &[]).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The generated plugin's approval transport, run by python3 against a
    /// stand-in for Hermes's ctx and ApprovalRequest (approval_transport.py)
    /// and a fake relay printing what reply.rs prints. Skipped without python3.
    #[test]
    fn the_hermes_plugin_answers_approvals_through_the_relay() {
        use std::os::unix::fs::PermissionsExt;
        if std::process::Command::new("python3").arg("-c").arg("pass").status().map_or(true, |s| !s.success()) {
            return;
        }
        let dir = scratch("hermes-transport");
        std::fs::create_dir_all(&dir).unwrap();
        let relay = dir.join("relay");
        // The fake relay: its answer comes from $ROBO_REPLY; it records its stdin.
        std::fs::write(&relay, format!("#!/bin/sh\ncat > {}/last.json\nprintf '%s' \"$ROBO_REPLY\"\n", dir.display())).unwrap();
        std::fs::set_permissions(&relay, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hook = Relay { exe: relay.display().to_string(), windows: false };
        let plugin = Agent::Hermes.plugin(&hook).unwrap().remove(0);
        std::fs::write(dir.join("ambxst_robo.py"), plugin).unwrap();
        std::fs::write(dir.join("check.py"), HERMES_TRANSPORT_CHECK).unwrap();
        let out = std::process::Command::new("python3").arg(dir.join("check.py")).current_dir(&dir).output().unwrap();
        assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_dir_all(dir);
    }

    const HERMES_TRANSPORT_CHECK: &str = r#"
import json, os, sys
from dataclasses import dataclass
sys.path.insert(0, os.getcwd())
import ambxst_robo as plugin

@dataclass(frozen=True)
class Decision:
    request_id: str
    request_digest: str
    choice: str

@dataclass(frozen=True)
class Request:
    request_id: str
    digest: str
    command: str
    description: str
    timeout_seconds: float
    allowed_choices: tuple
    surface: str
    def respond(self, choice):
        return Decision(self.request_id, self.digest, choice)

class Ctx:
    surface = 'cli'
    def __init__(self):
        self.hooks, self.transports = {}, {}
    def session_surface(self):
        return self.surface
    def register_hook(self, name, fn):
        self.hooks[name] = fn
    def register_approval_transport(self, name, fn):
        self.transports[name] = fn

ctx = Ctx()
plugin.register(ctx)
present = ctx.transports['ambxst_robo']
ALL = ('once', 'session', 'always', 'deny')

def ask(reply, allowed=ALL, rid='r1', surface='cli', host_surface='cli'):
    os.environ['ROBO_REPLY'] = reply
    Ctx.surface = surface
    ctx.hooks['pre_approval_request'](command='rm -rf build', description='delete', request_id=rid,
                                      surface='transport:ambxst_robo', session_id='s-42')
    req = Request(rid, 'd' + rid, 'rm -rf build', 'delete', 30, allowed, host_surface)
    try:
        d = present(req)
    except Exception:
        return None
    assert (d.request_id, d.request_digest) == (rid, 'd' + rid), d
    return d.choice

assert ask('{"choice":"once"}') == 'once'
assert ask('{"choice":"deny"}') == 'deny'
assert ask('{"choice":"always"}') == 'always'
# A scope the host did not offer narrows, never widens.
assert ask('{"choice":"always"}', ('once', 'deny')) == 'once'
assert ask('{"choice":"always"}', ('once', 'session', 'deny')) == 'session'
# No decision (silence, garbage, a missing relay) raises: Hermes falls back to its own prompt.
assert ask('') is None
assert ask('nonsense') is None
assert ask('{"choice":"yes"}') is None
# Local gateway clients come to the notch.
for local in ('tui', 'desktop', 'acp'):
    assert ask('{"choice":"once"}', surface=local, host_surface='gateway') == 'once', local
# A messaging platform raises at once (Hermes asks there), without calling the relay.
os.remove('last.json')
for remote in ('telegram', 'discord', 'slack'):
    assert ask('{"choice":"once"}', surface=remote, host_surface='gateway') is None, remote
assert not os.path.exists('last.json')
# No session surface known (older Hermes): only the host's "cli" counts as local.
assert ask('{"choice":"once"}', surface='', host_surface='gateway') is None
assert not os.path.exists('last.json')
assert ask('{"choice":"once"}', surface='', host_surface='cli') == 'once'
plugin.HOOK = '/nonexistent/ambxst-robo-hook'
assert ask('{"choice":"once"}') is None

sent = json.load(open('last.json'))
assert sent['hook_event_name'] == 'PermissionRequest', sent
assert sent['session_id'] == 's-42', sent
assert sent['tool_input'] == {'command': 'rm -rf build', 'description': 'delete'}, sent
print('ok')
"#;

}
