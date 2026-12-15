//! Drive an agent over ACP (Agent Client Protocol) stdio.
//!
//! ACP is the Zed-ecosystem editor↔agent protocol: the client (swarmx)
//! spawns the agent adapter as a direct subprocess and speaks JSON-RPC over
//! its stdin/stdout — `initialize` → `session/new` → `session/prompt` per
//! turn, with `session/update` notifications streamed back. Unlike the PTY
//! engines there is no terminal: the adapter's stdio pipe cannot survive
//! termios processing, so the child runs as a supervised direct process
//! (own session/group, piped stdio) and the agent is observable through the
//! Activity view — same posture as reasonix/zulu serve agents.
//!
//! The swarm MCP server rides the ACP-native channel: `session/new` params
//! carry `mcpServers` (swarmx-mcp stdio entry with per-agent identity in
//! env), so no pre-spawn MCP file patches are needed (the adapter forwards
//! it to the underlying agent — codex-acp advertises `mcpCapabilities`).
//!
//! Turn lifecycle mirrors reasonix: ONE driver task owns prompt submission
//! serially; when a prompt completes (`stopReason` received) it atomically
//! consumes pending wakes and re-prompts the continuation, so a wake that
//! lands mid-turn is picked up at turn-end instead of being lost.

use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, oneshot};
use swarmx_protocol::rest::ConsumeWakesResponse;

use crate::plugins::CliPlugin;
use crate::registry::{AgentChannel, AgentSlot, Lifecycle, LifecycleEvent};
use crate::spawn::{AgentSpawn, FORWARDED_ENV_KEYS};

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>;
type Writer = Arc<tokio::sync::Mutex<ChildStdin>>;

struct PromptJob {
    text: String,
    done: Option<oneshot::Sender<Result<String>>>,
}

/// Live handle to a running ACP agent. Cheap to clone (all Arcs/channels).
pub struct AcpHandle {
    pid: u32,
    session_id: Arc<Mutex<Option<String>>>,
    prompt_tx: mpsc::Sender<PromptJob>,
    server_url: String,
    agent_id: String,
    alive: Arc<AtomicBool>,
}

impl AcpHandle {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn session_id(&self) -> Option<String> {
        self.session_id.lock().clone()
    }

    /// Enqueue a turn without waiting for it (bootstrap / wake kick). The
    /// driver serializes jobs behind any running turn.
    pub fn submit(&self, text: String) -> Result<()> {
        self.prompt_tx
            .try_send(PromptJob { text, done: None })
            .map_err(|e| anyhow!("ACP prompt queue unavailable: {e}"))
    }

    /// Enqueue a turn and wait for its full completion (probe path).
    pub async fn prompt_and_wait(&self, text: &str, timeout: Duration) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        self.prompt_tx
            .try_send(PromptJob {
                text: text.to_string(),
                done: Some(tx),
            })
            .map_err(|e| anyhow!("ACP prompt queue unavailable: {e}"))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(anyhow!("ACP driver dropped the prompt")),
            Err(_) => Err(anyhow!("ACP prompt timed out after {timeout:?}")),
        }
    }

}

async fn write_line(writer: &Writer, v: &Value) -> Result<()> {
    let mut line = serde_json::to_string(v)?;
    line.push('\n');
    let mut stdin = writer.lock().await;
    stdin
        .write_all(line.as_bytes())
        .await
        .context("write ACP stdin")?;
    stdin.flush().await.context("flush ACP stdin")
}

async fn acp_request(
    pending: &Pending,
    writer: &Writer,
    next_id: &AtomicI64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    pending.lock().insert(id, tx);
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    if let Err(e) = write_line(writer, &req).await {
        pending.lock().remove(&id);
        return Err(e);
    }
    match rx.await {
        Ok(v) => {
            if let Some(err) = v.get("error") {
                let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("ACP error");
                Err(anyhow!("ACP {method} failed: {msg}"))
            } else {
                Ok(v.get("result").cloned().unwrap_or(Value::Null))
            }
        }
        Err(_) => Err(anyhow!("ACP {method}: connection closed awaiting response")),
    }
}

/// One line of the adapter's stdout → pending resolution, activity mirror,
/// or an agent→client request answer (permissions). Runs for the agent's
/// whole life; exits at EOF (adapter death).
async fn run_reader(
    stdout: tokio::process::ChildStdout,
    pending: Pending,
    writer: Writer,
    turn_text: Arc<Mutex<String>>,
    seq: Arc<AtomicU32>,
    server_url: String,
    agent_id: String,
) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            tracing::debug!(agent = %agent_id, line = %line, "acp: non-JSON stdout line ignored");
            continue;
        };
        if let Some(id) = v.get("id").and_then(|i| i.as_i64()) {
            if let Some(tx) = pending.lock().remove(&id) {
                let _ = tx.send(v);
                continue;
            }
        }
        match v.get("method").and_then(|m| m.as_str()) {
            Some("session/update") => {
                let update = v.pointer("/params/update").cloned().unwrap_or(Value::Null);
                handle_update(&update, &turn_text, &seq, &server_url, &agent_id).await;
            }
            Some("session/request_permission") => {
                let id = v.get("id").and_then(|i| i.as_i64());
                let options = v
                    .pointer("/params/options")
                    .and_then(|o| o.as_array())
                    .cloned()
                    .unwrap_or_default();
                let chosen = options
                    .iter()
                    .find(|o| {
                        matches!(
                            o.get("kind").and_then(|k| k.as_str()),
                            Some("allow_once" | "allow_always")
                        )
                    })
                    .or_else(|| options.first())
                    .and_then(|o| o.get("optionId").and_then(|i| i.as_str()))
                    .unwrap_or("")
                    .to_string();
                tracing::debug!(agent = %agent_id, option = %chosen, "acp: auto-selected permission");
                let resp = if chosen.is_empty() {
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": { "outcome": "cancelled" } } })
                } else {
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": { "outcome": "selected", "optionId": chosen } } })
                };
                let _ = write_line(&writer, &resp).await;
            }
            Some(method) => {
                // fs/*, terminal/*, … — capabilities we did not advertise.
                // Answer with a protocol error instead of hanging the agent.
                if let Some(id) = v.get("id").and_then(|i| i.as_i64()) {
                    let resp = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("swarmx ACP client does not support {method}") } });
                    let _ = write_line(&writer, &resp).await;
                }
            }
            None => {}
        }
    }
    tracing::debug!(agent = %agent_id, "acp: adapter stdout EOF");
}

/// Mirror one `session/update` into the Activity view (best-effort HTTP,
/// same ingress reasonix uses) and accumulate message text for the turn.
async fn handle_update(
    update: &Value,
    turn_text: &Arc<Mutex<String>>,
    seq: &Arc<AtomicU32>,
    server_url: &str,
    agent_id: &str,
) {
    match update.get("sessionUpdate").and_then(|k| k.as_str()) {
        Some("agent_message_chunk") => {
            if let Some(text) = update.pointer("/content/text").and_then(|t| t.as_str()) {
                turn_text.lock().push_str(text);
            }
        }
        Some("tool_call") => {
            let label = update
                .get("title")
                .and_then(|t| t.as_str())
                .or_else(|| update.get("kind").and_then(|k| k.as_str()))
                .unwrap_or("tool")
                .to_string();
            let n = seq.fetch_add(1, Ordering::Relaxed);
            post_activity(server_url, agent_id, "running", &label, n).await;
        }
        Some("tool_call_update") => {
            let status = update.get("status").and_then(|s| s.as_str()).unwrap_or("");
            if status == "completed" || status == "failed" {
                let label = update
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let n = seq.fetch_add(1, Ordering::Relaxed);
                post_activity(server_url, agent_id, status, &label, n).await;
            }
        }
        _ => {}
    }
}

async fn post_activity(server_url: &str, agent_id: &str, phase: &str, label: &str, seq: u32) {
    let Ok(c) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return;
    };
    let url = format!(
        "{}/api/agent/{}/activity",
        server_url.trim_end_matches('/'),
        agent_id
    );
    let _ = c
        .post(&url)
        .json(&json!({ "phase": phase, "label": label, "seq": seq }))
        .send()
        .await;
}

/// Serialize all prompts for one agent; after each turn, chain into pending
/// wakes (the reasonix turn_done loop, over ACP stopReason instead of SSE).
/// Waits for the session handshake before touching the queue.
async fn run_driver(
    mut jobs: mpsc::Receiver<PromptJob>,
    ready_rx: oneshot::Receiver<Result<String>>,
    pending: Pending,
    writer: Writer,
    next_id: Arc<AtomicI64>,
    session_slot: Arc<Mutex<Option<String>>>,
    turn_text: Arc<Mutex<String>>,
    seq: Arc<AtomicU32>,
    server_url: String,
    agent_id: String,
    alive: Arc<AtomicBool>,
) {
    let session_id = match ready_rx.await {
        Ok(Ok(id)) => id,
        Ok(Err(e)) => {
            tracing::warn!(agent = %agent_id, error = %e, "acp: session handshake failed; driver exiting");
            return;
        }
        Err(_) => {
            tracing::warn!(agent = %agent_id, "acp: handshake task dropped; driver exiting");
            return;
        }
    };
    *session_slot.lock() = Some(session_id.clone());

    while let Some(job) = jobs.recv().await {
        let mut current = Some(job);
        while let Some(job) = current.take() {
            turn_text.lock().clear();
            let result = acp_request(
                &pending,
                &writer,
                &next_id,
                "session/prompt",
                json!({
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": job.text }],
                }),
            )
            .await;
            let text = turn_text.lock().clone();
            match &result {
                Ok(_) => {
                    let summary: String =
                        text.lines().next().unwrap_or("").chars().take(120).collect();
                    let n = seq.fetch_add(1, Ordering::Relaxed);
                    post_activity(&server_url, &agent_id, "done", &summary, n).await;
                    if let Some(done) = job.done {
                        let _ = done.send(Ok(text));
                    }
                }
                Err(e) => {
                    tracing::warn!(agent = %agent_id, error = %format!("{e:#}"), "acp: prompt failed");
                    if let Some(done) = job.done {
                        let _ = done.send(Err(anyhow!(e.to_string())));
                    }
                    break;
                }
            }
            if !alive.load(Ordering::Relaxed) {
                break;
            }
            // Turn-end: claim pending wakes and continue with the recipe.
            let consumed = async {
                let url = format!(
                    "{}/api/message/consume_wakes",
                    server_url.trim_end_matches('/')
                );
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()?;
                let resp = client
                    .post(&url)
                    .query(&[("to", agent_id.as_str())])
                    .send()
                    .await?;
                resp.json::<ConsumeWakesResponse>()
                    .await
                    .context("consume_wakes response")
            }
            .await;
            match consumed {
                Ok(resp) if resp.count > 0 => {
                    current = Some(PromptJob {
                        text: resp.continuation(),
                        done: None,
                    });
                }
                Ok(_) => break,
                Err(e) => {
                    tracing::debug!(agent = %agent_id, error = %e, "acp: consume_wakes failed");
                    break;
                }
            }
        }
    }
}


/// Pick the ACP auth method to authenticate with: the env-var method when
/// its key is present in OUR env (it was forwarded to the child), else the
/// first advertised method.
fn auth_method(init: &Value) -> String {
    let methods = init
        .get("authMethods")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default();
    for m in &methods {
        if m.get("type").and_then(|t| t.as_str()) != Some("env_var") {
            continue;
        }
        let vars = m
            .pointer("/vars")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let env_ready = vars.iter().any(|v| {
            v.get("name")
                .and_then(|n| n.as_str())
                .is_some_and(|name| std::env::var_os(name).is_some())
        });
        if env_ready {
            if let Some(id) = m.get("id").and_then(|i| i.as_str()) {
                return id.to_string();
            }
        }
    }
    methods
        .first()
        .and_then(|m| m.get("id").and_then(|i| i.as_str()))
        .unwrap_or_default()
        .to_string()
}

/// Spawn an ACP agent: supervised direct child (own session/group, piped
/// stdio). The `initialize` + `session/new` handshake runs on a background
/// task (the driver waits for it via the ready channel; `ShimReady` fires
/// when the session exists, matching the PTY lifecycle contract). Mirrors
/// `spawn_agent`'s slot contract minus PTY/recorder.
pub fn spawn_acp_agent(
    plugin: &CliPlugin,
    role: Option<String>,
    model: Option<String>,
    workspace: &std::path::Path,
    agent_id: &str,
    mcp_bin: &std::path::Path,
    server_url: &str,
) -> Result<AgentSpawn> {
    let program = crate::runtime_path::resolve_executable(&plugin.binary).with_context(|| {
        format!(
            "{} not found on PATH (install the ACP adapter, e.g. `npm i -g @zed-industries/codex-acp`)",
            plugin.binary
        )
    })?;
    if let Some(m) = &model {
        // v1: ACP model selection (`session/set_model`) is adapter-specific;
        // the session default applies. Logged so the drop is visible.
        tracing::debug!(agent = %agent_id, model = %m, "acp: model requested; session default applies in v1");
    }

    let mut env: HashMap<String, String> = HashMap::new();
    env.insert(
        "PATH".into(),
        crate::runtime_path::augmented_path()
            .to_string_lossy()
            .into_owned(),
    );
    if let Some(home) = crate::runtime_path::swarmx_home() {
        let home = home.to_string_lossy().into_owned();
        env.insert("HOME".into(), home.clone());
        env.insert("USERPROFILE".into(), home);
    }
    for key in FORWARDED_ENV_KEYS {
        if let Ok(v) = std::env::var(key) {
            env.insert(key.to_string(), v);
        }
    }
    // Provider keys the plugin declares may reach its child (codex-acp's
    // CODEX_API_KEY env auth method). Nothing else ambient leaks in.
    for prefix in &plugin.provider_env_prefixes {
        for (k, v) in std::env::vars() {
            if k.starts_with(prefix) {
                env.insert(k, v);
            }
        }
    }
    env.insert("SWARMX_AGENT_ID".into(), agent_id.to_string());
    env.insert("SWARMX_SERVER_URL".into(), server_url.to_string());

    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&plugin.default_args)
        .current_dir(workspace)
        .env_clear()
        .envs(&env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0000_0200 /* CREATE_NEW_PROCESS_GROUP */);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn ACP adapter {} for {agent_id}", program.display()))?;
    let pid = child.id().context("ACP adapter child has no pid")?;
    let stdin = child.stdin.take().context("ACP adapter stdin missing")?;
    let stdout = child.stdout.take().context("ACP adapter stdout missing")?;
    let stderr = child.stderr.take().context("ACP adapter stderr missing")?;

    let alive = Arc::new(AtomicBool::new(true));
    let exit_code: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
    let lifecycle = Arc::new(Mutex::new(Lifecycle::default()));
    let (lifecycle_tx, _rx) = tokio::sync::broadcast::channel(16);

    {
        let agent_id = agent_id.to_string();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(agent = %agent_id, line = %line, "acp adapter stderr");
            }
        });
    }
    {
        let alive = alive.clone();
        let exit_code = exit_code.clone();
        let lifecycle = lifecycle.clone();
        let lifecycle_tx = lifecycle_tx.clone();
        let agent_id = agent_id.to_string();
        tokio::spawn(async move {
            let code = match child.wait().await {
                Ok(s) => s.code().unwrap_or(-1),
                Err(_) => -1,
            };
            *exit_code.lock() = Some(code);
            alive.store(false, Ordering::Relaxed);
            lifecycle.lock().shim_exit = Some(code);
            let _ = lifecycle_tx.send(LifecycleEvent::ShimExit(code));
            tracing::info!(agent = %agent_id, code, "acp adapter exited");
        });
    }

    let writer: Writer = Arc::new(tokio::sync::Mutex::new(stdin));
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let next_id = Arc::new(AtomicI64::new(1));
    let turn_text = Arc::new(Mutex::new(String::new()));
    let seq = Arc::new(AtomicU32::new(0));
    let session_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    // Reader owns stdout for the agent's life.
    tokio::spawn(run_reader(
        stdout,
        pending.clone(),
        writer.clone(),
        turn_text.clone(),
        seq.clone(),
        server_url.to_string(),
        agent_id.to_string(),
    ));

    // Handshake task: initialize → session/new (with swarm MCP) → ready.
    let (ready_tx, ready_rx) = oneshot::channel::<Result<String>>();
    {
        let pending = pending.clone();
        let writer = writer.clone();
        let next_id = next_id.clone();
        let lifecycle = lifecycle.clone();
        let lifecycle_tx = lifecycle_tx.clone();
        let mcp_bin = mcp_bin.to_path_buf();
        let workspace = workspace.to_path_buf();
        let server_url = server_url.to_string();
        let agent_id = agent_id.to_string();
        let pid = pid;
        tokio::spawn(async move {
            let run = async {
                let init = acp_request(
                    &pending,
                    &writer,
                    &next_id,
                    "initialize",
                    json!({
                        "protocolVersion": 1,
                        "clientCapabilities": {
                            "fs": { "readTextFile": false, "writeTextFile": false },
                            "terminal": false
                        }
                    }),
                )
                .await
                .context("ACP initialize")?;
                let proto = init.get("protocolVersion").and_then(|v| v.as_i64());
                if proto != Some(1) {
                    anyhow::bail!("ACP adapter negotiated protocolVersion={proto:?}, expected 1");
                }
                let make_params = || {
                    json!({
                        "cwd": workspace.to_string_lossy(),
                        "mcpServers": [{
                            "name": "swarmx-swarm",
                            "command": mcp_bin.to_string_lossy(),
                            "args": [],
                            "env": [
                                { "name": "SWARMX_AGENT_ID", "value": agent_id },
                                { "name": "SWARMX_SERVER_URL", "value": server_url }
                            ]
                        }]
                    })
                };
                let session = match acp_request(
                    &pending,
                    &writer,
                    &next_id,
                    "session/new",
                    make_params(),
                )
                .await
                {
                    Ok(s) => s,
                    Err(e) if e.to_string().contains("Authentication required") => {
                        // ACP auth flow: authenticate with an advertised
                        // method, then retry session/new once. Env-var
                        // method wins when its key is in the child env
                        // (forwarded CODEX_API_KEY); otherwise the first
                        // advertised method (chatgpt login state on disk
                        // usually makes this a no-op selection).
                        let method_id = auth_method(&init);
                        tracing::info!(agent = %agent_id, method = %method_id, "acp: authenticating before session/new");
                        // Bounded: chatgpt auth may wait on a browser OAuth
                        // round-trip the headless server cannot complete.
                        match tokio::time::timeout(
                            Duration::from_secs(20),
                            acp_request(
                                &pending,
                                &writer,
                                &next_id,
                                "authenticate",
                                json!({ "methodId": method_id }),
                            ),
                        )
                        .await
                        {
                            Ok(r) => {
                                r.context("ACP authenticate")?;
                            }
                            Err(_) => {
                                anyhow::bail!(
                                    "ACP authenticate timed out (method={method_id});                                      log the CLI in first (e.g. `codex login` / `claude login`) or set its API-key env var"
                                )
                            }
                        }
                        acp_request(
                            &pending,
                            &writer,
                            &next_id,
                            "session/new",
                            make_params(),
                        )
                        .await
                        .context("ACP session/new after authenticate")?
                    }
                    Err(e) => return Err(e.context("ACP session/new")),
                };
                session
                    .get("sessionId")
                    .and_then(|s| s.as_str())
                    .map(str::to_string)
                    .context("ACP session/new returned no sessionId")
            };
            match run.await {
                Ok(id) => {
                    lifecycle.lock().shim_ready = true;
                    let _ = lifecycle_tx.send(LifecycleEvent::ShimReady);
                    let _ = ready_tx.send(Ok(id));
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    tracing::warn!(agent = %agent_id, error = %msg, "acp: handshake failed; killing adapter");
                    crate::registry::kill_process_group(pid);
                    let _ = ready_tx.send(Err(e));
                }
            }
        });
    }

    let (prompt_tx, prompt_rx) = mpsc::channel::<PromptJob>(64);
    let handle = Arc::new(AcpHandle {
        pid,
        session_id: session_id.clone(),
        prompt_tx,
        server_url: server_url.to_string(),
        agent_id: agent_id.to_string(),
        alive: alive.clone(),
    });
    tokio::spawn(run_driver(
        prompt_rx,
        ready_rx,
        pending,
        writer,
        next_id,
        session_id,
        turn_text,
        seq,
        server_url.to_string(),
        agent_id.to_string(),
        alive.clone(),
    ));

    let slot = AgentSlot {
        channel: AgentChannel::Process {
            pid,
            alive,
            exit_code,
        },
        lifecycle,
        lifecycle_tx,
        cli: plugin.id.clone(),
        role: role.unwrap_or_else(|| plugin.id.clone()),
        workspace: workspace.to_string_lossy().into_owned(),
        paused: Arc::new(AtomicBool::new(false)),
        mcp_ready: tokio::sync::watch::channel(false).0,
        tui_http_port: None,
        serve_http_port: None,
        live_delivery: crate::input_delivery::LiveDelivery::Acp(handle),
    };

    Ok(AgentSpawn {
        agent_id: agent_id.to_string(),
        slot,
        transcript_session_id: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const FAKE_ACP: &str = r#"#!/usr/bin/env python3
import sys, json
def send(obj):
    print(json.dumps(obj), flush=True)
for line in sys.stdin:
    try:
        req = json.loads(line)
    except Exception:
        continue
    m = req.get("method")
    i = req.get("id")
    if m == "initialize":
        send({"jsonrpc": "2.0", "id": i, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif m == "session/new":
        send({"jsonrpc": "2.0", "id": i, "result": {"sessionId": "fake-session-1"}})
    elif m == "session/prompt":
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "fake-session-1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "1239"}}}})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "fake-session-1", "update": {"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "swarmx-swarm__read", "kind": "read", "status": "pending"}}})
        send({"jsonrpc": "2.0", "id": i, "result": {"stopReason": "end_turn"}})
    elif i is not None:
        send({"jsonrpc": "2.0", "id": i, "result": {}})
"#;

    #[tokio::test]
    #[cfg(unix)]
    async fn spawn_and_prompt_roundtrip_with_fake_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake-acp.py");
        std::fs::write(&fake, FAKE_ACP).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let reg = crate::plugins::PluginRegistry::builtin();
        let mut plugin = reg
            .get("codex-acp")
            .expect("codex-acp builtin plugin")
            .clone();
        plugin.binary = fake.to_string_lossy().into_owned();

        let spawn = spawn_acp_agent(
            &plugin,
            None,
            None,
            dir.path(),
            "codex-acp-test1",
            std::path::Path::new("/bin/true"),
            "http://127.0.0.1:9",
        )
        .expect("spawn fake ACP agent");
        let slot = spawn.slot;
        assert!(slot.is_alive(), "adapter child alive after spawn");
        assert!(slot.pty_stream().is_none(), "ACP agent has no PTY stream");
        assert!(slot.pty_input().is_none(), "ACP agent has no PTY input");

        let handle = match slot.live_delivery() {
            crate::input_delivery::LiveDelivery::Acp(h) => h.clone(),
            other => panic!("expected Acp live delivery, got {}", other.kind_name()),
        };
        let text = handle
            .prompt_and_wait("What is 318 plus 921?", Duration::from_secs(15))
            .await
            .expect("prompt round-trip");
        assert!(text.contains("1239"), "accumulated chunk text, got: {text}");
        assert_eq!(handle.session_id().as_deref(), Some("fake-session-1"));

        slot.kill();
    }

    #[test]
    fn claude_acp_plugin_declares_sdk_billing() {
        let reg = crate::plugins::PluginRegistry::builtin();
        let p = reg.get("claude-acp").expect("claude-acp builtin plugin");
        assert_eq!(p.input_delivery, crate::plugins::InputDelivery::AcpStdio);
        assert_eq!(
            p.billing_surface,
            crate::plugins::BillingSurface::AgentSdkCredits
        );
        assert!(
            p.requires_explicit_billing_opt_in,
            "SDK credit billing must require explicit opt-in"
        );
        assert_eq!(p.provider_env_prefixes, vec!["ANTHROPIC_"]);
    }

    #[test]
    fn codex_acp_plugin_declares_acp_stdio() {
        let reg = crate::plugins::PluginRegistry::builtin();
        let p = reg
            .get("codex-acp")
            .expect("codex-acp builtin plugin");
        assert_eq!(p.input_delivery, crate::plugins::InputDelivery::AcpStdio);
        assert_eq!(p.binary, "codex-acp");
        assert!(!p.auto_inject_mcp, "MCP rides ACP session/new, not files");
    }
}
