//! The web UI's API, and the URLs of inboxes.

use crate::{
    Hub,
    db::{From, Message, today},
    docker, files, images,
    claude,
    models::{self, Model, Provider},
    notes, secrets, voice,
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

type Reply = Result<Json<Value>, Error>;
type S = State<Arc<Hub>>;

pub struct Error(StatusCode, String);

impl<E: Into<anyhow::Error>> std::convert::From<E> for Error {
    fn from(e: E) -> Self {
        Error(StatusCode::INTERNAL_SERVER_ERROR, format!("{:#}", e.into()))
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

pub fn router(hub: Arc<Hub>) -> Router {
    let file = |kind: &'static str, body: &'static str| {
        get(move || async move {
            let policy = "default-src 'self'; img-src 'self' data:; frame-ancestors 'none'";
            ([(header::CONTENT_TYPE, kind), (header::CONTENT_SECURITY_POLICY, policy)], body)
        })
    };
    let api = Router::new()
        .route("/messages", get(messages).post(post_message).layer(DefaultBodyLimit::max(70 << 20))) // with images
        .route("/images/{name}", get(image))
        .route("/uploads", post(upload))
        .route("/files/{id}/{name}", get(download))
        .route("/messages/{id}", get(message))
        .route("/messages/{id}/done", post(done))
        .route("/agents", get(agents))
        .route("/agents/{id}", get(agent))
        .route("/agents/{id}/stop", post(stop))
        .route("/agents/{id}/start", post(start))
        .route("/agents/{id}/limits", post(limits))
        .route("/agents/{id}/secrets", post(secret))
        .route("/agents/{id}/file", get(note))
        .route("/agents/{id}/model", post(agent_model))
        .route("/models", get(model_list).post(save_model))
        .route("/models/{id}/default", post(default_model))
        .route("/models/{id}/test", post(test_model))
        .route("/models/{id}/delete", post(delete_model))
        .route("/providers", post(save_provider))
        .route("/providers/{id}/delete", post(delete_provider))
        .route("/providers/{id}/models", get(available_models))
        .route("/runs/{id}", get(run))
        .route("/voice", post(save_voice))
        .route("/voice/delete", post(delete_voice))
        .route("/calls", get(calls).post(call_root))
        .route("/calls/{id}", get(transcript))
        .route("/calls/{id}/end", post(end_call))
        .route("/calls/{id}/video", post(share_video))
        .layer(middleware::from_fn_with_state(hub.clone(), auth))
        .route("/login", post(login));
    // Callable from any website, because the token in the URL is all that counts.
    let lines = Router::new()
        .route("/{token}", post(call_line).options(async || StatusCode::NO_CONTENT))
        .route("/{token}/{call}", delete(end_line_call).options(async || StatusCode::NO_CONTENT))
        .route("/{token}/{call}/video", put(line_video).delete(line_video).options(async || StatusCode::NO_CONTENT))
        .layer(middleware::map_response(async |mut r: Response| {
            let allow = [
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                (header::ACCESS_CONTROL_ALLOW_METHODS, "POST, PUT, DELETE"),
                (header::ACCESS_CONTROL_ALLOW_HEADERS, "content-type"),
                (header::ACCESS_CONTROL_EXPOSE_HEADERS, "location"),
            ];
            r.headers_mut().extend(allow.map(|(name, value)| (name, HeaderValue::from_static(value))));
            r
        }));
    Router::new()
        .route("/", file("text/html; charset=utf-8", include_str!("../ui/index.html")))
        .route("/app.js", file("text/javascript; charset=utf-8", include_str!("../ui/app.js")))
        .route("/style.css", file("text/css; charset=utf-8", include_str!("../ui/style.css")))
        .nest("/api", api)
        .nest("/voice", lines)
        .route("/inbox/{token}", post(inbox))
        .route("/hook/{token}", post(inbox)) // the old name
        .layer(DefaultBodyLimit::max(256 * 1024))
        .with_state(hub)
}

// --- login ---

/// The session cookie is derived from the password, so changing the password logs everyone out.
fn session(hub: &Hub) -> String {
    Sha256::digest(format!("agent-hub session {}", hub.cfg.password)).iter().map(|b| format!("{b:02x}")).collect()
}

/// Compares hashes, so that the time it takes says nothing about the secret.
fn same(a: &str, b: &str) -> bool {
    Sha256::digest(a) == Sha256::digest(b)
}

#[derive(Deserialize)]
struct Login {
    password: String,
}

/// Like all other POST requests of the UI, this needs a JSON body. Browsers don't let other
/// sites send that, which protects against cross-site requests.
async fn login(State(hub): S, Json(login): Json<Login>) -> Response {
    if !same(&login.password, &hub.cfg.password) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let secure = if hub.cfg.public_url.starts_with("https:") { "; Secure" } else { "" };
    let cookie = format!("session={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000{secure}", session(&hub));
    ([(header::SET_COOKIE, cookie)], Json(json!({}))).into_response()
}

async fn auth(State(hub): S, headers: HeaderMap, request: Request, next: Next) -> Response {
    let cookies = headers.get(header::COOKIE).and_then(|c| c.to_str().ok()).unwrap_or("");
    let expected = session(&hub);
    if cookies.split("; ").filter_map(|c| c.strip_prefix("session=")).any(|c| same(c, &expected)) {
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

// --- messages with the human ---

#[derive(Deserialize)]
struct Page {
    /// Only unfinished messages.
    #[serde(default)]
    open: bool,
}

async fn messages(State(hub): S, Query(page): Query<Page>) -> Reply {
    // Nothing that is open may be missing, or the human would never hear of it.
    let found = hub.db.human_messages(if page.open { 1000 } else { 100 }, page.open)?;
    Ok(Json(json!(found.iter().map(|m| with_about(&hub, m)).collect::<Result<Vec<_>, _>>()?)))
}

/// With the beginning of what it refers to, because the human does not see the conversation.
fn with_about(hub: &Hub, m: &Message) -> anyhow::Result<Value> {
    let mut about = vec![];
    for &r in &m.refs {
        // Root may also refer to messages of its children, which would not mean anything to the human.
        if let Some(x) = hub.db.message(r)?.filter(|x| x.is_to_human() || x.via.as_deref().is_some_and(|v| v.starts_with("human"))) {
            about.push(json!({"id": r, "mine": !x.is_to_human(), "text": x.body.chars().take(300).collect::<String>()}));
        }
    }
    let mut v = json!(m);
    v["about"] = about.into();
    Ok(v)
}

/// Any message, also between agents.
async fn message(State(hub): S, Path(id): Path<i64>) -> Reply {
    let found = hub.db.message(id)?.ok_or_else(|| Error(StatusCode::NOT_FOUND, format!("there is no message #{id}")))?;
    Ok(Json(with_about(&hub, &found)?))
}

#[derive(Deserialize)]
struct NewMessage {
    body: String,
    #[serde(default)]
    refs: Vec<i64>,
    /// Files in base64.
    #[serde(default)]
    images: Vec<String>,
    /// From `upload`.
    #[serde(default)]
    files: Vec<files::Shared>,
}

/// One file, or a folder as a tar file, for a message that is sent later.
async fn upload(State(hub): S, body: Body) -> Reply {
    let (id, size) = files::upload(&hub, body.into_data_stream()).await.map_err(bad)?;
    Ok(Json(json!({"id": id, "size": size})))
}

/// The name in the URL is only there for the browser, which saves the file under it. It never shows the file,
/// because a page by an agent could then act as the human.
async fn download(State(hub): S, Path((id, _)): Path<(String, String)>) -> Result<Response, Error> {
    let (file, size) = files::open(&hub, &id).await.map_err(|e| Error(StatusCode::NOT_FOUND, e.to_string()))?;
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream".to_string()),
        (header::CONTENT_DISPOSITION, "attachment".into()),
        (header::CONTENT_LENGTH, size.to_string()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        (header::CACHE_CONTROL, "private, no-store".into()),
    ];
    Ok((headers, files::stream(file)).into_response())
}

async fn post_message(State(hub): S, Json(m): Json<NewMessage>) -> Reply {
    if m.body.trim().is_empty() && m.images.is_empty() && m.files.is_empty() {
        return Err(Error(StatusCode::BAD_REQUEST, "the message is empty".into()));
    }
    let root = hub.db.root()?.ok_or_else(|| anyhow::anyhow!("no root agent"))?;
    let pictures = m.images.iter().map(|i| BASE64_STANDARD.decode(i)).collect::<Result<_, _>>()?;
    let images = images::store(&hub, Some(root.id), pictures).await.map_err(bad)?;
    let files = files::uploaded(&hub, m.files).await.map_err(bad)?;
    files::deliver(&hub, Some(root.id), &files).await?;
    let id = hub.post_with(From::Human, Some(root.id), &m.body, &m.refs, &images, &files, None)?;
    // Answering a message finishes it.
    for r in m.refs {
        hub.db.finish(None, r)?;
    }
    Ok(Json(json!({"id": id})))
}

async fn image(State(hub): S, Path(name): Path<String>) -> Result<Response, Error> {
    let (kind, bytes) = images::stored(&hub, &name).await.map_err(|e| Error(StatusCode::NOT_FOUND, e.to_string()))?;
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CACHE_CONTROL, "private, max-age=31536000, immutable"),
    ];
    Ok((headers, bytes).into_response())
}

async fn done(State(hub): S, Path(id): Path<i64>, Json(_): Json<Value>) -> Reply {
    let open = hub.db.message(id)?.filter(|m| m.is_to_human() && m.handled_at.is_none());
    hub.db.finish(None, id)?;
    // Root may be waiting for the answer. News can go without a word.
    if let (Some(Message { question: Some(_), body, .. }), Some(root)) = (open, hub.db.root()?) {
        let start: String = body.chars().take(1500).collect();
        let text = format!("The human dropped your question #{id} without an answer. Don't ask again unless something changed. It was: {start}");
        hub.post(From::Hub, Some(root.id), &text, &[id])?;
    }
    Ok(Json(json!({})))
}

// --- agents ---

async fn agents(State(hub): S) -> Reply {
    let mut list = vec![];
    for a in hub.db.agents()? {
        let mut v = json!(a);
        v["running"] = hub.is_running(a.id).into();
        v["open"] = hub.db.open_count(a.id)?.into();
        v["memory"] = hub.memory_limit(&a).into();
        v["disk"] = hub.disk_used(a.id).into();
        v["model"] = models::of(&hub, &a)?.map(|(m, _)| m.name).into();
        v["spent"] = hub.db.spent_today(a.id)?.into();
        list.push(v);
    }
    Ok(Json(json!(list)))
}

async fn agent(State(hub): S, Path(id): Path<i64>) -> Reply {
    Ok(Json(json!({
        "agent": hub.db.agent(id)?,
        "path": hub.db.path(id)?.join("/"),
        "messages": hub.db.agent_messages(id)?,
        "inboxes": hub.db.inboxes(id)?,
        "voice_lines": hub.db.lines(id)?,
        "voice_calls": hub.db.voice_calls(id)?,
        "tasks": hub.db.tasks(Some(id))?,
        "model": models::of(&hub, &hub.db.agent(id)?)?.map(|(m, _)| m.name),
        "secrets": secrets::get(&hub, id)?.into_keys().collect::<Vec<_>>(), // never the values
        "notes": notes::list(&hub, id)?,
        "memory": notes::read(&hub, id, "MEMORY.md").ok(),
        "memory_shown": notes::MEMORY_SHOWN,
        "runs": hub.db.runs(id)?,
        "day": today(),
    })))
}

#[derive(Deserialize)]
struct File {
    path: String,
}

async fn note(State(hub): S, Path(id): Path<i64>, Query(f): Query<File>) -> Reply {
    Ok(Json(json!({"path": hub.db.path(id)?.join("/"), "text": notes::read(&hub, id, &f.path).map_err(bad)?})))
}

async fn run(State(hub): S, Path(id): Path<i64>) -> Reply {
    // A run that ended before it started, for example without budget, has no log.
    let log = std::fs::read(docker::log_file(&hub, id)?).unwrap_or_default();
    let (agent, _) = hub.db.run(id)?;
    Ok(Json(json!({"agent": agent, "path": hub.db.path(agent)?.join("/"), "log": String::from_utf8_lossy(&log)})))
}

async fn stop(State(hub): S, Path(id): Path<i64>, Json(_): Json<Value>) -> Reply {
    hub.db.stop(id)?;
    hub.abort(id);
    crate::task::kill_all(&hub, id).await?;
    Ok(Json(json!({})))
}

async fn start(State(hub): S, Path(id): Path<i64>, Json(_): Json<Value>) -> Reply {
    hub.db.activate(id)?;
    hub.wake.notify_one();
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Limits {
    budget: Option<f64>,
    disk: Option<f64>,
    memory: Option<f64>,
}

async fn limits(State(hub): S, Path(id): Path<i64>, Json(l): Json<Limits>) -> Reply {
    if l.budget.into_iter().chain(l.disk).any(|x| x <= 0.0) {
        return Err(Error(StatusCode::BAD_REQUEST, "limits must be positive".into()));
    }
    if let Some(gb) = l.memory {
        docker::set_memory(&hub, id, Some(gb)).await.map_err(bad)?;
    }
    if let Some(gb) = l.disk {
        hub.db.set_disk_limit(id, gb)?;
    }
    if let Some(budget) = l.budget {
        hub.db.set_budget(id, budget)?;
        hub.wake.notify_one();
    }
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Secret {
    name: String,
    /// Without one, the secret is deleted.
    value: Option<String>,
}

async fn secret(State(hub): S, Path(id): Path<i64>, Json(s): Json<Secret>) -> Reply {
    let agent = hub.db.agent(id)?;
    let result = secrets::set(&hub, &agent, &s.name, s.value.as_deref()).await;
    result.map_err(|e| Error(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    let what = if s.value.is_some() { "stored a secret for you in" } else { "deleted your secret" };
    hub.post(From::Hub, Some(id), &format!("The human {what} ~/secrets/{}.", s.name), &[])?;
    Ok(Json(json!({})))
}

// --- models ---

fn bad(e: anyhow::Error) -> Error {
    Error(StatusCode::BAD_REQUEST, format!("{e:#}"))
}

async fn model_list(State(hub): S) -> Reply {
    let usage = hub.db.model_usage()?.into_iter().map(|(id, calls, cost, cached)| {
        (id.to_string(), json!({"calls": calls, "cost": cost, "cached": cached}))
    });
    Ok(Json(json!({
        "providers": hub.db.providers()?, // without their keys
        "models": hub.db.models()?,
        "token_seconds": claude::TOKEN_SECONDS,
        "usage": usage.collect::<serde_json::Map<_, _>>(),
        "voice": hub.db.voice()?, // without its key
        "voices": voice::VOICES,
        "voice_cost": hub.db.voice_cost()?,
        "known": models::KNOWN.map(|(name, .., limit)| json!({"name": name, "price": models::list_price(name), "context_limit": limit})),
    })))
}

async fn save_provider(State(hub): S, Json(mut p): Json<Provider>) -> Reply {
    p.key = p.key.split_whitespace().collect(); // a terminal may have wrapped it
    p.url = p.url.trim().trim_end_matches('/').trim_end_matches("/messages").trim_end_matches("/v1").into();
    p.check().map_err(bad)?;
    if p.id == 0 && p.key.is_empty() {
        return Err(Error(StatusCode::BAD_REQUEST, "the API key or token is missing".into()));
    }
    let id = hub.db.save_provider(&p).map_err(bad)?;
    hub.wake.notify_one();
    Ok(Json(json!({"id": id})))
}

async fn delete_provider(State(hub): S, Path(id): Path<i64>, Json(_): Json<Value>) -> Reply {
    hub.db.delete_provider(id).map_err(bad)?;
    Ok(Json(json!({})))
}

async fn available_models(State(hub): S, Path(id): Path<i64>) -> Reply {
    Ok(Json(json!(models::available(&hub, id).await.map_err(bad)?)))
}

async fn save_model(State(hub): S, Json(m): Json<Model>) -> Reply {
    m.check().map_err(bad)?;
    let id = hub.db.save_model(&m).map_err(bad)?;
    hub.wake.notify_one();
    Ok(Json(json!({"id": id})))
}

async fn default_model(State(hub): S, Path(id): Path<i64>, Json(_): Json<Value>) -> Reply {
    hub.db.set_default_model(id).map_err(bad)?;
    hub.wake.notify_one();
    Ok(Json(json!({})))
}

async fn delete_model(State(hub): S, Path(id): Path<i64>, Json(_): Json<Value>) -> Reply {
    hub.db.delete_model(id).map_err(bad)?;
    Ok(Json(json!({})))
}

async fn test_model(State(hub): S, Path(id): Path<i64>, Json(_): Json<Value>) -> Reply {
    Ok(Json(json!({"result": models::test(&hub, id).await.map_err(bad)?})))
}

#[derive(Deserialize)]
struct AgentModel {
    /// None: the default one.
    model_id: Option<i64>,
}

async fn agent_model(State(hub): S, Path(id): Path<i64>, Json(m): Json<AgentModel>) -> Reply {
    if let Some(model) = m.model_id {
        hub.db.model(model).map_err(bad)?;
    }
    hub.db.set_model(id, m.model_id)?;
    hub.wake.notify_one();
    Ok(Json(json!({})))
}

// --- inboxes ---

async fn inbox(State(hub): S, Path(token): Path<String>, body: Bytes) -> Reply {
    let Some(inbox) = hub.db.inbox(&token)? else {
        return Err(Error(StatusCode::NOT_FOUND, "no such inbox".into()));
    };
    let text = String::from_utf8_lossy(&body);
    let text = if text.trim().is_empty() { "(empty)" } else { &text };
    match hub.post_to_inbox(&inbox, None, text, &[]) {
        Ok(id) => Ok(Json(json!({"id": id}))),
        Err(e) => Err(Error(StatusCode::TOO_MANY_REQUESTS, format!("{e:#}"))),
    }
}

// --- voice ---

async fn save_voice(State(hub): S, Json(mut s): Json<voice::Settings>) -> Reply {
    s.key = s.key.trim().into();
    s.url = s.url.trim().trim_end_matches('/').trim_end_matches("/v1").into();
    s.check().map_err(bad)?;
    if s.key.is_empty() && hub.db.voice()?.is_none() {
        return Err(Error(StatusCode::BAD_REQUEST, "the API key is missing".into()));
    }
    hub.db.save_voice(&s)?;
    Ok(Json(json!({})))
}

async fn delete_voice(State(hub): S, Json(_): Json<Value>) -> Reply {
    hub.db.delete_voice()?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Offer {
    sdp: String,
}

/// The human's calls with root.
async fn calls(State(hub): S) -> Reply {
    Ok(Json(json!(hub.db.human_calls()?)))
}

async fn transcript(State(hub): S, Path(id): Path<i64>) -> Reply {
    let Some(call) = hub.db.human_calls()?.into_iter().find(|c| c.id == id) else {
        return Err(Error(StatusCode::NOT_FOUND, "no such call".into()));
    };
    Ok(Json(json!({"text": voice::transcript(&hub, &call)?})))
}

/// The human calls root.
async fn call_root(State(hub): S, Json(offer): Json<Offer>) -> Reply {
    let (id, sdp) = voice::start(&hub, None, &offer.sdp).await.map_err(bad)?;
    Ok(Json(json!({"id": id, "sdp": sdp})))
}

async fn end_call(State(hub): S, Path(id): Path<i64>, Json(_): Json<Value>) -> Reply {
    voice::hang_up(&hub, id);
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Video {
    on: bool,
}

async fn share_video(State(hub): S, Path(id): Path<i64>, Json(v): Json<Video>) -> Reply {
    voice::share(&hub, id, v.on).map_err(bad)?;
    Ok(Json(json!({})))
}

/// Works like WHIP, which some WebRTC programs know: an SDP offer in, an answer out, and a URL for hanging up.
async fn call_line(State(hub): S, Path(token): Path<String>, offer: String) -> Result<Response, Error> {
    let Some(line) = hub.db.line(&token)? else {
        return Err(Error(StatusCode::NOT_FOUND, "no such voice line".into()));
    };
    match voice::start(&hub, Some(line), &offer).await {
        Ok((id, answer)) => {
            let headers = [(header::CONTENT_TYPE, "application/sdp".into()), (header::LOCATION, format!("/voice/{token}/{id}"))];
            Ok((StatusCode::CREATED, headers, answer).into_response())
        }
        Err(e) => {
            eprintln!("a call on a voice line failed: {e:#}");
            // Without details, because the caller may be a stranger.
            Err(Error(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))
        }
    }
}

/// Whoever has the URL of a line only controls the calls on it.
fn is_on_line(hub: &Hub, token: &str, id: i64) -> anyhow::Result<bool> {
    let Some(line) = hub.db.line(token)? else { return Ok(false) };
    Ok(hub.db.voice_calls(line.agent_id)?.iter().any(|c| c.id == id && c.line.as_deref() == Some(&line.name)))
}

/// PUT when the caller starts to share video, DELETE when they stop.
async fn line_video(State(hub): S, method: Method, Path((token, id)): Path<(String, i64)>) -> Reply {
    if !is_on_line(&hub, &token, id)? {
        return Err(Error(StatusCode::NOT_FOUND, "no such call".into()));
    }
    voice::share(&hub, id, method == Method::PUT).map_err(bad)?;
    Ok(Json(json!({})))
}

async fn end_line_call(State(hub): S, Path((token, id)): Path<(String, i64)>) -> Reply {
    if !is_on_line(&hub, &token, id)? || !voice::hang_up(&hub, id) {
        return Err(Error(StatusCode::NOT_FOUND, "no such call".into()));
    }
    Ok(Json(json!({})))
}
