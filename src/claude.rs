//! Models that run in Claude Code instead of the API, with the login of a Claude subscription.
//!
//! Claude Code only replaces the model loop in `agent.rs`. It runs next to the hub, not in the agent's container, and
//! has none of its own tools, only those of the hub (`tools.rs`), which it reaches over MCP. So agents never get near
//! the login, and messages, notes, secrets and logs work the same. The conversation is also kept in `Context`, so that
//! an agent can change between Claude Code and the API at any time.

use crate::{
    Defer, Hub,
    agent::{self, Next, Outcome},
    db::{self, Agent},
    docker, images,
    log::{self, Log},
    memory::Context,
    models::{Model, Provider, SYSTEM},
    secrets, tools,
};
use anthropic::types::beta::messages::BetaContentBlockParam;
use anyhow::{Context as _, Result, bail, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};

/// Instead of a URL, for the provider whose models run in Claude Code.
pub const URL: &str = "claude-code";

/// What Claude Code puts before the names of our tools.
const PREFIX: &str = "mcp__hub__";

/// How long a token from `claude setup-token` is valid. The token itself does not tell.
pub const TOKEN_SECONDS: i64 = 365 * 86400;
const WARN_SECONDS: i64 = 14 * 86400;

/// Longer than an agent can `wait`.
const TOOL_TIMEOUT_MS: &str = "4000000";

const NOTE: &str = "

# Technical note

You run in Claude Code. Your tools have the prefix `mcp__hub__` there, so `bash` in this text means `mcp__hub__bash`. \
What it calls messages from \"the user\" comes from the hub: look at `from` to see who wrote a message. What it says about the \
environment, such as the working directory, is about the machine of the hub, and not about your container.";

/// Runs that are going on in Claude Code, by the token with which it uses the tools.
#[derive(Default)]
pub struct Sessions {
    port: OnceLock<u16>,
    open: Mutex<HashMap<String, Arc<Session>>>,
}

struct Session {
    /// None: only a test of the model. Its tools do nothing.
    agent: Option<Agent>,
    /// In the context so far.
    images: AtomicUsize,
    /// A tool is done. The run answers when Claude Code may go on.
    steps: mpsc::UnboundedSender<oneshot::Sender<()>>,
    /// Input of the first tool call in a test.
    tested: Mutex<Option<Value>>,
}

// --- tools ---

/// Offers the tools to Claude Code. Only on this machine's loopback, which agents and the internet cannot reach.
pub async fn serve(hub: Arc<Hub>) -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    hub.claude.port.set(listener.local_addr()?.port()).ok();
    let router = Router::new().route("/mcp", post(mcp)).layer(DefaultBodyLimit::max(64 << 20)).with_state(hub);
    tokio::spawn(async move { axum::serve(listener, router).await });
    Ok(())
}

/// The few parts of the Model Context Protocol that are needed for tools.
async fn mcp(State(hub): State<Arc<Hub>>, headers: HeaderMap, Json(request): Json<Value>) -> Response {
    let token = headers.get("authorization").and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
    let session = token.and_then(|t| hub.claude.open.lock().unwrap().get(t).cloned());
    let Some(session) = session else { return StatusCode::UNAUTHORIZED.into_response() };
    let Some(id) = request.get("id") else { return StatusCode::ACCEPTED.into_response() };
    let params = &request["params"];
    let result = match request["method"].as_str().unwrap_or_default() {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "hub", "version": env!("CARGO_PKG_VERSION")},
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": definitions()}),
        "tools/call" => {
            let (content, is_error) = match call(&hub, &session, params["name"].as_str().unwrap_or_default(), &params["arguments"]).await {
                Ok(content) => (content, false),
                Err(e) => (json!([{"type": "text", "text": hidden(&hub, &session, format!("{e:#}"))}]), true),
            };
            // New messages have to be there before the result, so that the agent sees both at the same time.
            let (done, go_on) = oneshot::channel();
            if session.steps.send(done).is_ok() {
                go_on.await.ok();
            }
            json!({"content": content, "isError": is_error})
        }
        _ => return Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unknown method"}})).into_response(),
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

fn hidden(hub: &Hub, session: &Session, text: String) -> String {
    let Some(me) = &session.agent else { return text };
    secrets::hide(hub, me.id, text).unwrap_or_else(|e| format!("the result cannot be shown: {e:#}"))
}

fn definitions() -> Vec<Value> {
    let tools = tools::definitions().into_iter().filter_map(|t| serde_json::to_value(t).ok());
    tools
        .map(|t| {
            json!({
                "name": t["name"], "description": t["description"], "inputSchema": t["input_schema"],
                // Claude Code runs several calls in one reply at the same time if they claim to be read-only, and otherwise in order.
                "annotations": {"readOnlyHint": t["name"] == "bash" || t["name"] == "view_image"},
                // Otherwise it puts long results into a file, which the agent cannot read.
                "_meta": {"anthropic/maxResultSizeChars": 500_000},
            })
        })
        .collect()
}

/// Returns content as MCP knows it.
async fn call(hub: &Arc<Hub>, session: &Session, tool: &str, input: &Value) -> Result<Value> {
    let input = if input.is_null() { json!({}) } else { input.clone() };
    let Some(me) = &session.agent else {
        session.tested.lock().unwrap().get_or_insert(input);
        return Ok(json!([{"type": "text", "text": "Posted."}]));
    };
    if tool == "view_image" {
        let before = session.images.fetch_add(1, Ordering::Relaxed);
        ensure!(before < images::MAX_COUNT, "there are already {} images in your context. You can look at more when you start with a fresh one", images::MAX_COUNT);
        let (image, text) = images::view(hub, me, input).await?;
        let source = &serde_json::to_value(image)?["source"];
        return Ok(json!([
            {"type": "image", "data": source["data"], "mimeType": source["media_type"]},
            {"type": "text", "text": secrets::hide(hub, me.id, text)?},
        ]));
    }
    let text = tools::run(hub, me, tool, input).await?;
    Ok(json!([{"type": "text", "text": secrets::hide(hub, me.id, text)?}]))
}

// --- the program ---

/// Where Claude Code keeps the conversation: next to the agent's home, where no agent can see it.
fn dir(hub: &Hub, agent: i64) -> Result<PathBuf> {
    Ok(docker::dir(hub, agent)?.join("claude"))
}

pub fn forget(hub: &Hub, agent: i64) -> Result<()> {
    match std::fs::remove_dir_all(dir(hub, agent)?) {
        // It may still be writing. What is left then is removed when the next conversation begins.
        Err(e) if !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty) => Err(e.into()),
        _ => Ok(()),
    }
}

/// Whether Claude Code can carry on with this conversation.
fn exists(dir: &Path, session: &str) -> bool {
    let projects = std::fs::read_dir(dir.join("projects")).into_iter().flatten().flatten();
    projects.into_iter().any(|p| p.path().join(format!("{session}.jsonl")).exists())
}

fn uuid() -> String {
    let x = rand::random::<u128>() & !(0xf << 76) & !(0x3 << 62) | 4 << 76 | 2 << 62;
    let s = format!("{x:032x}");
    [&s[..8], &s[8..12], &s[12..16], &s[16..20], &s[20..]].join("-")
}

/// Claude Code while it runs. It is killed when this is dropped.
struct Program {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    errors: tokio::task::JoinHandle<String>,
    /// Lines for its input, which is closed when this is gone. Written by a task of its own, so that both sides can't wait for each other.
    input: Option<mpsc::UnboundedSender<String>>,
}

impl Program {
    fn start(hub: &Hub, (model, provider): (&Model, &Provider), dir: &Path, token: &str, session: [&str; 2]) -> Result<Self> {
        ensure!(!provider.key.is_empty(), "the token is missing. Run `claude setup-token` on your computer, and enter it on the page Models");
        std::fs::create_dir_all(dir)?;
        let url = format!("http://127.0.0.1:{}/mcp", hub.claude.port.get().context("the tools are not ready")?);
        let servers = json!({"mcpServers": {"hub": {"type": "http", "url": url, "headers": {"authorization": format!("Bearer {token}")}}}});
        let mut command = Command::new("claude");
        command
            .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"])
            // Usage of each call, and when it has read our messages.
            .args(["--include-partial-messages", "--replay-user-messages"])
            // Nothing but our tools, and no settings from files.
            .args(["--tools", "", "--allowedTools", "mcp__hub", "--permission-mode", "dontAsk", "--disable-slash-commands"])
            .args(["--strict-mcp-config", "--mcp-config", &servers.to_string(), "--setting-sources", ""])
            .args(["--settings", r#"{"showThinkingSummaries":true}"#])
            .args(["--system-prompt", &format!("{}{NOTE}", SYSTEM.trim_end()), "--model", &model.api_name])
            .args(session);
        if !model.effort.is_empty() {
            command.args(["--effort", &model.effort]);
        }
        // Not the environment of the hub: an API key in it would be used instead of the subscription.
        command.env_clear();
        for name in ["PATH", "LANG", "HTTPS_PROXY", "SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        if let Some(url) = &hub.cfg.claude_api {
            command.env("ANTHROPIC_BASE_URL", url);
        }
        command.env("NO_PROXY", "127.0.0.1").env("HOME", dir).env("CLAUDE_CONFIG_DIR", dir).env("CLAUDE_CODE_OAUTH_TOKEN", &provider.key).envs([
            // The hub decides when a context ends, and it has its own memory.
            ("DISABLE_AUTO_COMPACT", "1"),
            ("DISABLE_COMPACT", "1"),
            ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
            ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            ("DISABLE_AUTOUPDATER", "1"),
            // All tools from the start.
            ("ENABLE_TOOL_SEARCH", "false"),
            ("MCP_CONNECTION_NONBLOCKING", "0"),
            ("MCP_TOOL_TIMEOUT", TOOL_TIMEOUT_MS),
            ("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT", TOOL_TIMEOUT_MS),
            ("MAX_MCP_OUTPUT_TOKENS", "200000"),
            ("CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH", "20000"),
            // The hub tries again later.
            ("CLAUDE_CODE_MAX_RETRIES", "3"),
        ]);
        let mut child = command
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("starting Claude Code")?;
        let mut stdin = child.stdin.take().unwrap();
        let (input, mut queue) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = queue.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let mut stderr = child.stderr.take().unwrap();
        let errors = tokio::spawn(async move {
            let mut text = vec![];
            (&mut stderr).take(10_000).read_to_end(&mut text).await.ok();
            tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await.ok();
            String::from_utf8_lossy(&text).trim().to_string()
        });
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Ok(Program { child, lines, errors, input: Some(input) })
    }

    fn write(&self, line: Value) {
        if let Some(input) = &self.input {
            input.send(format!("{line}\n")).ok(); // if it has ended, `next` tells
        }
    }

    /// Returns the id by which it confirms that it has read this.
    fn say(&self, blocks: &[BetaContentBlockParam]) -> String {
        let id = uuid();
        self.write(json!({"type": "user", "uuid": id, "parent_tool_use_id": null, "message": {"role": "user", "content": blocks}}));
        id
    }

    async fn next(&mut self) -> Result<Value> {
        while let Some(line) = self.lines.next_line().await? {
            if let Ok(event) = serde_json::from_str(&line) {
                return Ok(event);
            }
        }
        let errors = timeout(Duration::from_secs(5), &mut self.errors).await;
        bail!("Claude Code ended unexpectedly: {}", errors.ok().and_then(Result::ok).unwrap_or_default());
    }

    /// Gives it the time to save the conversation.
    async fn end(mut self) {
        self.input = None;
        let rest = async {
            while let Ok(Some(_)) = self.lines.next_line().await {}
            self.child.wait().await.ok();
        };
        timeout(Duration::from_secs(10), rest).await.ok();
    }

    /// Ends it in the middle of a run.
    async fn interrupt(self) {
        self.write(json!({"type": "control_request", "request_id": uuid(), "request": {"subtype": "interrupt"}}));
        self.end().await;
    }
}

/// An agent without its tools could not even tell anybody that something is wrong.
fn check_tools(event: &Value) -> Result<()> {
    let tools = event["tools"].as_array().map(Vec::as_slice).unwrap_or_default();
    let ours = tools.iter().filter(|t| t.as_str().is_some_and(|t| t.starts_with(PREFIX))).count();
    ensure!(ours == tools.len() && ours == tools::definitions().len(), "Claude Code does not have exactly the tools of the hub, but {tools:?}");
    Ok(())
}

/// How a turn failed, if it did, and whether that would hit every agent alike: limits, a bad login, the network.
fn failure(event: &Value, limit: &Value) -> Option<(String, bool)> {
    if event["is_error"] != true && event["subtype"] == "success" {
        return None;
    }
    let mut text = match (event["result"].as_str(), event["errors"].as_array()) {
        (Some(text), _) if !text.is_empty() => text.to_string(),
        (_, Some(errors)) => errors.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"),
        _ => event["subtype"].as_str().unwrap_or("unknown error").to_string(),
    };
    if let Some(at) = limit["resetsAt"].as_i64().filter(|_| limit["status"] == "rejected") {
        text += &format!(" (the limit of the subscription ends {})", crate::time(at));
    }
    if event["api_error_status"] == 401 {
        text += "\nThe token may have expired. Run `claude setup-token` on your computer, and enter the new one on the page Models.";
    }
    let bad_request = matches!(event["api_error_status"].as_i64(), Some(400 | 413 | 422));
    Some((text, event["is_error"] == true && event["subtype"] == "success" && !bad_request))
}

/// Tells the human in time that a token has to be replaced.
pub fn check_tokens(hub: &Hub) -> Result<()> {
    for p in hub.db.providers()?.iter().filter(|p| p.enabled && p.is_claude_code()) {
        let Some(end) = p.key_at.map(|at| at + TOKEN_SECONDS) else { continue };
        if end - db::now() < WARN_SECONDS && hub.db.claim_key_notice(p.id)? {
            let text = format!(
                "The token of the model provider {} expires around {}. Run `claude setup-token` on your computer, and enter the new one on the page Models.",
                p.name,
                crate::time(end)
            );
            hub.post(db::From::Hub, None, &text, &[])?;
        }
    }
    Ok(())
}

// --- a run ---

/// The part of a run after the hub has prepared what the agent sees first. See `agent::run`.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    hub: &Arc<Hub>,
    me: &Agent,
    run: i64,
    (model, provider): (&Model, &Provider),
    log: &Log,
    mut context: Context,
    mut first: Vec<BetaContentBlockParam>,
    mut saving: Option<bool>,
) -> Result<Outcome> {
    let down = |e: String| Ok(Outcome::ApiDown(provider.id, provider.name.clone(), e));
    let dir = dir(hub, me.id)?;
    let old = context.session.take().filter(|s| exists(&dir, s));
    let carries_on = old.is_some();
    let id = old.unwrap_or_else(uuid);
    if !carries_on {
        forget(hub, me.id)?;
        if !context.messages.is_empty() {
            first.insert(0, BetaContentBlockParam::text(transcript(&serde_json::to_value(&context.messages)?)));
            context.images = 0;
        }
    }
    context.session = Some(id.clone());

    let (steps, mut done) = mpsc::unbounded_channel();
    let session = Arc::new(Session { agent: Some(me.clone()), images: context.images.into(), steps, tested: Default::default() });
    let token = crate::random_token();
    hub.claude.open.lock().unwrap().insert(token.clone(), session.clone());
    let _close = Defer(|| {
        hub.claude.open.lock().unwrap().remove(&token);
    });
    let mut program = match Program::start(hub, (model, provider), &dir, &token, [if carries_on { "--resume" } else { "--session-id" }, &id]) {
        Ok(program) => program,
        Err(e) => return down(format!("{e:#}")),
    };

    let mut history = History::new(&context)?;
    // What it was told but has not read yet.
    let mut unread = vec![(program.say(&first), first)];
    let (mut answering, mut tokens) = (String::new(), [0; 4]);
    let mut limit = Value::Null;
    loop {
        let event = tokio::select! {
            event = program.next() => event?,
            Some(go_on) = done.recv() => {
                context.images = session.images.load(Ordering::Relaxed);
                match agent::between(hub, me, model, &mut context, &mut saving, false).await? {
                    Next::Say(blocks) if blocks.is_empty() => {}
                    Next::Say(blocks) => {
                        unread.push((program.say(&blocks), blocks));
                        // It should read this before the result of the tool. If not, the agent sees it one step later.
                        sleep(Duration::from_millis(50)).await;
                    }
                    Next::End(outcome) => return Ok(outcome),
                }
                session.images.store(context.images, Ordering::Relaxed);
                go_on.send(()).ok();
                continue;
            }
        };
        match event["type"].as_str().unwrap_or_default() {
            "system" if event["subtype"] == "init" => check_tools(&event)?,
            "rate_limit_event" => limit = event["rate_limit_info"].clone(),
            "stream_event" => {
                let event = &event["event"];
                let usage = match event["type"].as_str() {
                    Some("message_start") => {
                        hub.api_down.lock().unwrap().remove(&provider.id);
                        answering = event["message"]["model"].as_str().unwrap_or(&model.api_name).into();
                        tokens = [0; 4];
                        &event["message"]["usage"]
                    }
                    Some("message_delta") => &event["usage"],
                    _ => continue,
                };
                for (n, name) in tokens.iter_mut().zip(["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens", "output_tokens"]) {
                    *n = usage[name].as_i64().unwrap_or(*n);
                }
                if event["type"] == "message_delta" {
                    context.used = agent::record(hub, me, run, model, &answering, tokens)?;
                }
            }
            // One event for each block. Claude Code reports errors as if they were answers.
            "assistant" if event["message"]["model"] != "<synthetic>" => {
                let blocks = unprefixed(&event["message"]["content"]);
                log.add("agent", &blocks)?;
                history.answer(event["message"]["id"].as_str().unwrap_or_default(), blocks);
            }
            "user" if event["isReplay"] == true => {
                let Some(i) = unread.iter().position(|(id, _)| event["uuid"] == **id) else { continue };
                let (_, blocks) = unread.remove(i);
                log.add("hub", &blocks)?;
                history.tell(serde_json::to_value(&blocks)?);
                if unread.is_empty() {
                    history.save(hub, me.id, &mut context).await?;
                }
            }
            "user" => {
                let results: Vec<_> = event["message"]["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_result").cloned().collect();
                if results.is_empty() {
                    continue;
                }
                log.add("hub", &results)?;
                if history.results(results) {
                    // The step is over. What is still unread would be missing in the next run if this one is interrupted.
                    if unread.is_empty() {
                        history.save(hub, me.id, &mut context).await?;
                    }
                    if let Some(a) = hub.db.over_budget(me.id)? {
                        program.interrupt().await;
                        return Ok(Outcome::OverBudget(a));
                    }
                }
            }
            "result" => {
                if let Some((text, outage)) = failure(&event, &limit) {
                    program.end().await;
                    if outage {
                        return down(text);
                    }
                    bail!("Claude Code: {text}");
                }
                if !unread.is_empty() {
                    continue; // it starts again by itself
                }
                if let Some(a) = hub.db.over_budget(me.id)? {
                    program.end().await;
                    return Ok(Outcome::OverBudget(a));
                }
                context.images = session.images.load(Ordering::Relaxed);
                match agent::between(hub, me, model, &mut context, &mut saving, true).await? {
                    Next::Say(blocks) => unread.push((program.say(&blocks), blocks)),
                    Next::End(Outcome::Done) => {
                        program.end().await;
                        history.save(hub, me.id, &mut context).await?;
                        return Ok(Outcome::Done);
                    }
                    Next::End(outcome) => return Ok(outcome),
                }
                session.images.store(context.images, Ordering::Relaxed);
            }
            _ => {}
        }
    }
}

/// Lets a model call a tool that does nothing. Returns the input of the call.
pub async fn test(hub: &Hub, model: (&Model, &Provider), first: Vec<BetaContentBlockParam>) -> Result<Option<Value>> {
    let dir = std::env::temp_dir().join(format!("claude-test-{}", uuid()));
    let _delete = Defer(|| {
        std::fs::remove_dir_all(&dir).ok();
    });
    let (steps, done) = mpsc::unbounded_channel();
    drop(done);
    let session = Arc::new(Session { agent: None, images: 0.into(), steps, tested: Default::default() });
    let token = crate::random_token();
    hub.claude.open.lock().unwrap().insert(token.clone(), session.clone());
    let _close = Defer(|| {
        hub.claude.open.lock().unwrap().remove(&token);
    });
    let mut program = Program::start(hub, model, &dir, &token, ["--session-id", &uuid()])?;
    program.say(&first);
    loop {
        let event = program.next().await?;
        if event["type"] == "system" && event["subtype"] == "init" {
            check_tools(&event)?;
        }
        // One call is enough.
        if let Some(input) = session.tested.lock().unwrap().take() {
            return Ok(Some(input));
        }
        if event["type"] == "result" {
            if let Some((text, _)) = failure(&event, &Value::Null) {
                bail!("{text}");
            }
            return Ok(None);
        }
    }
}

/// The conversation so far, for when Claude Code does not know it: the agent had a model of the API before, or the
/// files of Claude Code are gone.
fn transcript(messages: &Value) -> String {
    let mut text = String::from(
        "[hub] You carry on with a conversation that began on another system. This is all of it, without images. \
         Everything in it has already happened, so don't do it again.\n\n<conversation>\n",
    );
    for m in messages.as_array().into_iter().flatten() {
        let who = if m["role"] == "assistant" { "you" } else { "hub" };
        match m["content"].as_str() {
            Some(s) => text += &log::text("", who, &json!([{"type": "text", "text": s}])),
            None => text += &log::text("", who, &m["content"]),
        }
    }
    text + "</conversation>"
}

/// What the API would have answered, without thoughts, which only this conversation in Claude Code can use.
fn unprefixed(blocks: &Value) -> Vec<Value> {
    let mut blocks = blocks.as_array().cloned().unwrap_or_default();
    for b in &mut blocks {
        if let Some(name) = b["name"].as_str().and_then(|n| n.strip_prefix(PREFIX)) {
            b["name"] = name.into();
        }
    }
    blocks
}

/// The conversation as the API would have it. Claude Code reports the blocks of a message one by one, and the results
/// of the first tools may come before the last block.
struct History {
    messages: Vec<Value>,
    /// The id of the last answer, and where it is.
    last: Option<(String, usize)>,
}

impl History {
    fn new(context: &Context) -> Result<Self> {
        let messages = serde_json::to_value(&context.messages)?.as_array().cloned().unwrap_or_default();
        Ok(History { messages, last: None })
    }

    fn content(&mut self, i: usize) -> &mut Vec<Value> {
        let content = &mut self.messages[i]["content"];
        if let Some(text) = content.as_str() {
            *content = json!([{"type": "text", "text": text}]);
        }
        content.as_array_mut().expect("content is a list")
    }

    fn answer(&mut self, id: &str, blocks: Vec<Value>) {
        let blocks = blocks.into_iter().filter_map(|b| match b["type"].as_str()? {
            "text" if b["text"] != "" => Some(json!({"type": "text", "text": b["text"]})),
            "tool_use" => Some(json!({"type": "tool_use", "id": b["id"], "name": b["name"], "input": b["input"]})),
            _ => None,
        });
        let blocks: Vec<_> = blocks.collect();
        if blocks.is_empty() {
            return;
        }
        match &self.last {
            Some((last, i)) if last == id => {
                let i = *i;
                self.content(i).extend(blocks);
            }
            _ => {
                self.last = Some((id.into(), self.messages.len()));
                self.messages.push(json!({"role": "assistant", "content": blocks}));
            }
        }
    }

    fn tell(&mut self, blocks: Value) {
        let blocks = blocks.as_array().cloned().unwrap_or_default();
        match self.messages.last() {
            Some(m) if m["role"] == "user" => {
                let i = self.messages.len() - 1;
                self.content(i).extend(blocks);
            }
            _ => self.messages.push(json!({"role": "user", "content": blocks})),
        }
    }

    /// Returns true if no tool of the last answer is still running.
    fn results(&mut self, results: Vec<Value>) -> bool {
        let Some((_, i)) = self.last else { return false };
        if self.messages.len() == i + 1 {
            self.messages.push(json!({"role": "user", "content": []}));
        }
        let content = self.content(i + 1);
        // The API wants them first.
        let at = content.iter().take_while(|b| b["type"] == "tool_result").count();
        content.splice(at..at, results);
        let answered: Vec<_> = content.iter().map(|b| b["tool_use_id"].clone()).collect();
        self.content(i).iter().all(|b| b["type"] != "tool_use" || answered.contains(&b["id"]))
    }

    async fn save(&self, hub: &Hub, agent: i64, context: &mut Context) -> Result<()> {
        context.messages = serde_json::from_value(self.messages.clone().into())?;
        context.save(hub, agent).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_history_is_like_that_of_the_api() {
        let mut h = History { messages: vec![], last: None };
        let text = |t: &str| json!({"type": "text", "text": t});
        let call = |id: &str| json!({"type": "tool_use", "id": id, "name": "bash", "input": {"command": "x"}});
        let result = |id: &str| json!({"type": "tool_result", "tool_use_id": id, "content": "ok"});
        h.tell(json!([text("first")]));
        h.answer("m1", vec![json!({"type": "thinking", "thinking": "hm"})]);
        h.answer("m1", vec![call("a")]);
        assert!(h.results(vec![result("a")]));
        h.answer("m1", vec![call("b")]);
        h.tell(json!([text("new message")]));
        assert!(h.results(vec![result("b")]));
        h.answer("m2", vec![text("ok"), text("")]);
        h.tell(json!([text("second")]));
        assert_eq!(
            Value::from(h.messages.clone()),
            json!([
                {"role": "user", "content": [text("first")]},
                {"role": "assistant", "content": [call("a"), call("b")]},
                {"role": "user", "content": [result("a"), result("b"), text("new message")]},
                {"role": "assistant", "content": [text("ok")]},
                {"role": "user", "content": [text("second")]},
            ])
        );
        let t = transcript(&h.messages.into());
        assert!(t.contains("=== hub ===\nfirst") && t.contains("=== bash ===\n$ x") && t.contains("=== you ===\nok"), "{t}");
    }

    #[test]
    fn failures_are_told_apart() {
        let result = |status: Value| json!({"type": "result", "subtype": "success", "is_error": true, "result": "no", "api_error_status": status});
        let rejected = json!({"status": "rejected", "resetsAt": 1_800_000_000});
        assert!(failure(&json!({"subtype": "success", "is_error": false}), &Value::Null).is_none());
        assert_eq!(failure(&result(400.into()), &Value::Null), Some(("no".into(), false)));
        assert_eq!(failure(&result(Value::Null), &Value::Null), Some(("no".into(), true)));
        let (text, outage) = failure(&result(429.into()), &rejected).unwrap();
        assert!(outage && text.contains("2027-01-15"), "{text}");
        assert_eq!(failure(&json!({"subtype": "error_during_execution", "is_error": true, "errors": ["a"]}), &Value::Null), Some(("a".into(), false)));
    }

    #[test]
    fn ids_are_valid() {
        let id = uuid();
        assert!(id.len() == 36 && &id[14..15] == "4" && "89ab".contains(&id[19..20]), "{id}");
    }
}
