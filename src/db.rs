//! All state except the agents' files. Plain SQL behind one lock.

use crate::{
    files::Shared,
    secrets::Sent,
    models::{Model, Price, Provider},
    voice::{Line, Settings},
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Mutex};

pub struct Db(Mutex<Connection>);

#[derive(Clone, Debug, Serialize)]
pub struct Agent {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    pub brief: String,
    pub budget: f64,
    pub disk_limit: f64,
    pub disk_mark: i64,
    /// None: the default model.
    pub model_id: Option<i64>,
    /// GB of RAM. None: the default.
    pub memory_limit: Option<f64>,
    pub state: String,
    pub failures: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Message {
    pub id: i64,
    pub from_id: Option<i64>,
    pub via: Option<String>,
    pub to_id: Option<i64>,
    pub to_url: Option<String>,
    pub body: String,
    pub refs: Vec<i64>,
    /// File names, see images.rs.
    pub images: Vec<String>,
    pub files: Vec<Shared>,
    pub secrets: Vec<Sent>,
    /// Only in messages to the human.
    pub question: Option<Question>,
    /// The recipient has not seen it before.
    #[serde(skip)]
    pub new: bool,
    pub created_at: i64,
    pub handled_at: Option<i64>,
}

/// What makes a message a question, which waits for the human until it is answered or dropped.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Question {
    /// Answers to choose from. The human can always write something else.
    #[serde(default)]
    pub options: Vec<String>,
    /// More than one of them can be chosen.
    #[serde(default)]
    pub multiple: bool,
    /// Shown before all others.
    #[serde(default)]
    pub urgent: bool,
}

impl Message {
    /// The body, with the answers to choose from, for everyone who does not see them as buttons.
    pub fn text(&self) -> String {
        with_options(&self.body, self.question.as_ref())
    }

    pub fn is_to_human(&self) -> bool {
        self.to_id.is_none() && self.to_url.is_none()
    }
}

pub fn with_options(body: &str, question: Option<&Question>) -> String {
    let options = question.iter().flat_map(|q| &q.options).map(|o| format!("\n- {o}"));
    body.to_string() + &options.collect::<String>()
}

/// Who a message comes from.
pub enum From {
    Agent(i64),
    Human,
    Hub,
    /// A background task that ended.
    Task(i64),
    /// Someone who has the URL of this inbox. The sender is only known if it used `post_message`.
    Inbox { name: String, sender: Option<i64> },
    /// A voice call.
    Call(i64),
    /// The same, but it is the human who speaks.
    HumanCall(i64),
}

/// A command that is still running.
#[derive(Clone, Debug, Serialize)]
pub struct Task {
    pub id: i64,
    pub agent_id: i64,
    pub place_id: i64,
    pub command: String,
    pub started_at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Inbox {
    #[serde(skip)] // whoever has the token can post
    pub token: String,
    pub agent_id: i64,
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct VoiceCall {
    pub id: i64,
    pub agent_id: i64,
    /// None: the human, from the web UI.
    pub line: Option<String>,
    #[serde(skip)]
    pub session: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub seconds: i64,
    pub video_seconds: i64,
    pub cost: f64,
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Start of the current UTC day.
pub fn today() -> i64 {
    now() / 86400 * 86400
}

const AGENT: &str = "id, parent_id, name, brief, budget, state, failures, disk_limit, disk_mark, model_id, memory_limit";
const MESSAGE: &str = "id, from_id, via, to_id, body, refs, created_at, handled_at, to_url, images, delivered_at IS NULL, files, question, secrets";
/// `tree` is the agent ?1 and all its descendants, destroyed ones included.
const TREE: &str = "WITH RECURSIVE tree(id) AS (
    SELECT ?1 UNION ALL SELECT a.id FROM agents a JOIN tree ON a.parent_id = tree.id)";

fn agent(r: &Row) -> rusqlite::Result<Agent> {
    Ok(Agent {
        id: r.get(0)?,
        parent_id: r.get(1)?,
        name: r.get(2)?,
        brief: r.get(3)?,
        budget: r.get(4)?,
        state: r.get(5)?,
        failures: r.get(6)?,
        disk_limit: r.get(7)?,
        disk_mark: r.get(8)?,
        model_id: r.get(9)?,
        memory_limit: r.get(10)?,
    })
}

fn message(r: &Row) -> rusqlite::Result<Message> {
    Ok(Message {
        id: r.get(0)?,
        from_id: r.get(1)?,
        via: r.get(2)?,
        to_id: r.get(3)?,
        body: r.get(4)?,
        refs: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
        created_at: r.get(6)?,
        handled_at: r.get(7)?,
        to_url: r.get(8)?,
        images: serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or_default(),
        new: r.get(10)?,
        files: serde_json::from_str(&r.get::<_, String>(11)?).unwrap_or_default(),
        question: r.get::<_, Option<String>>(12)?.map(|q| serde_json::from_str(&q).unwrap_or_default()),
        secrets: serde_json::from_str(&r.get::<_, String>(13)?).unwrap_or_default(),
    })
}

const MODEL: &str = "id, provider_id, name, api_name, description, input, cache_read, cache_write, output, effort, context_limit, enabled, is_default";

fn model(r: &Row) -> rusqlite::Result<Model> {
    Ok(Model {
        id: r.get(0)?,
        provider_id: r.get(1)?,
        name: r.get(2)?,
        api_name: r.get(3)?,
        description: r.get(4)?,
        price: Price { input: r.get(5)?, cache_read: r.get(6)?, cache_write: r.get(7)?, output: r.get(8)? },
        effort: r.get(9)?,
        context_limit: r.get(10)?,
        enabled: r.get(11)?,
        is_default: r.get(12)?,
    })
}

fn inbox(r: &Row) -> rusqlite::Result<Inbox> {
    Ok(Inbox { token: r.get(0)?, agent_id: r.get(1)?, name: r.get(2)?, description: r.get(3)? })
}

const LINE: &str = "token, agent_id, name, callers, instructions, greeting, update_minutes, voice";

fn line(r: &Row) -> rusqlite::Result<Line> {
    Ok(Line {
        token: r.get(0)?,
        agent_id: r.get(1)?,
        name: r.get(2)?,
        callers: r.get(3)?,
        instructions: r.get(4)?,
        greeting: r.get(5)?,
        update_minutes: r.get(6)?,
        voice: r.get(7)?,
    })
}

const CALL: &str = "id, agent_id, line, session, started_at, ended_at, seconds, video_seconds, cost";

fn call(r: &Row) -> rusqlite::Result<VoiceCall> {
    Ok(VoiceCall {
        id: r.get(0)?,
        agent_id: r.get(1)?,
        line: r.get(2)?,
        session: r.get(3)?,
        started_at: r.get(4)?,
        ended_at: r.get(5)?,
        seconds: r.get(6)?,
        video_seconds: r.get(7)?,
        cost: r.get(8)?,
    })
}

/// How the message begins that asks an agent to dream, see dream.md.
pub const DREAM: &str = "Time to dream:";

/// Brings the database of an older version up to date. Inboxes used to be called webhooks.
fn migrate(db: &Connection) -> Result<()> {
    if db.table_exists(None, "webhooks")? {
        db.execute_batch(
            "BEGIN;
             ALTER TABLE webhooks RENAME TO inboxes;
             ALTER TABLE inboxes ADD COLUMN description TEXT NOT NULL DEFAULT '';
             ALTER TABLE messages ADD COLUMN to_url TEXT;
             UPDATE messages SET via = 'inbox:' || substr(via, 9) WHERE via LIKE 'webhook:%';
             COMMIT;",
        )?;
    }
    if db.table_exists(None, "agents")? && !db.column_exists(None, "agents", "dreamed")? {
        db.execute_batch("ALTER TABLE agents ADD COLUMN dreamed INTEGER NOT NULL DEFAULT 0")?;
    }
    if db.table_exists(None, "agents")? && !db.column_exists(None, "agents", "model_id")? {
        db.execute_batch(
            "BEGIN; ALTER TABLE agents ADD COLUMN model_id INTEGER; ALTER TABLE calls ADD COLUMN model_id INTEGER; COMMIT;",
        )?;
    }
    if db.table_exists(None, "agents")? && !db.column_exists(None, "agents", "memory_limit")? {
        db.execute_batch("ALTER TABLE agents ADD COLUMN memory_limit REAL")?;
    }
    if db.table_exists(None, "agents")? && !db.column_exists(None, "agents", "quiet_at")? {
        db.execute_batch("ALTER TABLE agents ADD COLUMN quiet_at INTEGER")?;
    }
    if db.table_exists(None, "messages")? && !db.column_exists(None, "messages", "images")? {
        db.execute_batch("ALTER TABLE messages ADD COLUMN images TEXT NOT NULL DEFAULT '[]'")?;
    }
    if db.table_exists(None, "messages")? && !db.column_exists(None, "messages", "files")? {
        db.execute_batch("ALTER TABLE messages ADD COLUMN files TEXT NOT NULL DEFAULT '[]'")?;
    }
    if db.table_exists(None, "messages")? && !db.column_exists(None, "messages", "secrets")? {
        db.execute_batch("ALTER TABLE messages ADD COLUMN secrets TEXT NOT NULL DEFAULT '[]'")?;
    }
    if db.table_exists(None, "messages")? && !db.column_exists(None, "messages", "question")? {
        db.execute_batch("ALTER TABLE messages ADD COLUMN question TEXT")?;
    }
    if db.table_exists(None, "voice_lines")? && !db.column_exists(None, "voice_lines", "voice")? {
        db.execute_batch("ALTER TABLE voice_lines ADD COLUMN voice TEXT NOT NULL DEFAULT ''")?;
    }
    if db.table_exists(None, "runs")? && !db.column_exists(None, "runs", "dream")? {
        db.execute_batch("ALTER TABLE runs ADD COLUMN dream INTEGER NOT NULL DEFAULT 0")?;
    }
    if db.table_exists(None, "providers")? && !db.column_exists(None, "providers", "key_at")? {
        db.execute_batch(
            "BEGIN; ALTER TABLE providers ADD COLUMN key_at INTEGER; ALTER TABLE providers ADD COLUMN key_notice INTEGER NOT NULL DEFAULT 0; COMMIT;",
        )?;
    }
    if db.table_exists(None, "voice")? && !db.column_exists(None, "voice", "video_price")? {
        db.execute_batch("ALTER TABLE voice ADD COLUMN video_price REAL NOT NULL DEFAULT 0.02")?;
    }
    if db.table_exists(None, "voice_calls")? && !db.column_exists(None, "voice_calls", "video_seconds")? {
        db.execute_batch("ALTER TABLE voice_calls ADD COLUMN video_seconds INTEGER NOT NULL DEFAULT 0")?;
    }
    // What the human says in calls used to be part of the chat.
    if db.table_exists(None, "voice_calls")? {
        db.execute_batch(
            "UPDATE messages SET via = 'human in call:' || substr(body, 17, instr(body, ']') - 17), body = substr(body, instr(body, ']') + 2)
             WHERE via = 'human' AND body LIKE '[Spoken in call:%]' || char(10) || '%'",
        )?;
    }
    Ok(())
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
        migrate(&db)?;
        db.execute_batch(include_str!("schema.sql"))?;
        Ok(Db(Mutex::new(db)))
    }

    /// Writes a consistent copy, because copying the file of a running database is not safe.
    pub fn copy_to(&self, path: &Path) -> Result<()> {
        let new = path.with_extension("new");
        std::fs::remove_file(&new).ok();
        self.exec("VACUUM INTO ?1", [new.to_string_lossy()])?;
        Ok(std::fs::rename(new, path)?)
    }

    fn exec(&self, sql: &str, p: impl rusqlite::Params) -> Result<usize> {
        Ok(self.0.lock().unwrap().execute(sql, p)?)
    }

    fn query<T>(
        &self,
        sql: &str,
        p: impl rusqlite::Params,
        f: impl FnMut(&Row) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let db = self.0.lock().unwrap();
        let mut stmt = db.prepare(sql)?;
        let rows = stmt.query_map(p, f)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    // --- agents ---

    pub fn create_agent(&self, parent: Option<i64>, name: &str, brief: &str, budget: f64, disk: f64) -> Result<i64> {
        let db = self.0.lock().unwrap();
        // The parent may be destroyed while it is creating a child, which must not leave an orphan.
        let created = db.execute(
            "INSERT INTO agents (parent_id, name, brief, budget, disk_limit, created_at) SELECT ?1, ?2, ?3, ?4, ?5, ?6
             WHERE ?1 IS NULL OR EXISTS (SELECT 1 FROM agents WHERE id = ?1 AND state != 'destroyed')",
            params![parent, name, brief, budget, disk, now()],
        )?;
        ensure!(created == 1, "the parent was destroyed");
        Ok(db.last_insert_rowid())
    }

    /// All agents that are not destroyed, parents before children.
    pub fn agents(&self) -> Result<Vec<Agent>> {
        self.query(&format!("SELECT {AGENT} FROM agents WHERE state != 'destroyed' ORDER BY id"), [], agent)
    }

    pub fn agent(&self, id: i64) -> Result<Agent> {
        match self.query(&format!("SELECT {AGENT} FROM agents WHERE id = ?1"), [id], agent)?.pop() {
            Some(a) => Ok(a),
            None => bail!("no agent with id {id}"),
        }
    }

    pub fn root(&self) -> Result<Option<Agent>> {
        let sql = format!("SELECT {AGENT} FROM agents WHERE parent_id IS NULL AND state != 'destroyed'");
        Ok(self.query(&sql, [], agent)?.pop())
    }

    pub fn child(&self, parent: i64, name: &str) -> Result<Agent> {
        let sql = format!("SELECT {AGENT} FROM agents WHERE parent_id = ?1 AND name = ?2 AND state != 'destroyed'");
        match self.query(&sql, params![parent, name], agent)?.pop() {
            Some(a) => Ok(a),
            None => bail!("you have no child named {name:?}"),
        }
    }

    /// The names from the root down to this agent.
    pub fn path(&self, id: i64) -> Result<Vec<String>> {
        let mut path = vec![];
        let mut next = Some(id);
        while let Some(id) = next {
            let a = self.agent(id)?;
            path.insert(0, a.name);
            next = a.parent_id;
        }
        Ok(path)
    }

    /// The agent and all living descendants.
    pub fn subtree(&self, id: i64) -> Result<Vec<Agent>> {
        let sql = format!("{TREE} SELECT {AGENT} FROM agents WHERE id IN tree AND state != 'destroyed' ORDER BY id");
        self.query(&sql, [id], agent)
    }

    pub fn destroy(&self, id: i64) -> Result<()> {
        let mut db = self.0.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute(&format!("{TREE} DELETE FROM inboxes WHERE agent_id IN tree"), [id])?;
        tx.execute(&format!("{TREE} DELETE FROM voice_lines WHERE agent_id IN tree"), [id])?;
        tx.execute(
            &format!("{TREE} UPDATE messages SET handled_at = ?2 WHERE handled_at IS NULL AND to_id IN tree"),
            [id, now()],
        )?;
        tx.execute(&format!("{TREE} DELETE FROM tasks WHERE agent_id IN tree"), [id])?;
        tx.execute(&format!("{TREE} UPDATE agents SET state = 'destroyed' WHERE id IN tree"), [id])?;
        Ok(tx.commit()?)
    }

    /// Makes a stopped or waiting agent run again as soon as it has something to do.
    pub fn activate(&self, id: i64) -> Result<()> {
        self.exec(
            "UPDATE agents SET failures = 0, state = 'active',
             retry_at = CASE WHEN state = 'stopped' OR retry_at IS NOT NULL THEN ?2 END
             WHERE id = ?1 AND state != 'destroyed'",
            [id, now()],
        )?;
        Ok(())
    }

    pub fn stop(&self, id: i64) -> Result<()> {
        self.exec("UPDATE agents SET state = 'stopped', retry_at = NULL WHERE id = ?1 AND state = 'active'", [id])?;
        Ok(())
    }

    pub fn retry(&self, id: i64, at: i64, failures: i64) -> Result<()> {
        self.exec(
            "UPDATE agents SET retry_at = ?2, failures = ?3 WHERE id = ?1 AND state = 'active'",
            [id, at, failures],
        )?;
        Ok(())
    }

    pub fn set_quiet_at(&self, id: i64, at: Option<i64>) -> Result<()> {
        self.exec("UPDATE agents SET quiet_at = ?2 WHERE id = ?1", params![id, at]).map(drop)
    }

    pub fn reset_failures(&self, id: i64) -> Result<()> {
        self.exec("UPDATE agents SET failures = 0 WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Agents with something to do, those closest to the human first.
    pub fn runnable(&self) -> Result<Vec<Agent>> {
        let sql = format!(
            "WITH RECURSIVE t(tid, depth) AS (
               SELECT id, 0 FROM agents WHERE parent_id IS NULL
               UNION ALL SELECT a.id, depth + 1 FROM agents a JOIN t ON a.parent_id = tid)
             SELECT {AGENT} FROM agents JOIN t ON tid = id
             WHERE state = 'active' AND CASE WHEN retry_at IS NOT NULL THEN retry_at <= ?1
               ELSE coalesce(quiet_at <= ?1, 0)
                 OR EXISTS (SELECT 1 FROM messages WHERE to_id = agents.id AND delivered_at IS NULL AND handled_at IS NULL)
             END ORDER BY depth, id"
        );
        self.query(&sql, [now()], agent)
    }

    // --- budgets ---

    pub fn spent_today(&self, id: i64) -> Result<f64> {
        let sql = format!(
            "{TREE} SELECT (SELECT coalesce(sum(cost), 0.0) FROM calls WHERE agent_id IN tree AND at >= ?2)
               + (SELECT coalesce(sum(cost), 0.0) FROM voice_calls WHERE agent_id IN tree AND started_at >= ?2)"
        );
        Ok(self.query(&sql, [id, today()], |r| r.get(0))?[0])
    }

    /// The agent or ancestor whose daily budget is used up, if any.
    pub fn over_budget(&self, id: i64) -> Result<Option<Agent>> {
        let mut next = Some(id);
        while let Some(id) = next {
            let a = self.agent(id)?;
            if self.spent_today(id)? >= a.budget {
                return Ok(Some(a));
            }
            next = a.parent_id;
        }
        Ok(None)
    }

    /// True the first time it is called for this agent today.
    pub fn claim_budget_notice(&self, id: i64) -> Result<bool> {
        Ok(self.exec("UPDATE agents SET budget_notice = ?2 WHERE id = ?1 AND budget_notice < ?2", [id, today()])? > 0)
    }

    pub fn set_budget(&self, id: i64, budget: f64) -> Result<()> {
        self.exec("UPDATE agents SET budget = ?2, budget_notice = 0 WHERE id = ?1", params![id, budget])?;
        // Whoever was waiting for tomorrow's budget can try again now.
        self.exec(
            &format!("{TREE} UPDATE agents SET retry_at = ?2 WHERE id IN tree AND retry_at IS NOT NULL"),
            [id, now()],
        )?;
        Ok(())
    }

    // --- models ---

    pub fn providers(&self) -> Result<Vec<Provider>> {
        self.query("SELECT id, name, url, key, enabled, key_at FROM providers ORDER BY id", [], |r| {
            Ok(Provider { id: r.get(0)?, name: r.get(1)?, url: r.get(2)?, key: r.get(3)?, enabled: r.get(4)?, key_at: r.get(5)? })
        })
    }

    pub fn provider(&self, id: i64) -> Result<Provider> {
        self.providers()?.into_iter().find(|p| p.id == id).with_context(|| format!("no provider with id {id}"))
    }

    pub fn models(&self) -> Result<Vec<Model>> {
        self.query(&format!("SELECT {MODEL} FROM models ORDER BY id"), [], model)
    }

    pub fn model(&self, id: i64) -> Result<Model> {
        self.models()?.into_iter().find(|m| m.id == id).with_context(|| format!("no model with id {id}"))
    }

    /// Creates it if its id is 0. An empty key keeps the old one.
    pub fn save_provider(&self, p: &Provider) -> Result<i64> {
        self.change_models(|db| {
            if p.id == 0 {
                db.execute(
                    "INSERT INTO providers (name, url, key, enabled, key_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![p.name, p.url, p.key, p.enabled, now()],
                )?;
                return Ok(db.last_insert_rowid());
            }
            if !p.key.is_empty() {
                db.execute("UPDATE providers SET key_at = ?3, key_notice = 0 WHERE id = ?1 AND key != ?2", params![p.id, p.key, now()])?;
            }
            db.execute(
                "UPDATE providers SET name = ?2, url = ?3, key = CASE WHEN ?4 = '' THEN key ELSE ?4 END, enabled = ?5 WHERE id = ?1",
                params![p.id, p.name, p.url, p.key, p.enabled],
            )?;
            Ok(p.id)
        })
    }

    /// Returns true if the human was not told yet that this provider's key expires soon.
    pub fn claim_key_notice(&self, id: i64) -> Result<bool> {
        Ok(self.exec("UPDATE providers SET key_notice = 1 WHERE id = ?1 AND key_notice = 0", [id])? > 0)
    }

    /// Creates it if its id is 0. The first model becomes the default one.
    pub fn save_model(&self, m: &Model) -> Result<i64> {
        self.change_models(|db| {
            let p = m.price;
            let id = (m.id != 0).then_some(m.id);
            db.execute(
                "INSERT INTO models (id, provider_id, name, api_name, description, input, cache_read, cache_write, output, effort,
                   context_limit, enabled, is_default)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NOT EXISTS (SELECT 1 FROM models))
                 ON CONFLICT (id) DO UPDATE SET name = ?3, api_name = ?4, description = ?5, input = ?6, cache_read = ?7,
                   cache_write = ?8, output = ?9, effort = ?10, context_limit = ?11, enabled = ?12",
                params![
                    id, m.provider_id, m.name, m.api_name, m.description, p.input, p.cache_read, p.cache_write, p.output,
                    m.effort, m.context_limit, m.enabled
                ],
            )?;
            Ok(id.unwrap_or_else(|| db.last_insert_rowid()))
        })
    }

    pub fn set_default_model(&self, id: i64) -> Result<()> {
        self.change_models(|db| Ok(db.execute("UPDATE models SET is_default = (id = ?1)", [id]).map(drop)?))
    }

    /// Agents that used it continue with the default model.
    pub fn delete_model(&self, id: i64) -> Result<()> {
        self.change_models(|db| Ok(db.execute("DELETE FROM models WHERE id = ?1", [id]).map(drop)?))
    }

    pub fn delete_provider(&self, id: i64) -> Result<()> {
        self.change_models(|db| {
            db.execute("DELETE FROM models WHERE provider_id = ?1", [id])?;
            Ok(db.execute("DELETE FROM providers WHERE id = ?1", [id]).map(drop)?)
        })
    }

    /// Makes a change unless it would leave agents without a model.
    fn change_models<T>(&self, change: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut db = self.0.lock().unwrap();
        let tx = db.transaction()?;
        let count = |tx: &Connection, sql: &str| tx.query_row(sql, [], |r| r.get::<_, i64>(0));
        let usable = "SELECT count(*) FROM models m JOIN providers p ON p.id = provider_id
                      WHERE is_default AND m.enabled AND p.enabled";
        let result = change(&tx)?;
        if count(&tx, "SELECT count(*) FROM models")? > 0 {
            ensure!(count(&tx, usable)? == 1, "the default model must stay enabled, so make another one the default first");
        }
        // Whoever was waiting because of a problem with its model can try again now.
        tx.execute("UPDATE agents SET retry_at = ?1 WHERE retry_at IS NOT NULL AND state = 'active'", [now()])?;
        tx.commit()?;
        Ok(result)
    }

    pub fn set_model(&self, agent: i64, model: Option<i64>) -> Result<()> {
        self.exec(
            "UPDATE agents SET model_id = ?2, retry_at = CASE WHEN retry_at IS NOT NULL THEN ?3 END WHERE id = ?1",
            params![agent, model, now()],
        )?;
        Ok(())
    }

    /// For each model id, over the last 7 days: calls, cost, and the share of the input that came from the cache.
    pub fn model_usage(&self) -> Result<Vec<(i64, i64, f64, f64)>> {
        self.query(
            "SELECT model_id, count(*), sum(cost), 1.0 * sum(cache_read) / max(1, sum(input + cache_read + cache_write))
             FROM calls WHERE at > ?1 AND model_id IS NOT NULL GROUP BY model_id",
            [now() - 7 * 86400],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
    }

    // --- disk ---

    pub fn set_disk_limit(&self, id: i64, gb: f64) -> Result<()> {
        self.exec("UPDATE agents SET disk_limit = ?2, disk_mark = 0 WHERE id = ?1", params![id, gb])?;
        Ok(())
    }

    /// Use `docker::set_memory`, which also changes the container.
    pub fn set_memory_limit(&self, id: i64, gb: f64) -> Result<()> {
        self.exec("UPDATE agents SET memory_limit = ?2 WHERE id = ?1", params![id, gb])?;
        Ok(())
    }

    pub fn mark_disk(&self, id: i64, mark: i64) -> Result<()> {
        self.exec("UPDATE agents SET disk_mark = ?2 WHERE id = ?1", [id, mark])?;
        Ok(())
    }

    // --- messages ---

    #[allow(clippy::too_many_arguments)]
    pub fn post(
        &self,
        from: From,
        to: Option<i64>,
        body: &str,
        refs: &[i64],
        images: &[String],
        files: &[Shared],
        secrets: &[Sent],
        question: Option<&Question>,
    ) -> Result<i64> {
        let (from_id, via) = match from {
            From::Agent(id) => (Some(id), None),
            From::Human => (None, Some("human".to_string())),
            From::Hub => (None, Some("hub".to_string())),
            From::Task(id) => (None, Some(format!("task:{id}"))),
            From::Call(id) => (None, Some(format!("call:{id}"))),
            From::HumanCall(id) => (None, Some(format!("human in call:{id}"))),
            From::Inbox { name, sender } => (sender, Some(format!("inbox:{name}"))),
        };
        let db = self.0.lock().unwrap();
        db.execute(
            "INSERT INTO messages (from_id, via, to_id, body, refs, images, created_at, files, question, secrets)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![from_id, via, to, body, serde_json::to_string(refs)?, serde_json::to_string(images)?, now(), serde_json::to_string(files)?,
                question.map(serde_json::to_string).transpose()?, serde_json::to_string(secrets)?],
        )?;
        Ok(db.last_insert_rowid())
    }

    /// Records a message to an inbox on another hub, or to a voice call. The caller delivers it.
    pub fn post_outside(&self, from: i64, url: &str, body: &str, refs: &[i64]) -> Result<i64> {
        let db = self.0.lock().unwrap();
        db.execute(
            "INSERT INTO messages (from_id, to_url, body, refs, created_at, delivered_at, handled_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?5)",
            params![from, url, body, serde_json::to_string(refs)?, now()],
        )?;
        Ok(db.last_insert_rowid())
    }

    pub fn delete_message(&self, id: i64) -> Result<()> {
        self.exec("DELETE FROM messages WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Everything unfinished (at the start of a run), or only what is new (during one).
    /// At most 50, oldest first. Marks the result as delivered; the rest stays new.
    pub fn deliver(&self, to: i64, only_new: bool) -> Result<Vec<Message>> {
        let new = if only_new { "AND delivered_at IS NULL" } else { "" };
        let sql = format!("SELECT {MESSAGE} FROM messages WHERE to_id = ?1 AND handled_at IS NULL {new} ORDER BY id LIMIT 50");
        let messages = self.query(&sql, [to], message)?;
        if let Some(last) = messages.last() {
            self.exec(
                "UPDATE messages SET delivered_at = ?3 WHERE to_id = ?1 AND id <= ?2 AND delivered_at IS NULL",
                [to, last.id, now()],
            )?;
        }
        if messages.iter().any(|m| m.new && m.via.as_deref() == Some("hub") && m.body.starts_with(DREAM)) {
            self.exec("UPDATE runs SET dream = 1 WHERE agent_id = ?1 AND ended_at IS NULL", [to])?;
        }
        Ok(messages)
    }

    pub fn undelivered(&self, to: i64) -> Result<i64> {
        let sql = "SELECT count(*) FROM messages WHERE to_id = ?1 AND delivered_at IS NULL AND handled_at IS NULL";
        Ok(self.query(sql, [to], |r| r.get(0))?[0])
    }

    pub fn open_count(&self, to: i64) -> Result<i64> {
        Ok(self.query("SELECT count(*) FROM messages WHERE to_id = ?1 AND handled_at IS NULL", [to], |r| r.get(0))?[0])
    }

    /// `to` is None for messages to the human. Returns false if there is no such message.
    pub fn finish(&self, to: Option<i64>, id: i64) -> Result<bool> {
        Ok(self.exec(
            "UPDATE messages SET handled_at = coalesce(handled_at, ?3) WHERE id = ?1 AND to_id IS ?2",
            params![id, to, now()],
        )? > 0)
    }

    /// Messages this agent sent or received, newest first.
    pub fn search(&self, agent: i64, text: &str, ids: &[i64], limit: i64) -> Result<Vec<Message>> {
        let sql = format!(
            "SELECT {MESSAGE} FROM messages WHERE (from_id = ?1 OR to_id = ?1) AND instr(lower(body), lower(?2)) > 0
             AND (?3 = '[]' OR id IN (SELECT value FROM json_each(?3))) ORDER BY id DESC LIMIT ?4"
        );
        self.query(&sql, params![agent, text, serde_json::to_string(ids)?, limit], message)
    }

    pub fn message(&self, id: i64) -> Result<Option<Message>> {
        Ok(self.query(&format!("SELECT {MESSAGE} FROM messages WHERE id = ?1"), [id], message)?.pop())
    }

    /// The conversation between the human and the root agent, newest first. Or only what is unfinished in it.
    pub fn human_messages(&self, limit: i64, open: bool) -> Result<Vec<Message>> {
        let sql = format!(
            "SELECT {MESSAGE} FROM messages WHERE ((to_id IS NULL AND to_url IS NULL) OR via = 'human')
             AND (handled_at IS NULL OR NOT ?2) ORDER BY id DESC LIMIT ?1"
        );
        self.query(&sql, params![limit, open], message)
    }

    /// What the human has neither answered nor marked as done, oldest first.
    pub fn unanswered(&self) -> Result<Vec<Message>> {
        let sql = format!(
            "SELECT {MESSAGE} FROM messages WHERE to_id IS NULL AND to_url IS NULL AND handled_at IS NULL ORDER BY id"
        );
        self.query(&sql, [], message)
    }

    /// Messages to the outside that ntfy or the parent hub has not accepted yet.
    pub fn outbox(&self) -> Result<Vec<Message>> {
        let sql = format!("SELECT {MESSAGE} FROM messages WHERE to_id IS NULL AND to_url IS NULL AND delivered_at IS NULL ORDER BY id LIMIT 20");
        self.query(&sql, [], message)
    }

    pub fn sent(&self, id: i64) -> Result<()> {
        self.exec("UPDATE messages SET delivered_at = ?2 WHERE id = ?1", [id, now()])?;
        Ok(())
    }

    // --- inboxes ---

    pub fn create_inbox(&self, i: &Inbox) -> Result<()> {
        let created = self.exec(
            "INSERT INTO inboxes (token, agent_id, name, description) SELECT ?1, ?2, ?3, ?4
             WHERE EXISTS (SELECT 1 FROM agents WHERE id = ?2 AND state != 'destroyed')",
            params![i.token, i.agent_id, i.name, i.description],
        )?;
        ensure!(created == 1, "the agent was destroyed");
        Ok(())
    }

    pub fn delete_inbox(&self, agent: i64, name: &str) -> Result<bool> {
        Ok(self.exec("DELETE FROM inboxes WHERE agent_id = ?1 AND name = ?2", params![agent, name])? > 0)
    }

    pub fn inboxes(&self, agent: i64) -> Result<Vec<Inbox>> {
        self.query("SELECT token, agent_id, name, description FROM inboxes WHERE agent_id = ?1 ORDER BY name", [agent], inbox)
    }

    pub fn inbox(&self, token: &str) -> Result<Option<Inbox>> {
        Ok(self.query("SELECT token, agent_id, name, description FROM inboxes WHERE token = ?1", [token], inbox)?.pop())
    }

    // --- voice ---

    pub fn voice(&self) -> Result<Option<Settings>> {
        let sql = "SELECT url, key, model, voice, price, video_price FROM voice";
        let found = self.query(sql, [], |r| {
            Ok(Settings { url: r.get(0)?, key: r.get(1)?, model: r.get(2)?, voice: r.get(3)?, price: r.get(4)?, video_price: r.get(5)? })
        });
        Ok(found?.pop())
    }

    /// An empty key keeps the old one.
    pub fn save_voice(&self, s: &Settings) -> Result<()> {
        self.exec(
            "INSERT INTO voice (id, url, key, model, voice, price, video_price) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (id) DO UPDATE SET url = ?1, key = CASE WHEN ?2 = '' THEN key ELSE ?2 END, model = ?3, voice = ?4, price = ?5, video_price = ?6",
            params![s.url, s.key, s.model, s.voice, s.price, s.video_price],
        )?;
        Ok(())
    }

    pub fn delete_voice(&self) -> Result<()> {
        self.exec("DELETE FROM voice", []).map(drop)
    }

    pub fn create_line(&self, l: &Line) -> Result<()> {
        let created = self.exec(
            "INSERT INTO voice_lines (token, agent_id, name, callers, instructions, greeting, update_minutes, voice)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 WHERE EXISTS (SELECT 1 FROM agents WHERE id = ?2 AND state != 'destroyed')",
            params![l.token, l.agent_id, l.name, l.callers, l.instructions, l.greeting, l.update_minutes, l.voice],
        )?;
        ensure!(created == 1, "the agent was destroyed");
        Ok(())
    }

    pub fn delete_line(&self, agent: i64, name: &str) -> Result<bool> {
        Ok(self.exec("DELETE FROM voice_lines WHERE agent_id = ?1 AND name = ?2", params![agent, name])? > 0)
    }

    pub fn lines(&self, agent: i64) -> Result<Vec<Line>> {
        self.query(&format!("SELECT {LINE} FROM voice_lines WHERE agent_id = ?1 ORDER BY name"), [agent], line)
    }

    pub fn line(&self, token: &str) -> Result<Option<Line>> {
        Ok(self.query(&format!("SELECT {LINE} FROM voice_lines WHERE token = ?1"), [token], line)?.pop())
    }

    pub fn create_voice_call(&self, agent: i64, line: Option<&str>) -> Result<i64> {
        let db = self.0.lock().unwrap();
        db.execute("INSERT INTO voice_calls (agent_id, line, started_at) VALUES (?1, ?2, ?3)", params![agent, line, now()])?;
        Ok(db.last_insert_rowid())
    }

    pub fn delete_voice_call(&self, id: i64) -> Result<()> {
        self.exec("DELETE FROM voice_calls WHERE id = ?1", [id]).map(drop)
    }

    pub fn set_voice_session(&self, id: i64, session: &str) -> Result<()> {
        self.exec("UPDATE voice_calls SET session = ?2 WHERE id = ?1", params![id, session]).map(drop)
    }

    pub fn set_voice_cost(&self, id: i64, seconds: i64, video_seconds: i64, cost: f64) -> Result<()> {
        self.exec("UPDATE voice_calls SET seconds = ?2, video_seconds = ?3, cost = ?4 WHERE id = ?1", params![id, seconds, video_seconds, cost]).map(drop)
    }

    pub fn end_voice_call(&self, id: i64) -> Result<()> {
        self.exec("UPDATE voice_calls SET ended_at = ?2 WHERE id = ?1", [id, now()]).map(drop)
    }

    /// The last calls of an agent, newest first.
    pub fn voice_calls(&self, agent: i64) -> Result<Vec<VoiceCall>> {
        self.query(&format!("SELECT {CALL} FROM voice_calls WHERE agent_id = ?1 ORDER BY id DESC LIMIT 20"), [agent], call)
    }

    /// Newest first, with those in progress.
    pub fn human_calls(&self) -> Result<Vec<VoiceCall>> {
        self.query(&format!("SELECT {CALL} FROM voice_calls WHERE line IS NULL ORDER BY id DESC LIMIT 500"), [], call)
    }

    /// Calls in progress, of all agents.
    pub fn open_voice_calls(&self) -> Result<Vec<VoiceCall>> {
        self.query(&format!("SELECT {CALL} FROM voice_calls WHERE ended_at IS NULL ORDER BY id"), [], call)
    }

    /// What all calls of the last 7 days cost.
    pub fn voice_cost(&self) -> Result<f64> {
        let sql = "SELECT coalesce(sum(cost), 0.0) FROM voice_calls WHERE started_at > ?1";
        Ok(self.query(sql, [now() - 7 * 86400], |r| r.get(0))?[0])
    }

    // --- tasks ---

    pub fn create_task(&self, agent: i64, place: i64, command: &str) -> Result<i64> {
        let db = self.0.lock().unwrap();
        db.execute(
            "INSERT INTO tasks (agent_id, place_id, command, started_at) VALUES (?1, ?2, ?3, ?4)",
            params![agent, place, command, now()],
        )?;
        Ok(db.last_insert_rowid())
    }

    /// Returns false if it was deleted before.
    pub fn delete_task(&self, id: i64) -> Result<bool> {
        Ok(self.exec("DELETE FROM tasks WHERE id = ?1", [id])? > 0)
    }

    /// The running commands of one agent or of all.
    pub fn tasks(&self, agent: Option<i64>) -> Result<Vec<Task>> {
        let sql = "SELECT id, agent_id, place_id, command, started_at FROM tasks WHERE ?1 IS NULL OR agent_id = ?1 ORDER BY id";
        self.query(sql, [agent], |r| {
            Ok(Task { id: r.get(0)?, agent_id: r.get(1)?, place_id: r.get(2)?, command: r.get(3)?, started_at: r.get(4)? })
        })
    }

    /// After a good run, the agent has dealt with the results of tasks that it was shown.
    pub fn finish_task_messages(&self, agent: i64) -> Result<()> {
        self.exec(
            "UPDATE messages SET handled_at = ?2 WHERE to_id = ?1 AND via LIKE 'task:%' AND delivered_at IS NOT NULL AND handled_at IS NULL",
            [agent, now()],
        )?;
        Ok(())
    }

    // --- runs ---

    pub fn begin_run(&self, agent: i64) -> Result<i64> {
        self.exec("UPDATE agents SET retry_at = NULL, quiet_at = NULL WHERE id = ?1", [agent])?;
        let db = self.0.lock().unwrap();
        db.execute("INSERT INTO runs (agent_id, started_at) VALUES (?1, ?2)", [agent, now()])?;
        Ok(db.last_insert_rowid())
    }

    pub fn end_run(&self, run: i64, outcome: &str) -> Result<()> {
        self.exec("UPDATE runs SET ended_at = ?2, outcome = ?3 WHERE id = ?1", params![run, now(), outcome])?;
        Ok(())
    }

    /// Called at startup: runs that were cut off by a restart are repeated.
    pub fn recover(&self) -> Result<()> {
        self.exec(
            "UPDATE agents SET retry_at = ?1 WHERE state = 'active'
             AND id IN (SELECT agent_id FROM runs WHERE ended_at IS NULL)",
            [now()],
        )?;
        self.exec("UPDATE runs SET ended_at = ?1, outcome = 'interrupted: the hub restarted' WHERE ended_at IS NULL", [now()])?;
        Ok(())
    }

    /// (outcome, end time) of the agent's last finished run.
    pub fn last_run(&self, agent: i64) -> Result<Option<(String, i64)>> {
        let sql = "SELECT outcome, ended_at FROM runs WHERE agent_id = ?1 AND ended_at IS NOT NULL ORDER BY id DESC LIMIT 1";
        Ok(self.query(sql, [agent], |r| Ok((r.get(0)?, r.get(1)?)))?.pop())
    }

    /// (agent, start time)
    pub fn run(&self, run: i64) -> Result<(i64, i64)> {
        let found = self.query("SELECT agent_id, started_at FROM runs WHERE id = ?1", [run], |r| Ok((r.get(0)?, r.get(1)?)))?.pop();
        found.with_context(|| format!("no run {run}"))
    }

    /// The last run before the agent's last dream (0: never), and how many it completed since,
    /// without the dream itself.
    pub fn since_dream(&self, agent: i64) -> Result<(i64, i64)> {
        let sql = "SELECT dreamed, (SELECT count(*) FROM runs WHERE agent_id = a.id AND id > dreamed AND outcome = 'done')
                   FROM agents a WHERE id = ?1";
        let (last, runs): (i64, i64) = self.query(sql, [agent], |r| Ok((r.get(0)?, r.get(1)?)))?[0];
        Ok((last, (runs - i64::from(last > 0)).max(0)))
    }

    pub fn set_dreamed(&self, agent: i64, run: i64) -> Result<()> {
        self.exec("UPDATE agents SET dreamed = ?2 WHERE id = ?1", [agent, run])?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn call(&self, run: i64, agent: i64, model: (&str, i64), tokens: [i64; 4], cost: f64) -> Result<()> {
        let [input, cache_read, cache_write, output] = tokens;
        self.exec(
            "INSERT INTO calls (run_id, agent_id, at, model, model_id, input, cache_read, cache_write, output, cost)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![run, agent, now(), model.0, model.1, input, cache_read, cache_write, output, cost],
        )?;
        Ok(())
    }

    // --- for the UI ---

    pub fn agent_messages(&self, agent: i64) -> Result<Vec<Message>> {
        self.search(agent, "", &[], 100)
    }

    pub fn runs(&self, agent: i64) -> Result<Vec<serde_json::Value>> {
        self.query(
            "SELECT r.id, started_at, ended_at, outcome, count(c.id), coalesce(sum(cost), 0.0), dream
             FROM runs r LEFT JOIN calls c ON c.run_id = r.id WHERE r.agent_id = ?1
             GROUP BY r.id ORDER BY r.id DESC LIMIT 50",
            [agent],
            |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, i64>(0)?, "started_at": r.get::<_, i64>(1)?,
                    "ended_at": r.get::<_, Option<i64>>(2)?, "outcome": r.get::<_, Option<String>>(3)?,
                    "calls": r.get::<_, i64>(4)?, "cost": r.get::<_, f64>(5)?,
                    "dream": r.get::<_, bool>(6)?,
                }))
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (Db, i64, i64, i64) {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let root = db.create_agent(None, "root", "", 10.0, 1.0).unwrap();
        let child = db.create_agent(Some(root), "child", "", 5.0, 1.0).unwrap();
        let grandchild = db.create_agent(Some(child), "grandchild", "", 5.0, 1.0).unwrap();
        (db, root, child, grandchild)
    }

    fn inbox(agent_id: i64) -> Inbox {
        Inbox { token: "token".into(), agent_id, name: "w".into(), description: String::new() }
    }

    fn runnable(db: &Db) -> Vec<i64> {
        db.runnable().unwrap().iter().map(|a| a.id).collect()
    }

    #[test]
    fn new_messages_wake_and_open_ones_do_not() {
        let (db, root, child, _) = db();
        assert!(runnable(&db).is_empty());
        let m = db.post(From::Agent(root), Some(child), "hi", &[], &[], &[], &[], None).unwrap();
        db.post(From::Human, Some(root), "hi", &[], &[], &[], &[], None).unwrap();
        assert_eq!(runnable(&db), [root, child]);

        assert_eq!(db.deliver(child, false).unwrap().len(), 1);
        assert_eq!(runnable(&db), [root]);
        assert_eq!(db.deliver(child, true).unwrap().len(), 0);
        assert_eq!(db.deliver(child, false).unwrap().len(), 1); // still unfinished

        assert!(!db.finish(Some(root), m).unwrap()); // someone else's message
        assert!(db.finish(Some(child), m).unwrap());
        assert_eq!(db.deliver(child, false).unwrap().len(), 0);
    }

    #[test]
    fn a_long_queue_is_delivered_in_parts() {
        let (db, root, ..) = db();
        for i in 0..70 {
            db.post(From::Inbox { name: "x".into(), sender: None }, Some(root), &i.to_string(), &[], &[], &[], &[], None).unwrap();
        }
        assert_eq!(db.deliver(root, false).unwrap().len(), 50);
        assert_eq!(db.deliver(root, true).unwrap().len(), 20);
        assert!(runnable(&db).is_empty());
    }

    #[test]
    fn retry_and_stop() {
        let (db, _, child, _) = db();
        db.post(From::Inbox { name: "x".into(), sender: None }, Some(child), "hi", &[], &[], &[], &[], None).unwrap();
        db.retry(child, now() + 100, 1).unwrap();
        assert!(runnable(&db).is_empty()); // waits even though there is a new message
        db.stop(child).unwrap();
        db.retry(child, now(), 1).unwrap();
        assert!(runnable(&db).is_empty());
        db.activate(child).unwrap();
        assert_eq!(runnable(&db), [child]);
        assert_eq!(db.agent(child).unwrap().failures, 0);
    }

    #[test]
    fn agents_wake_after_a_quiet_time() {
        let (db, _, child, _) = db();
        db.set_quiet_at(child, Some(now() + 100)).unwrap();
        assert!(runnable(&db).is_empty());
        db.set_quiet_at(child, Some(now())).unwrap();
        assert_eq!(runnable(&db), [child]);
        db.stop(child).unwrap();
        assert!(runnable(&db).is_empty());
        db.activate(child).unwrap();
        db.begin_run(child).unwrap();
        assert!(runnable(&db).is_empty());
    }

    #[test]
    fn spending_counts_for_all_ancestors() {
        let (db, root, child, grandchild) = db();
        let run = db.begin_run(grandchild).unwrap();
        db.call(run, grandchild, ("m", 1), [0; 4], 4.0).unwrap();
        assert_eq!(db.spent_today(root).unwrap(), 4.0);
        assert!(db.over_budget(grandchild).unwrap().is_none());
        db.set_budget(child, 3.0).unwrap();
        assert_eq!(db.over_budget(grandchild).unwrap().unwrap().id, child);
        assert!(db.over_budget(root).unwrap().is_none());
        assert!(db.claim_budget_notice(child).unwrap());
        assert!(!db.claim_budget_notice(child).unwrap());
        let call = db.create_voice_call(child, None).unwrap();
        db.set_voice_cost(call, 60, 0, 0.5).unwrap();
        assert_eq!(db.spent_today(root).unwrap(), 4.5); // talking counts as well
        db.destroy(child).unwrap();
        assert_eq!(db.spent_today(root).unwrap(), 4.5); // destroying does not refund
    }

    #[test]
    fn destroying_frees_the_name() {
        let (db, root, child, grandchild) = db();
        db.create_inbox(&inbox(grandchild)).unwrap();
        db.post(From::Agent(root), Some(child), "hi", &[], &[], &[], &[], None).unwrap();
        db.destroy(child).unwrap();
        assert!(db.child(root, "child").is_err());
        assert_eq!(db.agent(grandchild).unwrap().state, "destroyed");
        assert!(db.inbox("token").unwrap().is_none());
        // A run that is just being aborted must not leave anything behind.
        assert!(db.create_agent(Some(child), "orphan", "", 1.0, 1.0).is_err());
        assert!(db.create_inbox(&inbox(child)).is_err());
        assert!(runnable(&db).is_empty());
        let again = db.create_agent(Some(root), "child", "", 1.0, 1.0).unwrap();
        assert!(db.search(again, "", &[], 10).unwrap().is_empty()); // not the old child's messages
    }

    #[test]
    fn search_is_limited_to_own_messages() {
        let (db, root, child, grandchild) = db();
        let a = db.post(From::Agent(root), Some(child), "Deploy the thing", &[], &[], &[], &[], None).unwrap();
        let b = db.post(From::Agent(child), Some(grandchild), "deploy it", &[a], &[], &[], &[], None).unwrap();
        let ids = |v: Vec<Message>| v.iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(ids(db.search(child, "deploy", &[], 10).unwrap()), [b, a]);
        assert_eq!(ids(db.search(root, "deploy", &[], 10).unwrap()), [a]);
        assert_eq!(ids(db.search(child, "", &[a], 10).unwrap()), [a]);
        assert!(db.search(root, "", &[b], 10).unwrap().is_empty());
    }

    #[test]
    fn unanswered_messages() {
        let (db, root, child, _) = db();
        let first = db.post(From::Agent(root), None, "a question", &[], &[], &[], &[], None).unwrap();
        let second = db.post(From::Hub, None, "a problem", &[], &[], &[], &[], None).unwrap();
        db.post(From::Human, Some(root), "hi", &[], &[], &[], &[], None).unwrap();
        db.post(From::Agent(root), Some(child), "hi", &[], &[], &[], &[], None).unwrap();
        db.post_outside(root, "call:1", "hi", &[]).unwrap();
        let ids = || db.unanswered().unwrap().iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(ids(), [first, second]);
        assert!(db.finish(None, first).unwrap());
        assert_eq!(ids(), [second]);
        assert!(db.human_calls().unwrap().is_empty());
    }

    #[test]
    fn questions_keep_their_options() {
        let (db, root, ..) = db();
        let q = Question { options: vec!["Yes".into(), "No".into()], multiple: false, urgent: true };
        let asked = db.post(From::Agent(root), None, "Ship it?", &[], &[], &[], &[], Some(&q)).unwrap();
        let news = db.post(From::Agent(root), None, "Shipped.", &[], &[], &[], &[], None).unwrap();
        let m = db.message(asked).unwrap().unwrap();
        assert_eq!((m.text().as_str(), m.question), ("Ship it?\n- Yes\n- No", Some(q)));
        assert!(db.message(news).unwrap().unwrap().question.is_none() && db.message(99).unwrap().is_none());
        assert_eq!(serde_json::from_str::<Question>("{}").unwrap(), Question::default());
    }

    #[test]
    fn a_restart_repeats_interrupted_runs() {
        let (db, _, child, _) = db();
        db.begin_run(child).unwrap();
        db.recover().unwrap();
        assert_eq!(runnable(&db), [child]);
        assert!(db.last_run(child).unwrap().unwrap().0.starts_with("interrupted"));
    }

    #[test]
    fn messages_to_other_hubs_are_only_recorded() {
        let (db, root, child, _) = db();
        let id = db.post_outside(child, "https://other/inbox/x", "hi", &[]).unwrap();
        assert!(db.outbox().unwrap().is_empty()); // not for the human
        assert!(db.human_messages(10, false).unwrap().is_empty());
        assert_eq!(db.search(child, "", &[id], 1).unwrap().len(), 1);
        assert!(db.search(root, "", &[id], 1).unwrap().is_empty());
    }

    #[test]
    fn dreams_are_marked() {
        assert!(include_str!("dream.md").starts_with(DREAM));
        let (db, root, ..) = db();
        let run = |from: From, text: &str| {
            db.post(from, Some(root), text, &[], &[], &[], &[], None).unwrap();
            let run = db.begin_run(root).unwrap();
            db.deliver(root, false).unwrap();
            db.end_run(run, "done").unwrap();
            db.runs(root).unwrap()[0]["dream"] == true
        };
        assert!(!run(From::Human, "Time to dream: not really"));
        assert!(run(From::Hub, include_str!("dream.md")));
        // It is still unfinished, but not new.
        assert!(!run(From::Human, "hi"));
    }

    #[test]
    fn webhooks_become_inboxes() {
        let path = std::env::temp_dir().join(format!("agent-hub-migration-{}.db", std::process::id()));
        std::fs::remove_file(&path).ok();
        let old = include_str!("schema.sql")
            .replace("inboxes", "webhooks")
            .replace("  description TEXT NOT NULL DEFAULT '',", "")
            .lines()
            .filter(|l| !l.contains("to_url TEXT") && !l.contains("dreamed INTEGER") && !l.contains("quiet_at INTEGER") && !l.contains("model_id") && !l.contains("memory_limit") && !l.contains("images TEXT") && !l.contains("files TEXT") && !l.contains("secrets TEXT") && !l.contains("question TEXT") && !l.contains("voice TEXT NOT NULL DEFAULT") && !l.contains("video_"))
            .collect::<Vec<_>>()
            .join("\n");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(&old).unwrap();
        db.execute_batch(
            "INSERT INTO agents (id, name, brief, budget, disk_limit, created_at) VALUES (1, 'root', '', 1, 1, 0);
             INSERT INTO webhooks (token, agent_id, name) VALUES ('t', 1, 'ci');
             INSERT INTO voice_lines (token, agent_id, name, callers, instructions, greeting) VALUES ('v', 1, 'phone', '', '', '');
             INSERT INTO voice (id, url, key, model, voice, price) VALUES (1, '', 'k', 'm', 'nuri', 0.05);
             INSERT INTO voice_calls (agent_id, started_at) VALUES (1, 0);
             INSERT INTO messages (via, to_id, body, created_at) VALUES ('webhook:ci', 1, 'hi', 0);
             INSERT INTO messages (via, to_id, body, created_at) VALUES ('human', 1, '[Spoken in call:12]' || char(10) || 'Human: [hm]', 0);",
        )
        .unwrap();
        drop(db);
        for _ in 0..2 {
            let db = Db::open(&path).unwrap();
            assert_eq!(db.since_dream(1).unwrap(), (0, 0));
            assert_eq!(db.inbox("t").unwrap().unwrap().name, "ci");
            assert_eq!(db.line("v").unwrap().unwrap().voice, "");
            assert_eq!(db.voice().unwrap().unwrap().video_price, 0.02);
            assert_eq!(db.human_calls().unwrap()[0].video_seconds, 0);
            assert_eq!(db.search(1, "", &[1], 1).unwrap()[0].via.as_deref(), Some("inbox:ci"));
            let spoken = &db.search(1, "", &[2], 1).unwrap()[0];
            assert_eq!((spoken.via.as_deref(), spoken.body.as_str()), (Some("human in call:12"), "Human: [hm]"));
            assert!(db.human_messages(10, false).unwrap().is_empty());
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn results_of_tasks_finish_with_the_run() {
        let (db, root, child, _) = db();
        let task = db.create_task(child, child, "sleep 9").unwrap();
        db.create_task(root, child, "true").unwrap();
        assert_eq!(db.tasks(Some(child)).unwrap().len(), 1);
        assert!(db.delete_task(task).unwrap() && !db.delete_task(task).unwrap());
        db.post(From::Task(task), Some(child), "done", &[], &[], &[], &[], None).unwrap();
        db.post(From::Agent(root), Some(child), "hi", &[], &[], &[], &[], None).unwrap();
        db.finish_task_messages(child).unwrap();
        assert_eq!(db.undelivered(child).unwrap(), 2); // not seen yet
        db.deliver(child, true).unwrap();
        db.finish_task_messages(child).unwrap();
        assert_eq!(db.open_count(child).unwrap(), 1);
        db.destroy(root).unwrap();
        assert!(db.tasks(None).unwrap().is_empty());
    }

    #[test]
    fn there_is_always_a_default_model() {
        let (db, root, ..) = db();
        let provider = Provider { id: 0, name: "p".into(), url: String::new(), key: "k".into(), enabled: true, key_at: None };
        let p = db.save_provider(&provider).unwrap();
        let price = Price { input: 1.0, cache_read: 1.0, cache_write: 1.0, output: 1.0 };
        let model = |id, name: &str, enabled| Model {
            id, provider_id: p, name: name.into(), api_name: name.into(), description: String::new(), price,
            effort: String::new(), context_limit: 50_000, enabled, is_default: false,
        };
        let a = db.save_model(&model(0, "a", true)).unwrap();
        let b = db.save_model(&model(0, "b", false)).unwrap();
        assert!(db.model(a).unwrap().is_default && !db.model(b).unwrap().is_default);
        assert!(db.save_model(&model(0, "a", true)).is_err()); // the name is taken
        assert!(db.set_default_model(b).is_err()); // not enabled
        assert!(db.save_model(&model(a, "a", false)).is_err() && db.delete_model(a).is_err());
        assert!(db.save_provider(&Provider { id: p, enabled: false, ..provider.clone() }).is_err());
        assert!(db.model(a).unwrap().enabled && db.provider(p).unwrap().enabled);
        db.save_model(&model(b, "c", true)).unwrap();
        db.set_default_model(b).unwrap();
        db.delete_model(a).unwrap();
        assert_eq!(db.models().unwrap().iter().map(|m| (&*m.name, m.is_default)).collect::<Vec<_>>(), [("c", true)]);
        db.save_provider(&Provider { id: p, name: "q".into(), key: String::new(), ..provider }).unwrap();
        assert_eq!(db.provider(p).unwrap().key, "k");

        // Only another key is a new one.
        db.exec("UPDATE providers SET key_at = 5", []).unwrap();
        assert!(db.claim_key_notice(p).unwrap() && !db.claim_key_notice(p).unwrap());
        for (key, new) in [("", false), ("k", false), ("k2", true)] {
            db.save_provider(&Provider { key: key.into(), ..db.provider(p).unwrap() }).unwrap();
            assert_eq!(db.provider(p).unwrap().key_at != Some(5), new);
            assert_eq!(db.claim_key_notice(p).unwrap(), new);
        }
        db.retry(root, now() + 300, 0).unwrap();
        db.delete_provider(p).unwrap();
        assert!(db.models().unwrap().is_empty());
        assert_eq!(runnable(&db), [root]);
    }
}
