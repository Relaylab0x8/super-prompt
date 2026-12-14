// Super Prompt: native shell. The UI lives in ../ui/index.html; this file owns
// everything the page can't do safely itself: the API key, calls to Claude,
// the tray, the global shortcut, start-with-Windows and updates.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Mutex,
};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{
    ipc::Channel,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State, WindowEvent,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_updater::UpdaterExt;
use tokio_util::sync::CancellationToken;

const API_BASE: &str = "https://api.anthropic.com/v1";
const API_VERSION: &str = "2026-10-21";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const KEY_SERVICE: &str = "Super Prompt";
const KEY_USER: &str = "anthropic-api-key";
const MODELS: [&str; 3] = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"];

// ---------- settings ----------

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Settings {
    /// "cc" = the user's Claude subscription through Claude Code; "api" = their own API key.
    provider: String,
    model: String,
    close_to_tray: bool,
    shortcut: bool,
    autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { provider: "cc".into(), model: MODELS[0].into(), close_to_tray: true, shortcut: true, autostart: false }
    }
}

struct AppState {
    settings: Mutex<Settings>,
    runs: Mutex<HashMap<String, CancellationToken>>,
    http: reqwest::Client,
    update: Mutex<Option<tauri_plugin_updater::Update>>,
}

fn settings_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join("settings.json"))
}

fn load_settings(app: &AppHandle) -> Settings {
    let mut s: Settings = settings_path(app)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if !MODELS.contains(&s.model.as_str()) {
        s.model = MODELS[0].into();
    }
    if s.provider != "api" {
        s.provider = "cc".into();
    }
    s
}

fn save_settings(app: &AppHandle, s: &Settings) {
    if let Some(p) = settings_path(app) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, serde_json::to_string_pretty(s).unwrap_or_default());
    }
}

// ---------- errors the page understands ----------

#[derive(Serialize, Debug)]
struct ApiError {
    code: String,
    message: String,
}

fn err(code: &str, message: impl Into<String>) -> ApiError {
    ApiError { code: code.into(), message: message.into() }
}

fn http_error(status: u16, body: &str) -> ApiError {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(String::from))
        .unwrap_or_default();
    match status {
        401 => err("bad_key", "That key didn't work. Make sure you copied the whole thing, starting with sk-ant-."),
        403 => err("forbidden", format!("Your API key isn't allowed to do this. {detail}")),
        402 => err("billing", "Your Anthropic account is out of credit. Add some at console.anthropic.com."),
        429 => err("rate_limited", "Too many requests right now. Wait a minute, then try again."),
        500 | 502 | 503 | 529 => err("overloaded", "Claude is busy right now. Try again in a moment."),
        _ => err("api", if detail.is_empty() { format!("Claude returned an error ({status}).") } else { detail }),
    }
}

// ---------- API key: Windows Credential Manager, never a plain file ----------

fn key_entry() -> Option<keyring::Entry> {
    keyring::Entry::new(KEY_SERVICE, KEY_USER).ok()
}

fn get_key() -> Option<String> {
    key_entry()?.get_password().ok().filter(|k| !k.trim().is_empty())
}

#[tauri::command]
fn key_status() -> bool {
    get_key().is_some()
}

#[tauri::command]
async fn key_set(state: State<'_, AppState>, key: String) -> Result<(), ApiError> {
    let key = key.trim().to_string();
    if key.len() < 20 {
        return Err(err("bad_key", "That doesn't look like a full API key."));
    }
    let model = state.settings.lock().unwrap().model.clone();
    // A model lookup costs nothing and proves the key works.
    let resp = state
        .http
        .get(format!("{API_BASE}/models/{model}"))
        .header("x-api-key", &key)
        .header("anthropic-version", API_VERSION)
        .send()
        .await
        .map_err(|_| err("network", "Couldn't reach Anthropic. Check your internet connection."))?;
    let status = resp.status().as_u16();
    if status != 200 {
        let body = resp.text().await.unwrap_or_default();
        return Err(http_error(status, &body));
    }
    key_entry()
        .ok_or_else(|| err("store", "Couldn't open Windows Credential Manager."))?
        .set_password(&key)
        .map_err(|e| err("store", format!("Couldn't save the key: {e}")))
}

#[tauri::command]
fn key_clear() {
    if let Some(e) = key_entry() {
        let _ = e.delete_credential();
    }
}

// ---------- settings commands ----------

#[tauri::command]
fn settings_get(state: State<'_, AppState>) -> Settings {
    state.settings.lock().unwrap().clone()
}

#[tauri::command]
fn settings_set(app: AppHandle, state: State<'_, AppState>, settings: Settings) -> Result<Settings, String> {
    let mut s = settings;
    if s.provider != "api" {
        s.provider = "cc".into();
    }
    if !MODELS.contains(&s.model.as_str()) {
        s.model = MODELS[0].into();
    }
    let sc = shortcut();
    let gs = app.global_shortcut();
    if s.shortcut && !gs.is_registered(sc) {
        if gs.register(sc).is_err() {
            s.shortcut = false;
        }
    } else if !s.shortcut && gs.is_registered(sc) {
        let _ = gs.unregister(sc);
    }
    let al = app.autolaunch();
    let _ = if s.autostart { al.enable() } else { al.disable() };
    s.autostart = al.is_enabled().unwrap_or(false);
    save_settings(&app, &s);
    *state.settings.lock().unwrap() = s.clone();
    Ok(s)
}

#[tauri::command]
fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn open_keys_page() {
    let _ = std::process::Command::new("explorer").arg("https://console.anthropic.com/settings/keys").spawn();
}

#[tauri::command]
fn notify(app: AppHandle, body: String) {
    let _ = app.notification().builder().title("Super Prompt").body(body).show();
}

// ---------- talking to Claude ----------

#[tauri::command]
async fn sample(
    state: State<'_, AppState>,
    id: String,
    input: String,
    tier: String,
    web: bool,
    on_event: Channel<Value>,
) -> Result<Value, ApiError> {
    let (provider, model) = {
        let s = state.settings.lock().unwrap();
        (s.provider.clone(), s.model.clone())
    };
    let token = CancellationToken::new();
    state.runs.lock().unwrap().insert(id.clone(), token.clone());
    let result = if provider == "api" {
        match get_key() {
            None => Err(err("no_key", "Add your Claude API key in Settings first.")),
            Some(key) => tokio::select! {
                r = run(&state.http, &key, &model, &tier, web, input, &on_event) => r,
                _ = token.cancelled() => Err(err("aborted", "Stopped.")),
            },
        }
    } else {
        tokio::select! {
            r = cc::run(&model, web, input, &on_event) => r,
            _ = token.cancelled() => Err(err("aborted", "Stopped.")),
        }
    };
    state.runs.lock().unwrap().remove(&id);
    result
}

/// True when the chosen way of reaching Claude is set up enough to try.
#[tauri::command]
fn backend_ready(state: State<'_, AppState>) -> bool {
    let provider = state.settings.lock().unwrap().provider.clone();
    if provider == "api" { get_key().is_some() } else { cc::find().is_some() }
}

#[tauri::command]
async fn cc_status() -> Value {
    cc::status().await
}

#[tauri::command]
fn cc_install() -> Result<(), String> {
    cc::open_terminal(
        "Install Claude Code",
        "irm https://claude.ai/install.ps1 | iex; Write-Host ''; Write-Host 'All done. Go back to Super Prompt and click Sign in.' -ForegroundColor Green",
    )
}

#[tauri::command]
fn cc_login() -> Result<(), String> {
    let exe = cc::find().ok_or("Claude Code isn't installed yet.")?;
    cc::open_terminal(
        "Sign in to Claude",
        &format!("& '{}' auth login; Write-Host ''; Write-Host 'Signed in? Go back to Super Prompt and click Test.' -ForegroundColor Green", exe.display()),
    )
}

#[tauri::command]
fn abort(state: State<'_, AppState>, id: String) {
    if let Some(t) = state.runs.lock().unwrap().remove(&id) {
        t.cancel();
    }
}

/// One streamed request, continued if a long web search pauses the turn.
async fn run(
    http: &reqwest::Client,
    key: &str,
    model: &str,
    tier: &str,
    web: bool,
    input: String,
    ch: &Channel<Value>,
) -> Result<Value, ApiError> {
    let effort = match tier {
        "quick" => "low",
        "default" => "medium",
        _ => "high",
    };
    let fallbacks = !model.starts_with("claude-haiku");
    let mut messages = vec![json!({ "role": "user", "content": input })];
    let mut text = String::new();
    let mut truncated = false;

    for _ in 0..4 {
        let mut body = json!({
            "model": model,
            "max_tokens": 64000,
            "stream": true,
            "thinking": { "type": "adaptive" },
            "output_config": { "effort": effort },
            "messages": messages,
        });
        if web {
            body["tools"] = json!([{ "type": "web_search_20260318", "name": "web_search", "max_uses": 5 }]);
        }
        let mut req = http
            .post(format!("{API_BASE}/messages"))
            .header("x-api-key", key)
            .header("anthropic-version", API_VERSION)
            .header("content-type", "application/json");
        if fallbacks {
            body["fallbacks"] = json!("default");
            req = req.header("anthropic-beta", FALLBACK_BETA);
        }
        let resp = req
            .json(&body)
            .send()
            .await
            .map_err(|_| err("network", "Couldn't reach Anthropic. Check your internet connection."))?;
        let status = resp.status().as_u16();
        if status != 200 {
            let b = resp.text().await.unwrap_or_default();
            return Err(http_error(status, &b));
        }

        // Rebuild the assistant message from the stream so a paused turn can continue.
        let mut blocks: Vec<Value> = Vec::new();
        let mut partial: HashMap<usize, String> = HashMap::new();
        let mut stop = String::new();
        let mut buf: Vec<u8> = Vec::new();
        let mut stream = resp.bytes_stream();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| err("network", "The connection dropped. Try again."))?;
            buf.extend_from_slice(&chunk);
            while let Some(pos) = find_event_end(&buf) {
                let raw: Vec<u8> = buf.drain(..pos).collect();
                let event = String::from_utf8_lossy(&raw);
                for line in event.lines() {
                    let Some(data) = line.strip_prefix("data:") else { continue };
                    let Ok(ev) = serde_json::from_str::<Value>(data.trim()) else { continue };
                    match ev["type"].as_str().unwrap_or("") {
                        "content_block_start" => {
                            let b = ev["content_block"].clone();
                            match b["type"].as_str().unwrap_or("") {
                                // A safety fallback switched models: the new model starts the answer over.
                                "fallback" => text.clear(),
                                "server_tool_use" => {
                                    let _ = ch.send(json!({ "search": true }));
                                }
                                _ => {}
                            }
                            blocks.push(b);
                        }
                        "content_block_delta" => {
                            let i = ev["index"].as_u64().unwrap_or(0) as usize;
                            let d = &ev["delta"];
                            let Some(b) = blocks.get_mut(i) else { continue };
                            match d["type"].as_str().unwrap_or("") {
                                "text_delta" => {
                                    let t = d["text"].as_str().unwrap_or("");
                                    text.push_str(t);
                                    let cur = b["text"].as_str().unwrap_or("").to_string() + t;
                                    b["text"] = json!(cur);
                                    let _ = ch.send(json!({ "text": text }));
                                }
                                "input_json_delta" => {
                                    partial.entry(i).or_default().push_str(d["partial_json"].as_str().unwrap_or(""));
                                }
                                "thinking_delta" => {
                                    let cur = b["thinking"].as_str().unwrap_or("").to_string() + d["thinking"].as_str().unwrap_or("");
                                    b["thinking"] = json!(cur);
                                }
                                "signature_delta" => b["signature"] = d["signature"].clone(),
                                "citations_delta" => {
                                    if !b["citations"].is_array() {
                                        b["citations"] = json!([]);
                                    }
                                    if let Some(a) = b["citations"].as_array_mut() {
                                        a.push(d["citation"].clone());
                                    }
                                }
                                _ => {}
                            }
                        }
                        "content_block_stop" => {
                            let i = ev["index"].as_u64().unwrap_or(0) as usize;
                            if let (Some(js), Some(b)) = (partial.remove(&i), blocks.get_mut(i)) {
                                if let Ok(v) = serde_json::from_str::<Value>(if js.is_empty() { "{}" } else { &js }) {
                                    if let Some(q) = v["query"].as_str() {
                                        let _ = ch.send(json!({ "search": q }));
                                    }
                                    b["input"] = v;
                                }
                            }
                        }
                        "message_delta" => {
                            if let Some(s) = ev["delta"]["stop_reason"].as_str() {
                                stop = s.to_string();
                            }
                        }
                        "error" => {
                            let t = ev["error"]["type"].as_str().unwrap_or("");
                            let m = ev["error"]["message"].as_str().unwrap_or("Something went wrong.");
                            return Err(match t {
                                "overloaded_error" => err("overloaded", "Claude is busy right now. Try again in a moment."),
                                "rate_limit_error" => err("rate_limited", "Too many requests right now. Wait a minute, then try again."),
                                _ => err("api", m),
                            });
                        }
                        _ => {}
                    }
                }
            }
        }

        match stop.as_str() {
            "pause_turn" => {
                messages.push(json!({ "role": "assistant", "content": blocks }));
                continue;
            }
            "refusal" => return Err(err("refusal", "Claude declined this request. Try rewording it.")),
            "max_tokens" => truncated = true,
            _ => {}
        }
        break;
    }
    Ok(json!({ "text": text, "truncated": truncated }))
}

/// End of the next server-sent event (after the blank line), if one has fully arrived.
fn find_event_end(buf: &[u8]) -> Option<usize> {
    for i in 0..buf.len() {
        if buf[i..].starts_with(b"\n\n") {
            return Some(i + 2);
        }
        if buf[i..].starts_with(b"\r\n\r\n") {
            return Some(i + 4);
        }
    }
    None
}

// ---------- Claude Code: the user's own Claude subscription ----------

mod cc {
    use super::{err, ApiError};
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::process::Stdio;
    use tauri::ipc::Channel;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    const NO_WINDOW: u32 = 0x0800_0000;

    /// Where Claude Code lives: the native installer's folder, npm's folder, then PATH.
    pub fn find() -> Option<PathBuf> {
        let mut c: Vec<PathBuf> = Vec::new();
        // Optional override for unusual installs.
        if let Ok(p) = std::env::var("SUPER_PROMPT_CLAUDE") {
            c.push(PathBuf::from(p));
        }
        if let Ok(h) = std::env::var("USERPROFILE") {
            c.push(PathBuf::from(&h).join(".local").join("bin").join("claude.exe"));
        }
        if let Ok(a) = std::env::var("APPDATA") {
            c.push(PathBuf::from(&a).join("npm").join("claude.cmd"));
        }
        if let Some(path) = std::env::var_os("PATH") {
            for d in std::env::split_paths(&path) {
                c.push(d.join("claude.exe"));
                c.push(d.join("claude.cmd"));
            }
        }
        if let Some(p) = c.into_iter().find(|p| p.is_file()) {
            return Some(p);
        }
        desktop_copy()
    }

    /// The copy that ships inside the Claude desktop app (its Code tab), newest version first:
    /// %LOCALAPPDATA%\Claude-Data\<profile>\claude-code\<version>\<build>\claude.exe
    fn desktop_copy() -> Option<PathBuf> {
        let base = PathBuf::from(std::env::var("LOCALAPPDATA").ok()?).join("Claude-Data");
        let dirs = |p: &PathBuf| -> Vec<PathBuf> {
            std::fs::read_dir(p).map(|r| r.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
        };
        let ver = |p: &PathBuf| -> Vec<u64> {
            p.file_name().and_then(|n| n.to_str()).unwrap_or("").split('.').map(|x| x.parse().unwrap_or(0)).collect()
        };
        let mut found: Vec<(Vec<u64>, PathBuf)> = Vec::new();
        for profile in dirs(&base) {
            for v in dirs(&profile.join("claude-code")) {
                for build in dirs(&v) {
                    let exe = build.join("claude.exe");
                    if exe.is_file() {
                        found.push((ver(&v), exe));
                    }
                }
            }
        }
        found.sort();
        found.pop().map(|(_, p)| p)
    }

    fn command(exe: &PathBuf) -> tokio::process::Command {
        let is_cmd = exe.extension().map(|e| e.eq_ignore_ascii_case("cmd")).unwrap_or(false);
        let mut cmd = if is_cmd {
            let mut c = tokio::process::Command::new("cmd");
            c.arg("/C").arg(exe);
            c
        } else {
            tokio::process::Command::new(exe)
        };
        // Without this, an API key in the environment would be billed instead of the subscription.
        cmd.env_remove("ANTHROPIC_API_KEY").env_remove("ANTHROPIC_AUTH_TOKEN");
        cmd.creation_flags(NO_WINDOW);
        cmd
    }

    pub async fn status() -> Value {
        let Some(exe) = find() else { return json!({ "installed": false }) };
        let out = command(&exe).args(["auth", "status"]).stdin(Stdio::null()).output().await;
        let Ok(out) = out else { return json!({ "installed": true, "signedIn": false }) };
        let info: Value = serde_json::from_slice(&out.stdout).unwrap_or(json!({}));
        let method = info["authMethod"].as_str().unwrap_or("none").to_string();
        json!({
            "installed": true,
            "signedIn": out.status.success() && method != "none",
            "method": method,
            "email": info["email"].clone(),
        })
    }

    /// Opens a visible PowerShell window so the user can see and answer what it asks.
    pub fn open_terminal(title: &str, script: &str) -> Result<(), String> {
        std::process::Command::new("cmd")
            .args(["/C", "start", title, "powershell", "-NoExit", "-NoProfile", "-Command", script])
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn alias(model: &str) -> &'static str {
        if model.contains("haiku") { "haiku" } else if model.contains("sonnet") { "sonnet" } else { "opus" }
    }

    fn classify(msg: &str) -> ApiError {
        let m = msg.to_lowercase();
        if m.contains("not logged in") || m.contains("/login") || m.contains("log in") {
            err("cc_login", "Claude Code isn't signed in. Open Settings and click Sign in.")
        } else if m.contains("limit") {
            err("rate_limited", format!("You've reached your Claude plan's usage limit for now. {msg}"))
        } else {
            err("cc", if msg.trim().is_empty() { "Claude Code stopped unexpectedly. Try again.".to_string() } else { msg.trim().to_string() })
        }
    }

    pub async fn run(model: &str, web: bool, input: String, ch: &Channel<Value>) -> Result<Value, ApiError> {
        let exe = find().ok_or_else(|| err("no_cc", "Claude Code isn't installed yet. Open Settings to set it up."))?;
        // An empty working folder, so no project's settings or CLAUDE.md leak in.
        let work = std::env::temp_dir().join("super-prompt-cc");
        let _ = std::fs::create_dir_all(&work);
        let mut cmd = command(&exe);
        cmd.current_dir(&work)
            .args(["-p", "--output-format", "stream-json", "--verbose", "--include-partial-messages"])
            .args(["--model", alias(model), "--no-session-persistence", "--strict-mcp-config"])
            .args(["--setting-sources", "user"])
            .args(["--system-prompt", "You are a careful writing assistant. Follow the instructions in the message exactly and reply with only what they ask for."]);
        if web {
            cmd.args(["--tools", "WebSearch,WebFetch", "--allowedTools", "WebSearch,WebFetch", "--max-turns", "12"]);
        } else {
            cmd.args(["--tools", "", "--max-turns", "1"]);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| err("no_cc", format!("Couldn't start Claude Code: {e}")))?;

        // The prompt goes in on stdin: it can be far longer than a command line allows.
        let mut stdin = child.stdin.take().ok_or_else(|| err("cc", "Couldn't talk to Claude Code."))?;
        tokio::spawn(async move {
            let _ = stdin.write_all(input.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
        let mut stderr = child.stderr.take();
        let stdout = child.stdout.take().ok_or_else(|| err("cc", "Couldn't read from Claude Code."))?;
        let mut lines = BufReader::new(stdout).lines();

        let mut text = String::new();
        let mut result: Option<Result<String, ApiError>> = None;
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            match v["type"].as_str().unwrap_or("") {
                "stream_event" => {
                    let e = &v["event"];
                    match e["type"].as_str().unwrap_or("") {
                        // Each new assistant turn (after a web search) starts the answer over.
                        "message_start" => text.clear(),
                        "content_block_start" => {
                            let b = &e["content_block"];
                            if b["type"] == "tool_use" || b["type"] == "server_tool_use" {
                                let _ = ch.send(json!({ "search": true }));
                            }
                        }
                        "content_block_delta" if e["delta"]["type"] == "text_delta" => {
                            text.push_str(e["delta"]["text"].as_str().unwrap_or(""));
                            let _ = ch.send(json!({ "text": text }));
                        }
                        _ => {}
                    }
                }
                "assistant" => {
                    // Show what it's searching for.
                    if let Some(blocks) = v["message"]["content"].as_array() {
                        for b in blocks {
                            if b["type"] == "tool_use" {
                                if let Some(q) = b["input"]["query"].as_str().or(b["input"]["url"].as_str()) {
                                    let _ = ch.send(json!({ "search": q }));
                                }
                            }
                        }
                    }
                }
                "result" => {
                    let failed = v["is_error"].as_bool().unwrap_or(false) || v["subtype"] != "success";
                    if failed {
                        let msg = v["result"].as_str().map(String::from).unwrap_or_else(|| {
                            v["errors"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default()
                        });
                        // Out of turns after searching still leaves a usable answer if one was written.
                        if v["subtype"] == "error_max_turns" && !text.trim().is_empty() {
                            result = Some(Ok(text.clone()));
                        } else {
                            result = Some(Err(classify(&msg)));
                        }
                    } else {
                        result = Some(Ok(v["result"].as_str().unwrap_or(&text).to_string()));
                    }
                }
                _ => {}
            }
        }
        let status = child.wait().await.ok();
        match result {
            Some(Ok(t)) => Ok(json!({ "text": t, "truncated": false })),
            Some(Err(e)) => Err(e),
            None => {
                let mut msg = String::new();
                if let Some(se) = stderr.as_mut() {
                    let _ = se.read_to_string(&mut msg).await;
                }
                if status.map(|s| s.success()).unwrap_or(false) && !text.is_empty() {
                    Ok(json!({ "text": text, "truncated": false }))
                } else {
                    Err(classify(&msg))
                }
            }
        }
    }
}

// ---------- updates ----------

#[tauri::command]
async fn check_update(app: AppHandle, state: State<'_, AppState>) -> Result<Option<String>, String> {
    let update = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?;
    let version = update.as_ref().map(|u| u.version.clone());
    *state.update.lock().unwrap() = update;
    Ok(version)
}

#[tauri::command]
async fn install_update(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let update = state.update.lock().unwrap().take().ok_or("No update is waiting.")?;
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    app.restart();
}

// ---------- window, tray, shortcut ----------

fn shortcut() -> Shortcut {
    Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Space)
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn main() {
    let started_hidden = std::env::args().any(|a| a == "--hidden");

    tauri::Builder::default()
        // Must be first: a second launch just brings the open window forward.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main(app)))
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_filename("window-state-v2.json")
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all() & !tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                .build(),
        )
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec!["--hidden"])))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _sc, ev| {
                    if ev.state() != ShortcutState::Pressed {
                        return;
                    }
                    if let Some(w) = app.get_webview_window("main") {
                        let front = w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false);
                        if front {
                            let _ = w.hide();
                        } else {
                            show_main(app);
                            let _ = app.emit("nav", "focus");
                        }
                    }
                })
                .build(),
        )
        .setup(move |app| {
            let handle = app.handle().clone();
            let settings = load_settings(&handle);
            if settings.shortcut {
                let _ = handle.global_shortcut().register(shortcut());
            }
            app.manage(AppState {
                settings: Mutex::new(settings),
                runs: Mutex::new(HashMap::new()),
                http: reqwest::Client::builder()
                    .user_agent(concat!("SuperPrompt/", env!("CARGO_PKG_VERSION")))
                    .build()?,
                update: Mutex::new(None),
            });

            // Tray icon next to the clock.
            let open = MenuItem::with_id(app, "open", "Open Super Prompt", true, None::<&str>)?;
            let new = MenuItem::with_id(app, "new", "New prompt", true, None::<&str>)?;
            let fb = MenuItem::with_id(app, "fb", "Quick feedback", true, None::<&str>)?;
            let upd = MenuItem::with_id(app, "upd", "Check for updates", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let sep2 = PredefinedMenuItem::separator(app)?;
            let menu = Menu::with_items(app, &[&open, &sep, &new, &fb, &sep2, &upd, &quit])?;
            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().ok_or("missing icon")?)
                .tooltip("Super Prompt")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, ev| match ev.id.as_ref() {
                    "open" => show_main(app),
                    "new" => {
                        show_main(app);
                        let _ = app.emit("nav", "build");
                    }
                    "fb" => {
                        show_main(app);
                        let _ = app.emit("nav", "fb");
                    }
                    "upd" => {
                        show_main(app);
                        let _ = app.emit("nav", "updates");
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                        show_main(tray.app_handle());
                    }
                })
                .build(app)?;

            // First launch (or first after this update): open big, sized to the screen.
            let first = handle
                .path()
                .app_config_dir()
                .map(|d| !d.join("window-state-v2.json").exists())
                .unwrap_or(false);
            if first {
                if let Some(w) = handle.get_webview_window("main") {
                    if let Ok(Some(m)) = w.current_monitor() {
                        let sf = m.scale_factor();
                        let (sw, sh) = (m.size().width as f64 / sf, m.size().height as f64 / sf);
                        let _ = w.set_size(tauri::LogicalSize::new((sw * 0.84).min(1440.0), (sh * 0.86).min(980.0)));
                        let _ = w.center();
                    }
                }
            }
            if !started_hidden {
                show_main(&handle);
            }

            // Look for an update shortly after start, then every 6 hours.
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(8)).await;
                loop {
                    if let Ok(updater) = handle.updater() {
                        if let Ok(Some(u)) = updater.check().await {
                            let v = u.version.clone();
                            *handle.state::<AppState>().update.lock().unwrap() = Some(u);
                            let _ = handle.emit("update-available", v);
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let tray = window.state::<AppState>().settings.lock().unwrap().close_to_tray;
                if tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            key_status,
            key_set,
            key_clear,
            settings_get,
            settings_set,
            app_version,
            open_keys_page,
            notify,
            sample,
            abort,
            backend_ready,
            cc_status,
            cc_install,
            cc_login,
            check_update,
            install_update
        ])
        .run(tauri::generate_context!())
        .expect("Super Prompt failed to start");
}
