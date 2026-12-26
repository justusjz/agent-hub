//! The web UI's API, and the URLs of inboxes.

use crate::{
    Hub,
    db::{From, today},
    docker, secrets,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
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
            let policy = "default-src 'self'; img-src data:; frame-ancestors 'none'";
            ([(header::CONTENT_TYPE, kind), (header::CONTENT_SECURITY_POLICY, policy)], body)
        })
    };
    let api = Router::new()
        .route("/messages", get(messages).post(post_message))
        .route("/messages/{id}/done", post(done))
        .route("/agents", get(agents))
        .route("/agents/{id}", get(agent))
        .route("/agents/{id}/stop", post(stop))
        .route("/agents/{id}/start", post(start))
        .route("/agents/{id}/limits", post(limits))
        .route("/agents/{id}/secrets", post(secret))
        .route("/runs/{id}", get(run))
        .layer(middleware::from_fn_with_state(hub.clone(), auth))
        .route("/login", post(login));
    Router::new()
        .route("/", file("text/html; charset=utf-8", include_str!("../ui/index.html")))
        .route("/app.js", file("text/javascript; charset=utf-8", include_str!("../ui/app.js")))
        .route("/style.css", file("text/css; charset=utf-8", include_str!("../ui/style.css")))
        .nest("/api", api)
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
    before: Option<i64>,
}

async fn messages(State(hub): S, Query(page): Query<Page>) -> Reply {
    Ok(Json(json!(hub.db.human_messages(page.before.unwrap_or(i64::MAX), 100)?)))
}

#[derive(Deserialize)]
struct NewMessage {
    body: String,
    #[serde(default)]
    refs: Vec<i64>,
}

async fn post_message(State(hub): S, Json(m): Json<NewMessage>) -> Reply {
    if m.body.trim().is_empty() {
        return Err(Error(StatusCode::BAD_REQUEST, "the message is empty".into()));
    }
    let root = hub.db.root()?.ok_or_else(|| anyhow::anyhow!("no root agent"))?;
    let id = hub.post(From::Human, Some(root.id), &m.body, &m.refs)?;
    // Answering a message finishes it.
    for r in m.refs {
        hub.db.finish(None, r)?;
    }
    Ok(Json(json!({"id": id})))
}

async fn done(State(hub): S, Path(id): Path<i64>, Json(_): Json<Value>) -> Reply {
    hub.db.finish(None, id)?;
    Ok(Json(json!({})))
}

// --- agents ---

async fn agents(State(hub): S) -> Reply {
    let mut list = vec![];
    for a in hub.db.agents()? {
        let mut v = json!(a);
        v["running"] = hub.is_running(a.id).into();
        v["open"] = hub.db.open_count(a.id)?.into();
        v["disk"] = hub.disk_used(a.id).into();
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
        "tasks": hub.db.tasks(Some(id))?,
        "secrets": secrets::get(&hub, id)?.into_keys().collect::<Vec<_>>(), // never the values
        "runs": hub.db.runs(id)?,
        "day": today(),
    })))
}

async fn run(State(hub): S, Path(id): Path<i64>) -> Reply {
    // A run that ended before it started, for example without budget, has no log.
    let log = std::fs::read(docker::log_file(&hub, id)?).unwrap_or_default();
    Ok(Json(json!({"log": String::from_utf8_lossy(&log)})))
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
}

async fn limits(State(hub): S, Path(id): Path<i64>, Json(l): Json<Limits>) -> Reply {
    if l.budget.into_iter().chain(l.disk).any(|x| x <= 0.0) {
        return Err(Error(StatusCode::BAD_REQUEST, "limits must be positive".into()));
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
