// Port: the chat with the user's own Hermes Agent (Nous Research's `hermes`
// CLI), over the Agent Client Protocol: `hermes acp` speaks JSON-RPC 2.0 on
// stdio, one message per line (Hermes's acp_adapter/, with the
// agent-client-protocol 0.9 SDK). No key and no address here: Hermes's own
// setup (~/.hermes/config.yaml, its logins) is what answers.
//
// One turn = one `hermes acp` process: initialize, then session/load of the
// conversation's Hermes session when it has one (its earlier turns are
// Hermes's own; the replay of them that load streams back is not shown),
// else session/new in the working folder (the same folder logic as Claude
// Code's chat, claude_code.rs), with the earlier turns another provider
// answered going along as a transcript. session/set_model when a model other
// than Hermes's own default was picked, then session/prompt.
//
// What comes back:
// - `session/update` agent_message_chunk → the answer, to the island as
//   `chat-delta` events carrying the text so far (as every provider);
// - tool_call / tool_call_update → the hook payloads Claude Code's chat makes
//   for the conversation's mini (UserPromptSubmit, PreToolUse, PostToolUse /
//   PostToolUseFailure, and ChatTurnDone at the end);
// - `session/request_permission` (a dangerous command, a file edit, or a
//   `clarify` question) → the island's Allow / Always / Deny card or question
//   card (pipe::ask_island_chat); the click goes back as the option it stands
//   for. Nothing is allowed without a click: no answer is the Deny option.
// Stop = `session/cancel`, then the process group is killed after a grace.
//
// Not done here: Robo's own system prompt (ACP has no place for one: Hermes
// answers as itself), and typed messages folded into a running turn (they wait
// for the next turn, as for the cloud providers).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::chat::{self, Chat, ChatContext, ChatReply, ModelInfo, TurnControl};
use crate::host::{AppHandle, WINDOW_LABEL};
use crate::i18n::{t, tf};

pub const ID: &str = "hermes";
/// "Hermes's own model": no session/set_model is sent.
pub const DEFAULT_MODEL: &str = "hermes-default";

/// The ACP version Robo speaks (the SDK's PROTOCOL_VERSION).
const PROTOCOL_VERSION: u64 = 1;
const TIMEOUT: Duration = Duration::from_secs(4 * 3600);
/// How long `hermes acp` gets to start and attach (it may start its gateway daemon).
const START_TIMEOUT: Duration = Duration::from_secs(120);
/// The island is told about new text at most this often (as the other providers).
const DELTA_INTERVAL: Duration = Duration::from_millis(1000 / 15);
const MAX_LINE: usize = 4 * 1024 * 1024;
const MAX_ANSWER: usize = 4 * 1024 * 1024;
const MAX_STDERR: usize = 16 * 1024;
/// Longest tool field passed on to the island (as claude_code.rs).
const MAX_HOOK_FIELD: usize = 4_000;
/// How long a stopped turn gets to end by itself before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The models the last Hermes session offered (its `models` picker state),
/// so the picker can list them once a turn ran. Empty before that.
static SEEN_MODELS: Mutex<Vec<ModelInfo>> = Mutex::new(Vec::new());

/// The picker: Hermes's own model first, then any the last session offered,
/// and the one picked (`chosen`) even before a session offered it again (after
/// a restart), so the picker does not drop it.
pub fn models(chosen: &str) -> Vec<ModelInfo> {
    let mut out = vec![ModelInfo { id: DEFAULT_MODEL.into(), label: t("Hermes's own model") }];
    out.extend(SEEN_MODELS.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned());
    let chosen = chosen.trim();
    if !chosen.is_empty() && !out.iter().any(|m| m.id == chosen) {
        out.push(ModelInfo { id: chosen.to_string(), label: chosen.to_string() });
    }
    out
}

/// `models` of a session/new|load reply ({availableModels:[{modelId,name}], currentModelId}).
fn note_models(reply: &Value) {
    let Some(list) = reply.pointer("/models/availableModels").and_then(Value::as_array) else { return };
    let seen: Vec<ModelInfo> = list
        .iter()
        .filter_map(|m| {
            let id = m.get("modelId").and_then(Value::as_str)?.trim();
            if id.is_empty() || id == DEFAULT_MODEL {
                return None;
            }
            let label = m.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty()).unwrap_or(id);
            Some(ModelInfo { id: id.to_string(), label: label.to_string() })
        })
        .collect();
    if !seen.is_empty() {
        *SEEN_MODELS.lock().unwrap_or_else(|e| e.into_inner()) = seen;
    }
}

/// The `hermes` command: on PATH, else where its installer links it
/// (~/.local/bin, which the systemd user unit's PATH often lacks).
pub(crate) fn find_binary() -> Option<PathBuf> {
    let is_exec = |p: &Path| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    };
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("hermes");
            if is_exec(&candidate) {
                return Some(candidate);
            }
        }
    }
    let home = crate::platform::home_dir();
    [".local/bin/hermes", ".hermes/hermes-agent/venv/bin/hermes"]
        .iter()
        .map(|rel| home.join(rel))
        .find(|p| is_exec(p))
}

fn not_installed() -> String {
    t("Hermes isn't installed: the hermes command was not found. Install it with: curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash")
}

/// What one turn sends. The file or window context rides along with the
/// first question (as for every provider), a file by its path; `transcript`
/// = earlier turns another provider answered, when no Hermes session goes on.
fn prompt_text(first: bool, context: Option<&ChatContext>, transcript: &[Value], query: &str) -> String {
    let mut out = String::new();
    if !transcript.is_empty() {
        out.push_str("Earlier in this conversation:\n\n");
        for m in transcript {
            let who = if m["role"] == "assistant" { "Assistant" } else { "User" };
            out.push_str(&format!("{who}: {}\n\n", m["content"].as_str().unwrap_or_default()));
        }
        out.push_str("Now the user asks:\n\n");
    }
    let context = context.filter(|c| first || matches!(c, ChatContext::File { .. }));
    match context {
        Some(ChatContext::File { name, path }) if Path::new(path).is_dir() => out.push_str(&format!(
            "Folder: {name}\nThe folder is at {path} — look through it when the question needs it.\n\n{query}"
        )),
        Some(ChatContext::File { name, path }) => {
            out.push_str(&format!("File: {name}\nThe file is at {path} — read it when the question needs it.\n\n{query}"))
        }
        Some(ChatContext::Window { app_name, title, url }) => {
            out.push_str(&format!("{}\n\n{query}", chat::window_line(app_name, title, url.as_deref())))
        }
        None => out.push_str(query),
    }
    out
}

fn friendly_error(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        return t("Hermes stopped without answering.");
    }
    let lower = text.to_lowercase();
    if lower.contains("no inference provider") || lower.contains("api key") || lower.contains("not configured") {
        return tf("Hermes isn't set up yet: run hermes setup in a terminal. ({error})", &[("error", text)]);
    }
    format!("Hermes: {text}")
}

// ── JSON-RPC lines ────────────────────────────────────────────────────────────

fn request(id: u64, method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
}

fn notification(method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string()
}

fn reply(id: &Value, result: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

fn reply_error(id: &Value, code: i64, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }).to_string()
}

/// One line from `hermes acp`.
#[derive(Debug, PartialEq)]
enum Incoming {
    /// The answer to our request `id`: its result, or its error's message.
    Response(u64, Result<Value, String>),
    /// A request from Hermes to us (permission, fs, terminal…): its id, method, params.
    Request(Value, String, Value),
    /// A notification: method, params.
    Notification(String, Value),
    Other,
}

fn parse(line: &str) -> Incoming {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return Incoming::Other };
    let method = v.get("method").and_then(Value::as_str).map(str::to_string);
    let params = v.get("params").cloned().unwrap_or(Value::Null);
    match (v.get("id"), method) {
        (Some(id), Some(m)) if !id.is_null() => Incoming::Request(id.clone(), m, params),
        (None, Some(m)) | (Some(Value::Null), Some(m)) => Incoming::Notification(m, params),
        (Some(id), None) => {
            let Some(n) = id.as_u64() else { return Incoming::Other };
            if let Some(e) = v.get("error") {
                let mut message = e.get("message").and_then(Value::as_str).unwrap_or("error").to_string();
                if let Some(detail) = e.pointer("/data/details").or_else(|| e.get("data")).and_then(Value::as_str) {
                    if !detail.is_empty() && !message.contains(detail) {
                        message = format!("{message}: {detail}");
                    }
                }
                Incoming::Response(n, Err(message))
            } else {
                Incoming::Response(n, Ok(v.get("result").cloned().unwrap_or(Value::Null)))
            }
        }
        _ => Incoming::Other,
    }
}

// ── Permission cards ──────────────────────────────────────────────────────────

/// Longest string the island is shown for a request (as claude_code.rs).
const MAX_SHOWN: usize = 2_000;

fn shown(s: &str) -> String {
    if s.len() <= MAX_SHOWN {
        return s.to_string();
    }
    let mut end = MAX_SHOWN;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// What a `session/request_permission` asks, as the island's card shows it.
#[derive(Debug, Clone, PartialEq)]
struct Asked {
    /// The card: tool_name, tool_input, description.
    tool: String,
    input: Value,
    description: Option<String>,
    /// A clarify question: option label → option id (no Allow / Deny then).
    choices: Vec<(String, String)>,
}

/// The first text block of a tool call's content.
fn content_text(tool_call: &Value) -> String {
    tool_call
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|c| c.pointer("/content/text").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

fn asked(params: &Value) -> Asked {
    let call = params.get("toolCall").cloned().unwrap_or(Value::Null);
    let id = call.get("toolCallId").and_then(Value::as_str).unwrap_or_default();
    let title = call.get("title").and_then(Value::as_str).unwrap_or_default().to_string();
    let raw = call.get("rawInput").cloned().unwrap_or(Value::Null);
    let options: Vec<&Value> = params.get("options").and_then(Value::as_array).map(|o| o.iter().collect()).unwrap_or_default();
    // A clarify question (acp_adapter/elicitation.py build_clarify_permission):
    // one option per choice, plus "skip".
    if id.starts_with("clarify-") {
        let question = raw.get("question").and_then(Value::as_str).map(str::to_string).unwrap_or(title);
        let choices: Vec<(String, String)> = options
            .iter()
            .filter_map(|o| {
                let oid = o.get("optionId").and_then(Value::as_str)?;
                (oid != "skip").then(|| (o.get("name").and_then(Value::as_str).unwrap_or(oid).to_string(), oid.to_string()))
            })
            .collect();
        let input = json!({ "questions": [{
            "question": shown(&question),
            "header": "Hermes",
            "multiSelect": false,
            "options": choices.iter().map(|(label, _)| json!({ "label": label, "description": "" })).collect::<Vec<_>>(),
        }] });
        return Asked { tool: "AskUserQuestion".into(), input, description: None, choices };
    }
    // A file edit (edit_approval.py build_acp_edit_tool_call): its diff.
    if let Some(diff) = call
        .get("content")
        .and_then(Value::as_array)
        .and_then(|c| c.iter().find(|b| b.get("type").and_then(Value::as_str) == Some("diff")))
    {
        let path = diff.get("path").and_then(Value::as_str).unwrap_or_default();
        let new = diff.get("newText").and_then(Value::as_str).unwrap_or_default();
        return match diff.get("oldText").and_then(Value::as_str) {
            Some(old) => Asked {
                tool: "Edit".into(),
                input: json!({ "file_path": path, "old_string": shown(old), "new_string": shown(new) }),
                description: Some(shown(&title)),
                choices: Vec::new(),
            },
            None => Asked {
                tool: "Write".into(),
                input: json!({ "file_path": path, "content": shown(new) }),
                description: Some(shown(&title)),
                choices: Vec::new(),
            },
        };
    }
    // A dangerous command (permissions.py _build_permission_tool_call).
    if let Some(cmd) = raw.get("command").and_then(Value::as_str) {
        let desc = raw.get("description").and_then(Value::as_str).filter(|d| !d.is_empty()).map(shown);
        return Asked {
            tool: "Bash".into(),
            input: json!({ "command": shown(cmd), "description": desc.clone().unwrap_or_default() }),
            description: desc,
            choices: Vec::new(),
        };
    }
    // Anything else: what it says about itself.
    let text = content_text(&call);
    Asked {
        tool: if title.is_empty() { "Hermes".into() } else { shown(&title) },
        input: if raw.is_null() { json!({ "description": shown(&text) }) } else { raw },
        description: (!text.is_empty()).then(|| shown(&text)),
        choices: Vec::new(),
    }
}

/// The option the island's click stands for: `allow` → allow once, `always`
/// → for this session (the conversation's Hermes session: Robo's "Always" is
/// per conversation), `deny` → deny; a question's answer → its choice.
/// Anything else (nobody answered, an answer that fits nothing) → the Deny
/// option (or Skip for a question): never an allow without a click.
fn chosen_option(options: &[Value], asked: &Asked, decision: Option<&str>) -> Option<String> {
    let ids: Vec<&str> = options.iter().filter_map(|o| o.get("optionId").and_then(Value::as_str)).collect();
    let has = |id: &str| ids.contains(&id);
    let by_kind = |kind: &str| {
        options
            .iter()
            .find(|o| o.get("kind").and_then(Value::as_str) == Some(kind))
            .and_then(|o| o.get("optionId").and_then(Value::as_str))
            .map(str::to_string)
    };
    let refuse = || {
        if !asked.choices.is_empty() && has("skip") {
            return Some("skip".to_string());
        }
        if has("deny") {
            return Some("deny".to_string());
        }
        by_kind("reject_once").or_else(|| by_kind("reject_always"))
    };
    let Some(decision) = decision.map(str::trim) else { return refuse() };
    if !asked.choices.is_empty() {
        let answers = serde_json::from_str::<Value>(decision).ok().and_then(|v| v.get("answers").cloned());
        let pick = answers.as_ref().and_then(Value::as_object).and_then(|a| a.values().next()).and_then(Value::as_str);
        return match pick.and_then(|p| asked.choices.iter().find(|(label, _)| label == p)) {
            Some((_, id)) => Some(id.clone()),
            None => refuse(),
        };
    }
    match decision {
        "allow" if has("allow_once") => Some("allow_once".into()),
        "allow" => by_kind("allow_once"),
        "always" if has("allow_session") => Some("allow_session".into()),
        "always" if has("allow_once") => Some("allow_once".into()),
        "always" => by_kind("allow_once"),
        _ => refuse(),
    }
}

fn permission_outcome(option: Option<String>) -> Value {
    match option {
        Some(id) => json!({ "outcome": { "outcome": "selected", "optionId": id } }),
        None => json!({ "outcome": { "outcome": "cancelled" } }),
    }
}

// ── The chat's activity, as hook events ──────────────────────────────────────

fn capped(v: &Value) -> Value {
    match v {
        Value::String(s) if s.chars().count() > MAX_HOOK_FIELD => Value::String(s.chars().take(MAX_HOOK_FIELD).collect()),
        Value::Array(items) => Value::Array(items.iter().map(capped).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), capped(v))).collect()),
        other => other.clone(),
    }
}

/// The tool's name from a call's title ("terminal: ls -la" → "terminal").
fn tool_name(title: &str) -> String {
    let name = title.split_once(": ").map(|(n, _)| n).unwrap_or(title).trim();
    if name.is_empty() { "Tool".into() } else { name.to_string() }
}

/// Hermes's stream as the hook payloads Claude Code's chat sends for the
/// conversation's mini (claude_code.rs HookFeed).
#[derive(Debug, Default)]
struct HookFeed {
    prompt: String,
    cwd: String,
    session: String,
    prompted: bool,
    /// toolCallId → (name, input), for the PostToolUse that closes it.
    tools: std::collections::HashMap<String, (String, Value)>,
}

impl HookFeed {
    fn new(prompt: &str, cwd: &Path) -> Self {
        HookFeed { prompt: prompt.to_string(), cwd: cwd.display().to_string(), ..Default::default() }
    }

    fn payload(&self, event: &str) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert("hook_event_name".into(), json!(event));
        m.insert("session_id".into(), json!(self.session));
        m.insert("cwd".into(), json!(self.cwd));
        m.insert("coucou_chat".into(), json!(true));
        m
    }

    /// The session is known: the turn starts on the mini.
    fn started(&mut self, session: &str) -> Option<Value> {
        self.session = session.to_string();
        if self.prompted {
            return None;
        }
        self.prompted = true;
        let mut p = self.payload("UserPromptSubmit");
        p.insert("prompt".into(), json!(self.prompt.chars().take(MAX_HOOK_FIELD).collect::<String>()));
        Some(Value::Object(p))
    }

    /// The hook payload a `session/update` stands for.
    fn update(&mut self, update: &Value) -> Option<Value> {
        let kind = update.get("sessionUpdate").and_then(Value::as_str)?;
        let id = update.get("toolCallId").and_then(Value::as_str).unwrap_or_default().to_string();
        match kind {
            "tool_call" => {
                let title = update.get("title").and_then(Value::as_str).unwrap_or_default();
                let name = tool_name(title);
                let input = match update.get("rawInput") {
                    Some(raw) if !raw.is_null() => raw.clone(),
                    _ => json!({ "description": title }),
                };
                self.tools.insert(id, (name.clone(), input.clone()));
                let mut p = self.payload("PreToolUse");
                p.insert("tool_name".into(), json!(name));
                p.insert("tool_input".into(), capped(&input));
                Some(Value::Object(p))
            }
            "tool_call_update" => {
                let status = update.get("status").and_then(Value::as_str)?;
                if status != "completed" && status != "failed" {
                    return None;
                }
                let (name, input) = self.tools.remove(&id)?;
                let mut p = self.payload(if status == "failed" { "PostToolUseFailure" } else { "PostToolUse" });
                p.insert("tool_name".into(), json!(name));
                p.insert("tool_input".into(), capped(&input));
                let out = update.get("rawOutput").cloned().filter(|v| !v.is_null()).unwrap_or_else(|| json!(content_text(update)));
                p.insert("tool_response".into(), capped(&out));
                Some(Value::Object(p))
            }
            _ => None,
        }
    }

    fn done(&self, answer: &str) -> Option<Value> {
        if self.session.is_empty() {
            return None;
        }
        let mut p = self.payload("ChatTurnDone");
        p.insert("last_assistant_message".into(), json!(answer.chars().take(MAX_HOOK_FIELD).collect::<String>()));
        Some(Value::Object(p))
    }
}

// ── One turn ──────────────────────────────────────────────────────────────────

/// What one `hermes acp` run gave.
#[derive(Debug)]
struct Ran {
    answer: String,
    session: Option<String>,
    stopped: bool,
}

/// How the turn finds its session: go on with `resume`, else a new one.
struct Plan<'a> {
    resume: Option<&'a str>,
    /// The message for the resumed session, and the one (with the earlier
    /// turns as a transcript) for a new session if the resume is refused.
    prompt_resumed: &'a str,
    prompt_new: &'a str,
    /// The model to switch to (None = Hermes's own).
    model: Option<&'a str>,
}

/// Kills the run's whole process group unless it was reaped.
struct GroupGuard {
    pgid: i32,
    done: bool,
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if !self.done && self.pgid > 0 {
            unsafe {
                libc::killpg(self.pgid, libc::SIGKILL);
            }
        }
    }
}

/// Runs `hermes acp` once. `ask` puts a permission card or question in
/// front of the user (tool_name, tool_input, description, session_id, cwd)
/// and gives the click back, None when nobody answered.
async fn run<A, F>(
    bin: &Path,
    dir: &Path,
    plan: Plan<'_>,
    hook_prompt: &str,
    mut control: tokio::sync::mpsc::UnboundedReceiver<TurnControl>,
    mut on_delta: impl FnMut(String),
    mut on_hook: impl FnMut(Value),
    mut on_models: impl FnMut(&Value),
    mut on_session: impl FnMut(&str),
    mut ask: A,
) -> Result<Ran, String>
where
    A: FnMut(Value) -> F,
    F: Future<Output = Option<String>>,
{
    let mut cmd = tokio::process::Command::new(bin);
    cmd.arg("acp")
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    unsafe {
        cmd.pre_exec(|| {
            // Dies with ambxst-robo, whatever way it goes.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => not_installed(),
        _ => format!("Hermes: {e}"),
    })?;
    let mut guard = GroupGuard { pgid: child.id().map(|p| p as i32).unwrap_or(0), done: false };
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    let errors = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > MAX_STDERR {
                buf.drain(..buf.len() - MAX_STDERR);
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let mut lines = BufReader::new(stdout);

    let mut hooks = HookFeed::new(hook_prompt, dir);
    let cwd = dir.display().to_string();
    let mut next_id: u64 = 0;
    let mut current = String::new();
    let mut sent_len = 0usize;
    let mut last = Instant::now() - DELTA_INTERVAL;
    let mut session: Option<String> = None;
    let mut stopped = false;
    let mut stopping: Option<tokio::time::Instant> = None;
    let mut controls_open = true;

    // initialize → session/load or session/new → (session/set_model) → session/prompt.
    #[derive(PartialEq, Clone, Copy)]
    enum Step {
        Init,
        Load,
        New,
        Model,
        Prompt,
    }
    let mut step = Step::Init;
    let mut prompt_text = plan.prompt_new;
    let mut result: Option<Result<Value, String>> = None;

    macro_rules! send {
        ($line:expr) => {{
            let l: String = $line;
            stdin.write_all(format!("{l}\n").as_bytes()).await.map_err(|e| e.to_string())?;
            stdin.flush().await.map_err(|e| e.to_string())?;
        }};
    }

    next_id += 1;
    let mut waiting = next_id;
    send!(request(
        waiting,
        "initialize",
        json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
            "clientInfo": { "name": "ambxst-robo", "version": env!("CARGO_PKG_VERSION") },
        })
    ));

    let read = async {
        let mut line = Vec::new();
        let started = tokio::time::Instant::now();
        loop {
            line.clear();
            let grace = async {
                match stopping {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None if step != Step::Prompt => tokio::time::sleep_until(started + START_TIMEOUT).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let n = tokio::select! {
                r = lines.read_until(b'\n', &mut line) => r.map_err(|e| e.to_string())?,
                c = control.recv(), if controls_open => {
                    match c {
                        Some(TurnControl::Stop) if stopping.is_none() => {
                            stopped = true;
                            stopping = Some(tokio::time::Instant::now() + STOP_GRACE);
                            match &session {
                                Some(sid) if step == Step::Prompt => send!(notification("session/cancel", json!({ "sessionId": sid }))),
                                // Not prompting yet: nothing to cancel, end now.
                                _ => break,
                            }
                        }
                        Some(_) => {}
                        None => controls_open = false,
                    }
                    continue;
                }
                _ = grace => {
                    if stopping.is_some() {
                        break;
                    }
                    return Err(t("Hermes took too long to start."));
                }
            };
            if n == 0 {
                break;
            }
            if line.len() > MAX_LINE {
                return Err(t("The server's answer is too large."));
            }
            let text = String::from_utf8_lossy(&line).into_owned();
            match parse(text.trim_end()) {
                Incoming::Notification(method, params) if method == "session/update" => {
                    // session/load replays the conversation so far: not this turn's.
                    if step != Step::Prompt {
                        continue;
                    }
                    let update = params.get("update").cloned().unwrap_or(Value::Null);
                    match update.get("sessionUpdate").and_then(Value::as_str) {
                        Some("agent_message_chunk") => {
                            if let Some(piece) = update.pointer("/content/text").and_then(Value::as_str) {
                                current.push_str(piece);
                                if current.len() > MAX_ANSWER {
                                    return Err(t("The server's answer is too large."));
                                }
                                if last.elapsed() >= DELTA_INTERVAL {
                                    last = Instant::now();
                                    sent_len = current.len();
                                    on_delta(current.clone());
                                }
                            }
                        }
                        Some("tool_call") => {
                            // What it said before the tool stays a paragraph of its own.
                            if !current.trim().is_empty() && !current.ends_with("\n\n") {
                                let kept = current.trim_end().len();
                                current.truncate(kept);
                                current.push_str("\n\n");
                            }
                            if current.len() != sent_len {
                                sent_len = current.len();
                                on_delta(current.clone());
                            }
                            if let Some(h) = hooks.update(&update) {
                                on_hook(h);
                            }
                        }
                        Some(_) => {
                            if let Some(h) = hooks.update(&update) {
                                on_hook(h);
                            }
                        }
                        None => {}
                    }
                }
                Incoming::Notification(..) | Incoming::Other => {}
                Incoming::Request(id, method, params) => {
                    if method != "session/request_permission" {
                        // Robo offers Hermes no file system or terminal of its own.
                        send!(reply_error(&id, -32601, "not supported by Robo"));
                        continue;
                    }
                    let options: Vec<Value> = params.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
                    let what = asked(&params);
                    let card = json!({
                        "tool_name": what.tool,
                        "tool_input": what.input,
                        "description": what.description,
                        "session_id": session.clone().unwrap_or_default(),
                        "cwd": cwd,
                    });
                    // Stop while the card is up: the card goes, the turn is cancelled.
                    let decision = tokio::select! {
                        d = ask(card) => d,
                        c = async { loop {
                            match control.recv().await {
                                Some(TurnControl::Stop) => return true,
                                Some(_) => continue,
                                None => return std::future::pending::<bool>().await,
                            }
                        } }, if controls_open && stopping.is_none() => {
                            let _ = c;
                            stopped = true;
                            stopping = Some(tokio::time::Instant::now() + STOP_GRACE);
                            send!(reply(&id, permission_outcome(None)));
                            if let Some(sid) = &session {
                                send!(notification("session/cancel", json!({ "sessionId": sid })));
                            }
                            continue;
                        }
                    };
                    let option = chosen_option(&options, &what, decision.as_deref());
                    crate::log::line(format!("hermes chat: {} → {}", what.tool, option.as_deref().unwrap_or("cancelled")));
                    send!(reply(&id, permission_outcome(option)));
                }
                Incoming::Response(id, r) if id == waiting => match (step, r) {
                    (Step::Init, Err(e)) => return Err(friendly_error(&e)),
                    (Step::Init, Ok(_)) => {
                        next_id += 1;
                        waiting = next_id;
                        match plan.resume {
                            Some(sid) => {
                                step = Step::Load;
                                send!(request(waiting, "session/load", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] })));
                            }
                            None => {
                                step = Step::New;
                                send!(request(waiting, "session/new", json!({ "cwd": cwd, "mcpServers": [] })));
                            }
                        }
                    }
                    (Step::Load, Err(e)) => {
                        // The session is gone (or not this profile's): a new one, with the transcript.
                        crate::log::line(format!("hermes chat: session/load refused ({e}); starting a new session"));
                        step = Step::New;
                        next_id += 1;
                        waiting = next_id;
                        send!(request(waiting, "session/new", json!({ "cwd": cwd, "mcpServers": [] })));
                    }
                    (Step::New, Err(e)) => return Err(friendly_error(&e)),
                    (Step::Load | Step::New, Ok(v)) => {
                        if step == Step::Load {
                            session = plan.resume.map(str::to_string);
                            prompt_text = plan.prompt_resumed;
                        } else {
                            session = v.get("sessionId").and_then(Value::as_str).map(str::to_string);
                        }
                        let Some(sid) = session.clone() else { return Err(t("Hermes started no session.")) };
                        on_session(&sid);
                        on_models(&v);
                        let current_model = v.pointer("/models/currentModelId").and_then(Value::as_str);
                        next_id += 1;
                        waiting = next_id;
                        match plan.model.filter(|m| Some(*m) != current_model) {
                            Some(m) => {
                                step = Step::Model;
                                send!(request(waiting, "session/set_model", json!({ "sessionId": sid, "modelId": m })));
                            }
                            None => {
                                step = Step::Prompt;
                                if let Some(h) = hooks.started(&sid) {
                                    on_hook(h);
                                }
                                send!(request(waiting, "session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": prompt_text }] })));
                            }
                        }
                    }
                    (Step::Model, r) => {
                        if let Err(e) = r {
                            crate::log::line(format!("hermes chat: set_model refused: {e}"));
                        }
                        let sid = session.clone().unwrap_or_default();
                        step = Step::Prompt;
                        if let Some(h) = hooks.started(&sid) {
                            on_hook(h);
                        }
                        next_id += 1;
                        waiting = next_id;
                        send!(request(waiting, "session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": prompt_text }] })));
                    }
                    (Step::Prompt, r) => {
                        result = Some(r);
                        break;
                    }
                },
                Incoming::Response(..) => {}
            }
        }
        Ok::<_, String>(())
    };

    match tokio::time::timeout(TIMEOUT, read).await {
        Ok(r) => r?,
        Err(_) => return Err(t("Hermes took too long to answer.")),
    }
    if current.len() != sent_len && !current.is_empty() {
        on_delta(current.clone());
    }
    let answer = current.trim().to_string();
    let _ = stdin.shutdown().await;
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
    if let Ok(Ok(_)) = status {
        guard.done = true;
        unsafe {
            libc::killpg(guard.pgid, libc::SIGKILL);
        }
    }
    let stderr_text = tokio::time::timeout(Duration::from_secs(1), errors).await.ok().and_then(|r| r.ok()).unwrap_or_default();
    let cancelled = matches!(&result, Some(Ok(v)) if v.get("stopReason").and_then(Value::as_str) == Some("cancelled"));
    if stopped || cancelled {
        if let Some(h) = hooks.done(&answer) {
            on_hook(h);
        }
        return Ok(Ran { answer, session, stopped: true });
    }
    match result {
        Some(Ok(_)) => {
            if let Some(h) = hooks.done(&answer) {
                on_hook(h);
            }
            Ok(Ran { answer, session, stopped: false })
        }
        Some(Err(e)) => Err(friendly_error(&e)),
        None => {
            let last = stderr_text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default();
            crate::log::line(format!("chat: hermes ended without a result: {}", last.chars().take(300).collect::<String>()));
            Err(friendly_error(last))
        }
    }
}

/// One chat turn with Hermes.
pub async fn send(
    app: &AppHandle,
    chat: &Chat,
    model: &str,
    query: String,
    context: Option<ChatContext>,
    work_dir_setting: &str,
    control: tokio::sync::mpsc::UnboundedReceiver<TurnControl>,
) -> Result<ChatReply, String> {
    let bin = find_binary().ok_or_else(not_installed)?;
    let turn = chat.begin(ID);
    let conv = chat.id().to_string();
    // The conversation's own working folder, else the setting's, else Robo's
    // (a folder that is gone falls back to Robo's, with a note), as Claude Code's chat.
    let wanted = chat
        .work_dir()
        .or_else(|| crate::claude_code::setting_dir(work_dir_setting))
        .unwrap_or_else(crate::claude_code::default_dir);
    let dir = if wanted == crate::claude_code::default_dir() {
        crate::claude_code::work_dir()?
    } else if wanted.is_dir() {
        wanted
    } else {
        let own = crate::claude_code::work_dir()?;
        let _ = chat.set_work_dir(&own);
        let note = tf(
            "The working directory {path} is gone: this chat continues in Robo's own folder.",
            &[("path", &wanted.display().to_string())],
        );
        let _ = app.emit_to(WINDOW_LABEL, "chat-note", json!({ "conv": conv, "text": note }));
        own
    };
    let resume = chat.hermes_session(&turn);
    let prompt_resumed = prompt_text(turn.first, context.as_ref(), &[], &query);
    let prompt_new = prompt_text(turn.first, context.as_ref(), &turn.history, &query);
    let model = model.trim();
    let plan = Plan {
        resume: resume.as_deref(),
        prompt_resumed: &prompt_resumed,
        prompt_new: &prompt_new,
        model: (!model.is_empty() && model != DEFAULT_MODEL).then_some(model),
    };
    let ran = run(
        &bin,
        &dir,
        plan,
        &query,
        control,
        |visible| {
            let _ = app.emit_to(WINDOW_LABEL, "chat-delta", json!({ "conv": conv, "text": visible }));
        },
        |mut hook| {
            hook["coucou_conv"] = json!(conv);
            let _ = app.emit_to(WINDOW_LABEL, "hook", hook);
        },
        note_models,
        |sid| chat.note_hermes_session(sid),
        |mut card| {
            card["coucou_conv"] = json!(conv);
            let app = app.clone();
            async move { crate::pipe::ask_island_chat(&app, card).await }
        },
    )
    .await?;
    let Ran { answer, session, stopped } = ran;
    if answer.is_empty() {
        if stopped {
            return Ok(ChatReply { text: String::new(), stopped: true, conv: String::new() });
        }
        return Err(t("No response text."));
    }
    let plain = chat::plain_question(turn.first, context.as_ref(), &query);
    chat.commit_turns(&turn, &[("user", plain), ("assistant", answer.clone())]);
    if let Some(id) = session {
        chat.set_hermes_session(&turn, &id);
    }
    Ok(ChatReply { text: answer, stopped, conv: String::new() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_told_apart() {
        assert_eq!(parse(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#), Incoming::Response(3, Ok(json!({"stopReason":"end_turn"}))));
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32603,"message":"Internal error","data":{"details":"not_found"}}}"#),
            Incoming::Response(4, Err("Internal error: not_found".into()))
        );
        assert!(matches!(parse(r#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#), Incoming::Notification(m, _) if m == "session/update"));
        assert!(matches!(
            parse(r#"{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{}}"#),
            Incoming::Request(id, m, _) if id == json!(0) && m == "session/request_permission"
        ));
        assert_eq!(parse("not json"), Incoming::Other);
    }

    fn options(ids: &[(&str, &str)]) -> Vec<Value> {
        ids.iter().map(|(id, kind)| json!({ "optionId": id, "kind": kind, "name": id })).collect()
    }

    fn command_request() -> Value {
        json!({
            "sessionId": "s1",
            "toolCall": { "toolCallId": "perm-check-1", "title": "delete: rm -rf build", "kind": "execute", "status": "pending",
                "content": [{ "type": "content", "content": { "type": "text", "text": "delete\n$ rm -rf build" } }],
                "rawInput": { "command": "rm -rf build", "description": "delete" } },
            "options": options(&[("allow_once", "allow_once"), ("allow_session", "allow_always"), ("allow_always", "allow_always"), ("deny", "reject_once"), ("deny_always", "reject_always")]),
        })
    }

    #[test]
    fn a_command_is_a_bash_card() {
        let a = asked(&command_request());
        assert_eq!(a.tool, "Bash");
        assert_eq!(a.input["command"], "rm -rf build");
        assert_eq!(a.description.as_deref(), Some("delete"));
    }

    #[test]
    fn clicks_map_to_options_and_nothing_is_allowed_without_one() {
        let req = command_request();
        let opts = req["options"].as_array().unwrap().clone();
        let a = asked(&req);
        assert_eq!(chosen_option(&opts, &a, Some("allow")).as_deref(), Some("allow_once"));
        assert_eq!(chosen_option(&opts, &a, Some("always")).as_deref(), Some("allow_session"));
        assert_eq!(chosen_option(&opts, &a, Some("deny")).as_deref(), Some("deny"));
        assert_eq!(chosen_option(&opts, &a, None).as_deref(), Some("deny"));
        assert_eq!(chosen_option(&opts, &a, Some("whatever")).as_deref(), Some("deny"));
        // A once-only gate (no session scope): Always is just this once.
        let once = options(&[("allow_once", "allow_once"), ("deny", "reject_once")]);
        assert_eq!(chosen_option(&once, &a, Some("always")).as_deref(), Some("allow_once"));
        assert_eq!(permission_outcome(Some("deny".into())), json!({"outcome":{"outcome":"selected","optionId":"deny"}}));
    }

    #[test]
    fn an_edit_is_an_edit_card() {
        let req = json!({ "toolCall": { "toolCallId": "edit-approval-1", "title": "Approve edit: a.txt", "kind": "edit",
            "content": [{ "type": "diff", "path": "/w/a.txt", "oldText": "x", "newText": "y" }] }, "options": [] });
        let a = asked(&req);
        assert_eq!(a.tool, "Edit");
        assert_eq!(a.input, json!({ "file_path": "/w/a.txt", "old_string": "x", "new_string": "y" }));
        let new_file = json!({ "toolCall": { "toolCallId": "edit-approval-2", "title": "t", "content": [{ "type": "diff", "path": "/w/b", "oldText": null, "newText": "z" }] } });
        assert_eq!(asked(&new_file).tool, "Write");
    }

    #[test]
    fn a_clarify_question_is_a_question_card() {
        let req = json!({
            "toolCall": { "toolCallId": "clarify-p1", "title": "Which one?", "kind": "other",
                "rawInput": { "question": "Which one?", "choices": ["Red", "Blue"] } },
            "options": [
                { "optionId": "choice-0", "kind": "allow_once", "name": "Red" },
                { "optionId": "choice-1", "kind": "allow_once", "name": "Blue" },
                { "optionId": "skip", "kind": "reject_once", "name": "Skip" },
            ],
        });
        let opts = req["options"].as_array().unwrap().clone();
        let a = asked(&req);
        assert_eq!(a.tool, "AskUserQuestion");
        assert_eq!(a.input["questions"][0]["options"][1]["label"], "Blue");
        let pick = json!({ "answers": { "Which one?": "Blue" } }).to_string();
        assert_eq!(chosen_option(&opts, &a, Some(&pick)).as_deref(), Some("choice-1"));
        let typed = json!({ "answers": { "Which one?": "Green" } }).to_string();
        assert_eq!(chosen_option(&opts, &a, Some(&typed)).as_deref(), Some("skip"));
        assert_eq!(chosen_option(&opts, &a, None).as_deref(), Some("skip"));
        assert_eq!(chosen_option(&opts, &a, Some("allow")).as_deref(), Some("skip"));
    }

    #[test]
    fn tool_updates_become_hooks() {
        let mut f = HookFeed::new("hi", Path::new("/w"));
        assert_eq!(f.started("s1").unwrap()["hook_event_name"], "UserPromptSubmit");
        assert!(f.started("s1").is_none());
        let pre = f
            .update(&json!({ "sessionUpdate": "tool_call", "toolCallId": "tc-1", "title": "terminal: ls", "kind": "execute", "rawInput": { "command": "ls" } }))
            .unwrap();
        assert_eq!(pre["hook_event_name"], "PreToolUse");
        assert_eq!(pre["tool_name"], "terminal");
        assert_eq!(pre["tool_input"]["command"], "ls");
        assert!(f.update(&json!({ "sessionUpdate": "tool_call_update", "toolCallId": "tc-1", "status": "in_progress" })).is_none());
        let post = f
            .update(&json!({ "sessionUpdate": "tool_call_update", "toolCallId": "tc-1", "status": "failed", "rawOutput": "boom" }))
            .unwrap();
        assert_eq!(post["hook_event_name"], "PostToolUseFailure");
        assert_eq!(post["tool_response"], "boom");
        assert_eq!(f.done("ok").unwrap()["hook_event_name"], "ChatTurnDone");
    }

    #[test]
    fn models_offered_are_listed_after_hermes_own() {
        note_models(&json!({ "models": { "currentModelId": "anthropic/claude-sonnet-5-5",
            "availableModels": [{ "modelId": "anthropic/claude-sonnet-5-5", "name": "Claude Sonnet 5.5" }, { "modelId": "openrouter/x" }] } }));
        let m = models("");
        assert_eq!(m[0].id, DEFAULT_MODEL);
        assert!(m.iter().any(|x| x.id == "openrouter/x" && x.label == "openrouter/x"));
        assert!(models("nous/hermes-5").iter().any(|x| x.id == "nous/hermes-5"));
        assert_eq!(models(DEFAULT_MODEL).len(), m.len());
    }

    #[test]
    fn the_transcript_goes_along_only_with_a_new_session() {
        let history = vec![json!({ "role": "user", "content": "a" }), json!({ "role": "assistant", "content": "b" })];
        let p = prompt_text(false, None, &history, "c");
        assert!(p.starts_with("Earlier in this conversation:") && p.ends_with("c"));
        assert_eq!(prompt_text(false, None, &[], "c"), "c");
    }

    // ── A fake `hermes acp` (tests/fake-hermes.py) for whole turns ──

    fn fake() -> Option<PathBuf> {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("fake-hermes.py");
        (p.is_file() && std::process::Command::new("python3").arg("--version").output().is_ok()).then_some(p)
    }

    struct Seen {
        deltas: Vec<String>,
        hooks: Vec<Value>,
        cards: Vec<Value>,
    }

    async fn turn(
        script: &str,
        plan: Plan<'_>,
        decision: Option<&'static str>,
        stop_after: Option<Duration>,
    ) -> (Result<Ran, String>, Seen, String) {
        let bin = fake().unwrap();
        let dir = std::env::temp_dir().join(format!("robo-hermes-test-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        // The fake reads what to do from the folder it runs in.
        std::fs::write(dir.join("script"), script).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        if let Some(after) = stop_after {
            tokio::spawn(async move {
                tokio::time::sleep(after).await;
                let _ = tx.send(TurnControl::Stop);
            });
        } else {
            std::mem::forget(tx);
        }
        let mut seen = Seen { deltas: Vec::new(), hooks: Vec::new(), cards: Vec::new() };
        let mut cards = Vec::new();
        let r = run(
            &bin,
            &dir,
            plan,
            "q",
            rx,
            |d| seen.deltas.push(d),
            |h| seen.hooks.push(h),
            |_| {},
            |_| {},
            |card| {
                cards.push(card);
                async move { decision.map(str::to_string) }
            },
        )
        .await;
        seen.cards = cards;
        let log = std::fs::read_to_string(dir.join("received")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        (r, seen, log)
    }

    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        N.fetch_add(1, Ordering::Relaxed)
    }

    fn plan<'a>(resume: Option<&'a str>, model: Option<&'a str>) -> Plan<'a> {
        Plan { resume, prompt_resumed: "resumed-q", prompt_new: "new-q", model }
    }

    #[tokio::test]
    async fn a_turn_streams_its_answer_and_tools() {
        let Some(_) = fake() else { return };
        let (r, seen, log) = turn("text Hello \ntool\ntext world\nend", plan(None, None), None, None).await;
        let ran = r.unwrap();
        assert_eq!(ran.answer, "Hello\n\nworld");
        assert_eq!(ran.session.as_deref(), Some("new-1"));
        assert!(!ran.stopped);
        assert_eq!(seen.deltas.last().map(String::as_str), Some("Hello\n\nworld"));
        let names: Vec<&str> = seen.hooks.iter().filter_map(|h| h["hook_event_name"].as_str()).collect();
        assert_eq!(names, ["UserPromptSubmit", "PreToolUse", "PostToolUse", "ChatTurnDone"]);
        assert!(log.contains("\"new-q\""), "{log}");
    }

    #[tokio::test]
    async fn a_permission_goes_to_the_island_and_back() {
        let Some(_) = fake() else { return };
        let (r, seen, log) = turn("permission\nend", plan(None, None), Some("allow"), None).await;
        assert!(r.is_ok());
        assert_eq!(seen.cards.len(), 1);
        assert_eq!(seen.cards[0]["tool_name"], "Bash");
        assert!(log.contains("\"optionId\": \"allow_once\"") || log.contains("\"optionId\":\"allow_once\""), "{log}");
        let (r, _, log) = turn("permission\nend", plan(None, None), Some("deny"), None).await;
        assert!(r.is_ok());
        assert!(log.contains("\"deny\""), "{log}");
        // Nobody answered: denied.
        let (_, _, log) = turn("permission\nend", plan(None, None), None, None).await;
        assert!(log.contains("\"deny\""), "{log}");
    }

    #[tokio::test]
    async fn a_saved_session_is_loaded_and_its_replay_not_shown() {
        let Some(_) = fake() else { return };
        let (r, seen, log) = turn("text again\nend", plan(Some("old-7"), Some("openrouter/x")), None, None).await;
        let ran = r.unwrap();
        assert_eq!(ran.session.as_deref(), Some("old-7"));
        assert_eq!(ran.answer, "again");
        assert!(!seen.deltas.iter().any(|d| d.contains("REPLAY")));
        assert!(log.contains("session/load") && log.contains("session/set_model") && log.contains("\"resumed-q\""), "{log}");
        // A session Hermes no longer has: a new one, with the transcript.
        let (r, _, log) = turn("refuse-load\ntext fresh\nend", plan(Some("gone"), None), None, None).await;
        assert_eq!(r.unwrap().session.as_deref(), Some("new-1"));
        assert!(log.contains("\"new-q\""), "{log}");
    }

    #[tokio::test]
    async fn stop_cancels_the_turn() {
        let Some(_) = fake() else { return };
        let (r, _, log) = turn("text partial\nwait", plan(None, None), None, Some(Duration::from_millis(600))).await;
        let ran = r.unwrap();
        assert!(ran.stopped);
        assert_eq!(ran.answer, "partial");
        assert!(log.contains("session/cancel"), "{log}");
    }

    #[tokio::test]
    async fn an_error_is_shown() {
        let Some(_) = fake() else { return };
        let (r, _, _) = turn("fail No inference provider configured", plan(None, None), None, None).await;
        assert!(r.unwrap_err().contains("hermes setup"));
    }
}
