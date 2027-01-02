//! agent-hub: a tree of agents, the messages between them, and one container each.

mod agent;
mod claude;
mod config;
mod db;
mod disk;
mod docker;
mod log;
mod files;
mod images;
mod memory;
mod models;
mod notes;
mod secrets;
mod task;
mod tools;
mod voice;
mod web;

use agent::Outcome;
use anyhow::Result;
use config::Config;
use db::{Agent, Db, From, Inbox, Message, Question, now, today};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::Notify,
    task::AbortHandle,
    time::{Instant, sleep, timeout_at},
};

const ROOT_BRIEF: &str = "You are the human's assistant and the head of all other agents. Understand what the human \
    wants, get it done, mostly by delegating to children, and keep the human informed about what matters.";

/// Nobody can fill an agent's inboxes with more unread messages than this.
const MAX_UNREAD: i64 = 100;

/// Bytes of MEMORY.md from which on the agent dreams sooner.
const LONG_MEMORY: usize = 20_000;

/// A run that fails this many times in a row stops the agent.
const MAX_FAILURES: i64 = 3;

pub struct Hub {
    cfg: Config,
    db: Db,
    http: reqwest::Client,
    /// Something changed that may allow an agent to run or a message to be sent.
    wake: Notify,
    outbox: Notify,
    /// An agent got a message.
    posted: Notify,
    /// Agents that wait in the middle of a run.
    waiting: AtomicUsize,
    running: Mutex<HashMap<i64, AbortHandle>>,
    /// Bytes used by each agent when last measured.
    disk: Mutex<HashMap<i64, u64>>,
    docker_lock: tokio::sync::Mutex<()>,
    /// Voice calls in progress, by number.
    calls: Mutex<HashMap<i64, voice::Call>>,
    /// Ids of providers that don't work at the moment. 0: no model is enabled.
    api_down: Mutex<HashSet<i64>>,
    claude: claude::Sessions,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = Config::from_env()?;
    std::fs::create_dir_all(cfg.data_dir.join("agents"))?;
    let db = Db::open(&cfg.data_dir.join("hub.db"))?;
    db.recover()?;
    if db.root()?.is_none() {
        db.create_agent(None, "root", ROOT_BRIEF, cfg.root_budget, cfg.agent_disk)?;
    }
    let hub = Arc::new(Hub {
        db,
        http: reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?,
        wake: Notify::new(),
        outbox: Notify::new(),
        posted: Notify::new(),
        waiting: 0.into(),
        running: Default::default(),
        disk: Default::default(),
        docker_lock: Default::default(),
        calls: Default::default(),
        api_down: Default::default(),
        claude: Default::default(),
        cfg,
    });
    models::import(&hub)?;
    claude::serve(hub.clone()).await?;
    if let Err(e) = docker::update(&hub).await {
        eprintln!("updating the agent image: {e:#}");
    }
    // Agents may have services and cron jobs, so all containers run even if no agent is awake.
    for a in hub.db.agents()? {
        if let Err(e) = docker::ensure(&hub, &a).await {
            eprintln!("container of agent {}: {e:#}", a.id);
        }
        // The default may have changed.
        if let Err(e) = docker::set_memory(&hub, a.id, None).await {
            eprintln!("RAM limit of agent {}: {e:#}", a.id);
        }
    }
    for t in hub.db.tasks(None)? {
        tokio::spawn(task::watch(hub.clone(), t));
    }
    files::clear_pending(&hub)?;
    tokio::spawn(voice::end_old(hub.clone(), hub.db.open_voice_calls()?));
    tokio::spawn(hub.clone().schedule());
    tokio::spawn(hub.clone().send_outbox());
    tokio::spawn(hub.clone().hourly());
    tokio::spawn(disk::watch(hub.clone()));

    let listener = tokio::net::TcpListener::bind(&hub.cfg.listen).await?;
    eprintln!("listening on {}", hub.cfg.listen);
    axum::serve(listener, web::router(hub)).await?;
    Ok(())
}

impl Hub {
    /// The only way to wake an agent.
    fn post(&self, from: From, to: Option<i64>, body: &str, refs: &[i64]) -> Result<i64> {
        self.post_with(from, to, body, refs, &[], &[], &[], None)
    }

    /// With images, files and secrets that `images::store`, `files::deliver` and `secrets::deliver` prepared for this recipient.
    #[allow(clippy::too_many_arguments)]
    fn post_with(
        &self,
        from: From,
        to: Option<i64>,
        body: &str,
        refs: &[i64],
        images: &[String],
        files: &[files::Shared],
        secrets: &[secrets::Sent],
        question: Option<&Question>,
    ) -> Result<i64> {
        // Its parent (or the human) can start a stopped agent, an inbox cannot.
        let from_above = match (&from, to) {
            (From::Human | From::HumanCall(_), _) => true,
            (From::Agent(id), Some(to)) => self.db.agent(to)?.parent_id == Some(*id),
            _ => false,
        };
        if to.is_none() {
            voice::announce(self, &from, &db::with_options(body, question), images.len() + files.len());
        }
        let id = self.db.post(from, to, body, refs, images, files, secrets, question)?;
        match to {
            Some(to) => {
                if from_above {
                    self.db.activate(to)?;
                }
                self.posted.notify_waiters();
                self.wake.notify_one();
            }
            None => self.outbox.notify_one(),
        }
        Ok(id)
    }

    /// Returns false if there was none in time.
    async fn wait_for_message(&self, agent: i64, secs: u64) -> Result<bool> {
        // An agent that waits must not keep others from running.
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let _back = Defer(|| {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
        });
        self.wake.notify_one();
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let mut posted = std::pin::pin!(self.posted.notified());
            posted.as_mut().enable(); // from here on, no message is missed
            if self.db.undelivered(agent)? > 0 {
                return Ok(true);
            }
            if timeout_at(end, posted).await.is_err() {
                return Ok(false);
            }
        }
    }

    fn post_to_inbox(&self, inbox: &Inbox, sender: Option<i64>, body: &str, refs: &[i64]) -> Result<i64> {
        anyhow::ensure!(self.db.undelivered(inbox.agent_id)? < MAX_UNREAD, "the owner has too many unread messages");
        self.post(From::Inbox { name: inbox.name.clone(), sender }, Some(inbox.agent_id), body, refs)
    }

    /// Starts a run for every agent that has something to do.
    async fn schedule(self: Arc<Self>) {
        loop {
            match self.db.runnable() {
                Ok(agents) => {
                    for a in agents {
                        let running = self.running.lock().unwrap().len().saturating_sub(self.waiting.load(Ordering::Relaxed));
                        // The root agent never waits, so that the human gets an answer.
                        let may_run = !self.is_running(a.id) && (a.parent_id.is_none() || running < self.cfg.max_runs);
                        if may_run && let Err(e) = self.clone().start(a) {
                            eprintln!("starting a run: {e:#}");
                        }
                    }
                }
                Err(e) => eprintln!("scheduler: {e:#}"),
            }
            tokio::select! { _ = self.wake.notified() => {}, _ = sleep(Duration::from_secs(5)) => {} }
        }
    }

    fn start(self: Arc<Self>, a: Agent) -> Result<()> {
        let run = self.db.begin_run(a.id)?;
        let task = tokio::spawn(agent::run(self.clone(), a.clone(), run));
        self.running.lock().unwrap().insert(a.id, task.abort_handle());
        tokio::spawn(async move {
            let result = match task.await {
                Ok(result) => Some(result),
                Err(e) if e.is_cancelled() => None,
                Err(e) => Some(Err(anyhow::anyhow!("the hub crashed: {e}"))),
            };
            if let Err(e) = self.finish(&a, run, result).await {
                eprintln!("ending run {run}: {e:#}");
            }
            self.running.lock().unwrap().remove(&a.id);
            self.wake.notify_one();
        });
        Ok(())
    }

    /// Decides what happens after a run. `None` means it was aborted.
    async fn finish(&self, a: &Agent, run: i64, result: Option<Result<Outcome>>) -> Result<()> {
        let Some(result) = result else {
            return self.db.end_run(run, "stopped");
        };
        let path = self.db.path(a.id)?.join("/");
        match result {
            Ok(ref outcome @ (Outcome::Done | Outcome::TookNotes)) => {
                let done = matches!(outcome, Outcome::Done);
                self.db.end_run(run, if done { "done" } else { "took notes, and starts fresh next time" })?;
                // Before its context is deleted, the agent is asked to take notes.
                self.db.set_quiet_at(a.id, done.then(|| now() + self.cfg.context_seconds))?;
                self.db.reset_failures(a.id)?;
                self.db.finish_task_messages(a.id)?;
                self.api_down.lock().unwrap().remove(&0);
            }
            Ok(Outcome::ContextFull) => {
                self.db.end_run(run, "context full, continuing in a new run")?;
                self.db.retry(a.id, now(), 0)?;
            }
            Ok(Outcome::OverBudget(who)) => {
                self.db.end_run(run, "daily budget used up")?;
                self.db.retry(a.id, today() + 86400, a.failures)?;
                if self.db.claim_budget_notice(who.id)? {
                    let how = if who.parent_id.is_some() { "with configure_agent" } else { "in the web UI" };
                    let text = format!(
                        "{:?} has used up its daily budget of ${:.2}. It and its children pause until 00:00 UTC, unless \
                         you raise the budget {how}.",
                        self.db.path(who.id)?.join("/"),
                        who.budget
                    );
                    self.post(From::Hub, who.parent_id, &text, &[])?;
                }
            }
            Ok(Outcome::ApiDown(id, name, e)) => {
                self.db.end_run(run, &format!("{name} is not available: {e}"))?;
                self.db.retry(a.id, now() + 300, a.failures)?;
                let text = format!("The model provider {name} does not work: {e}\nAgents that use it keep trying every 5 minutes.");
                self.report_outage(id, &text)?;
            }
            Ok(Outcome::NoModel) => {
                self.db.end_run(run, "no model is set up")?;
                self.db.retry(a.id, now() + 300, a.failures)?;
                self.report_outage(0, "No model is set up. Add one in the web UI, on the page Models.")?;
            }
            Err(e) => {
                self.db.end_run(run, &format!("failed: {e:#}"))?;
                let failures = a.failures + 1;
                self.db.retry(a.id, now() + self.cfg.retry_seconds * failures * failures, failures)?;
                if failures >= MAX_FAILURES - 1 {
                    // Something in its context may be the reason, and then it could not take notes either. The last try is without.
                    memory::forget(self, a.id)?;
                }
                if failures >= MAX_FAILURES {
                    self.db.stop(a.id)?;
                    let text = format!(
                        "I stopped {path:?} after {failures} failed runs in a row. The last error: {e:#}\n\
                         Post it a message to start it again."
                    );
                    self.post(From::Hub, a.parent_id, &text, &[])?;
                }
            }
        }
        let notes = self.commit(a).await;
        if self.db.last_run(a.id)?.is_some_and(|(outcome, _)| outcome == "done") {
            self.maybe_dream(a, run, notes)?;
        }
        Ok(())
    }

    /// GB of RAM.
    pub fn memory_limit(&self, agent: &db::Agent) -> f64 {
        agent.memory_limit.unwrap_or(self.cfg.agent_memory)
    }

    /// Tells the human once.
    fn report_outage(&self, provider: i64, text: &str) -> Result<()> {
        if self.api_down.lock().unwrap().insert(provider) {
            self.post(From::Hub, None, text, &[])?;
        }
        Ok(())
    }

    /// Now and then, an idle agent dreams: a run just for putting its memory in order.
    fn maybe_dream(&self, a: &Agent, run: i64, memory: usize) -> Result<()> {
        let (last, runs) = self.db.since_dream(a.id)?;
        let every = self.cfg.dream_runs;
        // With a long memory it dreams sooner, but not again right after a dream.
        let due = runs >= every || (memory > LONG_MEMORY && runs >= (every + 3) / 4);
        if every == 0 || !due || self.db.undelivered(a.id)? > 0 {
            return Ok(());
        }
        let since = if last == 0 { "the beginning".into() } else { log::name(last, self.db.run(last)?.1) };
        let text = include_str!("dream.md")
            .replace("{runs}", &runs.to_string())
            .replace("{since}", &since)
            .replace("{size}", &format!("{:.1}", memory as f64 / 1000.0));
        self.db.set_dreamed(a.id, run)?;
        self.post(From::Hub, Some(a.id), &text, &[]).map(drop)
    }

    /// Returns the size of MEMORY.md, and keeps a history of the agent's notes. Runs in the container, because git executes hooks
    /// and settings from the repository, which belongs to the agent.
    async fn commit(&self, a: &Agent) -> usize {
        let script = "export GIT_DIR=~/.history GIT_WORK_TREE=~
            [ -d $GIT_DIR ] || git init -q
            for f in MEMORY.md notes scripts; do [ -e $f ] && git add -A -- $f; done
            git diff --cached --quiet || git -c user.name=hub -c user.email=hub@localhost commit -qm run >&2 || exit
            head -c 10M MEMORY.md 2>/dev/null | wc -c";
        match docker::bash(self, a, script, 60).await {
            Ok((out, 0)) => return out.lines().last().and_then(|n| n.trim().parse().ok()).unwrap_or(0),
            Ok((out, code)) => eprintln!("committing notes of agent {}: exit code {code}: {out}", a.id),
            Err(e) => eprintln!("committing notes of agent {}: {e:#}", a.id),
        }
        0
    }

    fn is_running(&self, id: i64) -> bool {
        self.running.lock().unwrap().contains_key(&id)
    }

    /// In GB, as last measured.
    fn disk_used(&self, id: i64) -> f64 {
        self.disk.lock().unwrap().get(&id).copied().unwrap_or(0) as f64 / disk::GB
    }

    fn abort(&self, id: i64) {
        if let Some(task) = self.running.lock().unwrap().get(&id) {
            task.abort();
        }
    }

    async fn destroy(&self, a: &Agent) -> Result<()> {
        let all = self.db.subtree(a.id)?;
        let dir = docker::dir(self, a.id)?;
        self.db.destroy(a.id)?;
        for a in &all {
            self.abort(a.id);
        }
        docker::remove(self, &all, dir).await
    }

    /// Keeps a copy of the database that backups can read at any time.
    async fn hourly(self: Arc<Self>) {
        loop {
            if let Err(e) = claude::check_tokens(&self) {
                eprintln!("checking tokens: {e:#}");
            }
            if let Err(e) = self.db.copy_to(&self.cfg.data_dir.join("backup.db")) {
                eprintln!("copying the database: {e:#}");
            }
            sleep(Duration::from_secs(3600)).await;
        }
    }

    /// Sends messages for the human to ntfy, or those for a parent hub to its inbox.
    async fn send_outbox(self: Arc<Self>) {
        loop {
            let result = async {
                for m in self.db.outbox()? {
                    self.send(&m).await?;
                    self.db.sent(m.id)?;
                }
                anyhow::Ok(())
            };
            if let Err(e) = result.await {
                eprintln!("sending messages out: {e:#}");
            }
            tokio::select! { _ = self.outbox.notified() => {}, _ = sleep(Duration::from_secs(30)) => {} }
        }
    }

    async fn send(&self, m: &Message) -> Result<()> {
        let images = match m.images.len() + m.files.len() {
            0 => "",
            _ => "\n[with files, see the web UI]",
        };
        let request = if let Some(url) = &self.cfg.parent_url {
            self.http.post(url).body(with_numbers(m.id, &m.refs, &m.text()) + images)
        } else if let Some(n) = &self.cfg.ntfy {
            let body = m.text();
            let mut text: String = body.chars().take(1000).collect();
            if text.len() < body.len() {
                text += " ...";
            }
            text += images;
            let from = m.via.as_deref().unwrap_or("root");
            self.http.post(&n.url).basic_auth(&n.user, Some(&n.password)).json(&serde_json::json!({
                "topic": n.topic,
                "title": if m.question.is_some() { format!("{from} asks") } else { format!("News from {from}") },
                "priority": if m.question.as_ref().is_some_and(|q| q.urgent) { 4 } else { 3 },
                "message": text,
                "click": format!("{}/#m{}", self.cfg.public_url, m.id),
            }))
        } else {
            return Ok(());
        };
        request.send().await?.error_for_status()?;
        Ok(())
    }

    /// A message as an agent sees it.
    fn render(&self, me: &Agent, m: &Message) -> Result<String> {
        let name = |id: Option<i64>| -> Result<String> {
            Ok(match id {
                Some(id) if id == me.id => "you".into(),
                id if id == me.parent_id => "parent".into(),
                Some(id) => self.db.agent(id)?.name,
                None => "parent".into(),
            })
        };
        // An agent that posts to an inbox is neither parent nor child, even if it happens to be one.
        let path = |id: i64| Ok::<_, anyhow::Error>(self.db.path(id)?.join("/"));
        let from = match (m.from_id, m.via.as_deref()) {
            (Some(id), _) if id == me.id => "you".into(),
            (Some(id), Some(inbox)) => format!("{inbox}\" sender=\"{}", path(id)?),
            (None, Some(via)) if via != "human" => via.into(),
            (id, _) => name(id)?,
        };
        let to = match (m.to_id, &m.to_url, &m.via) {
            (Some(id), ..) if id == me.id => String::new(),
            (_, Some(url), _) => format!(" to=\"{url}\""),
            (Some(id), _, Some(inbox)) => format!(" to=\"{inbox} of {}\"", path(id)?),
            (id, ..) => format!(" to=\"{}\"", name(id)?),
        };
        let refs = m.refs.iter().map(|r| format!("#{r}")).collect::<Vec<_>>().join(" ");
        let refs = if refs.is_empty() { refs } else { format!(" refs=\"{refs}\"") };
        // The body must not be able to end this message and fake another one.
        let whole = m.text();
        let mut body: String = whole.chars().take(50_000).collect();
        if body.len() < whole.len() {
            body += "\n[cut off]";
        }
        // An answer like "yes" says nothing to an agent that does not remember what it asked.
        if m.via.as_deref() == Some("human") {
            for &r in &m.refs {
                if let Some(about) = self.db.message(r)?.filter(Message::is_to_human) {
                    let start: String = about.text().chars().take(1500).collect();
                    body += &format!("\n[#{r}, which this refers to, was: {start}]");
                }
            }
        }
        let mut body = body.replace("<message", "&lt;message").replace("</message", "&lt;/message");
        for name in &m.images {
            body += &if m.to_id == Some(me.id) { format!("\n[image: ~/received/{name}]") } else { "\n[with an image]".into() };
        }
        for f in &m.files {
            body += &format!("\n{}", files::describe(f, m.to_id == Some(me.id)));
        }
        body += &secrets::describe(&m.secrets, m.to_id == Some(me.id));
        Ok(format!(
            "<message id=\"#{}\" from=\"{from}\"{to}{refs} at=\"{}\">\n{body}\n</message>",
            m.id,
            time(m.created_at),
        ))
    }
}

/// Runs the function when dropped, also if the task around it is aborted.
struct Defer<F: Fn()>(F);

impl<F: Fn()> Drop for Defer<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// How a message looks on another hub, so that an answer can refer to it.
fn with_numbers(id: i64, refs: &[i64], body: &str) -> String {
    let refs: String = refs.iter().map(|r| format!(" re #{r}")).collect();
    format!("[#{id}{refs}]\n{body}")
}

fn time(t: i64) -> String {
    chrono::DateTime::from_timestamp(t, 0).unwrap_or_default().format("%a %Y-%m-%d %H:%M UTC").to_string()
}

fn random_token() -> String {
    rand::random::<[u8; 24]>().iter().map(|b| format!("{b:02x}")).collect()
}
