//! The tools every agent has. All of them act on behalf of one agent, `me`.

use crate::{
    Hub,
    db::{Agent, From},
    docker,
};
use anthropic::types::beta::messages::{BetaTool, BetaToolInputSchema};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

pub fn definitions() -> Vec<BetaTool> {
    let list = [
        (
            "bash",
            "Run a bash script in your container, or in the container of a descendant. Every call starts a new shell \
             in the home directory. Returns stdout and stderr together. You see no new messages while it runs.",
            json!({
                "command": {"type": "string"},
                "timeout": {"type": "integer", "description": "Seconds, 1 to 600. Default 120."},
                "agent": {"type": "string", "description": "Run in this descendant's container instead of yours, e.g. \"clickup\" or \"clickup/worker\"."},
            }),
            vec!["command"],
        ),
        (
            "create_agent",
            "Create a child agent with its own container and memory. It starts when you post it a message.",
            json!({
                "name": {"type": "string", "description": "Lowercase letters, digits and dashes."},
                "brief": {"type": "string", "description": "What the agent is permanently responsible for. Shown to it in every run."},
                "daily_budget": {"type": "number", "description": "USD per day, including its own children. Leave out for the default."},
            }),
            vec!["name", "brief"],
        ),
        (
            "set_limits",
            "Change a child's daily budget, disk limit or both. If its budget ran out, it continues right away.",
            json!({
                "name": {"type": "string"},
                "daily_budget": {"type": "number", "description": "USD per day, including its own children."},
                "disk": {"type": "number", "description": "GB for its home directory and installed packages."},
            }),
            vec!["name"],
        ),
        (
            "destroy_agent",
            "Permanently destroy a child and all its descendants, with their containers. Their unfinished messages are \
             dropped and their files are no longer reachable for you, so copy what you need first.",
            json!({"name": {"type": "string"}}),
            vec!["name"],
        ),
        ("list_agents", "Show all your descendants with their state, open messages, spending and disk usage.", json!({}), vec![]),
        (
            "post_message",
            "Post a message to your parent or a child. Wakes it, and starts it again if it was stopped. \
             Returns the message's number.",
            json!({
                "to": {"type": "string", "description": "\"parent\" or the name of a child."},
                "body": {"type": "string"},
                "refs": {"type": "array", "items": {"type": "integer"}, "description": "Numbers of related messages."},
            }),
            vec!["to", "body"],
        ),
        (
            "finish_messages",
            "Mark messages to you as finished. They will not be shown to you again.",
            json!({"ids": {"type": "array", "items": {"type": "integer"}}}),
            vec!["ids"],
        ),
        (
            "search_messages",
            "Look up messages you sent or received, finished ones included, newest first.",
            json!({
                "text": {"type": "string", "description": "Only messages containing this text."},
                "ids": {"type": "array", "items": {"type": "integer"}, "description": "Only messages with these numbers."},
                "limit": {"type": "integer", "description": "Default 20."},
            }),
            vec![],
        ),
        (
            "create_webhook",
            "Create a URL that turns every POST to it into a message to you.",
            json!({"name": {"type": "string", "description": "Tells you where a message came from. Lowercase letters, digits and dashes."}}),
            vec!["name"],
        ),
        ("delete_webhook", "Delete one of your webhooks.", json!({"name": {"type": "string"}}), vec!["name"]),
    ];
    list.into_iter()
        .map(|(name, description, properties, required)| {
            let schema = json!({"type": "object", "properties": properties, "required": required});
            BetaTool::new(name, BetaToolInputSchema::try_from(schema).expect("valid schema")).description(description)
        })
        .collect()
}

#[derive(Deserialize)]
struct Bash {
    command: String,
    timeout: Option<u64>,
    agent: Option<String>,
}

#[derive(Deserialize)]
struct CreateAgent {
    name: String,
    brief: String,
    daily_budget: Option<f64>,
}

#[derive(Deserialize)]
struct SetLimits {
    name: String,
    daily_budget: Option<f64>,
    disk: Option<f64>,
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
struct Post {
    to: String,
    body: String,
    #[serde(default)]
    refs: Vec<i64>,
}

#[derive(Deserialize)]
struct Ids {
    ids: Vec<i64>,
}

#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    text: String,
    #[serde(default)]
    ids: Vec<i64>,
    limit: Option<i64>,
}

fn parse<T: DeserializeOwned>(input: Value) -> Result<T> {
    Ok(serde_json::from_value(input)?)
}

fn check_name(name: &str) -> Result<()> {
    let ok = (1..=40).contains(&name.len())
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    ensure!(ok, "invalid name {name:?}: use up to 40 lowercase letters, digits and dashes");
    Ok(())
}

pub async fn run(hub: &Hub, me: &Agent, tool: &str, input: Value) -> Result<String> {
    let db = &hub.db;
    match tool {
        "bash" => {
            let i: Bash = parse(input)?;
            let mut target = me.clone();
            for name in i.agent.iter().flat_map(|path| path.split('/')) {
                target = db.child(target.id, name)?;
            }
            let secs = i.timeout.unwrap_or(120).clamp(1, 600);
            let (out, code) = docker::bash(hub, &target, &i.command, secs).await?;
            Ok(match code {
                0 if out.is_empty() => "(no output)".into(),
                0 => out,
                124 | 137 => format!("{out}\n[killed after {secs} seconds, or out of memory]"),
                _ => format!("{out}\n[exit code {code}]"),
            })
        }
        "create_agent" => {
            let i: CreateAgent = parse(input)?;
            check_name(&i.name)?;
            ensure!(i.name != "parent", "\"parent\" always means your own parent");
            ensure!(db.child(me.id, &i.name).is_err(), "you already have a child named {:?}", i.name);
            ensure!(db.agents()?.len() < hub.cfg.max_agents, "the limit of {} agents is reached", hub.cfg.max_agents);
            let budget = i.daily_budget.unwrap_or(hub.cfg.agent_budget);
            ensure!(budget > 0.0, "daily_budget must be positive");
            let child = db.agent(db.create_agent(Some(me.id), &i.name, &i.brief, budget, hub.cfg.agent_disk)?)?;
            docker::ensure(hub, &child).await?;
            Ok(format!("Created {:?} with a budget of ${budget:.2} per day. Post it a message to start it.", i.name))
        }
        "set_limits" => {
            let i: SetLimits = parse(input)?;
            let child = db.child(me.id, &i.name)?;
            ensure!(i.daily_budget.is_some() || i.disk.is_some(), "give a daily_budget or a disk limit");
            ensure!(i.daily_budget.into_iter().chain(i.disk).all(|x| x > 0.0), "limits must be positive");
            if let Some(gb) = i.disk {
                db.set_disk_limit(child.id, gb)?;
            }
            if let Some(budget) = i.daily_budget {
                db.set_budget(child.id, budget)?;
                hub.wake.notify_one();
            }
            Ok("Done.".into())
        }
        "destroy_agent" => {
            let i: Name = parse(input)?;
            hub.destroy(&db.child(me.id, &i.name)?).await?;
            Ok("Destroyed.".into())
        }
        "list_agents" => {
            let list = overview(hub, me.id)?;
            Ok(if list.is_empty() { "You have no children.".into() } else { list })
        }
        "post_message" => {
            let i: Post = parse(input)?;
            ensure!(!i.body.trim().is_empty(), "the message is empty");
            let to = match i.to.as_str() {
                "parent" => me.parent_id,
                name => Some(db.child(me.id, name)?.id),
            };
            let id = hub.post(From::Agent(me.id), to, &i.body, &i.refs)?;
            Ok(format!("Posted as #{id}."))
        }
        "finish_messages" => {
            let i: Ids = parse(input)?;
            let mut unknown = vec![];
            for id in i.ids {
                if !db.finish(Some(me.id), id)? {
                    unknown.push(id);
                }
            }
            ensure!(unknown.is_empty(), "these are not messages to you: {unknown:?} (the others are finished)");
            Ok("Finished.".into())
        }
        "search_messages" => {
            let i: Search = parse(input)?;
            let found = db.search(me.id, &i.text, &i.ids, i.limit.unwrap_or(20).clamp(1, 100))?;
            if found.is_empty() {
                return Ok("Nothing found.".into());
            }
            let all: Result<Vec<_>> = found.iter().map(|m| hub.render(me, m)).collect();
            Ok(all?.join("\n"))
        }
        "create_webhook" => {
            let i: Name = parse(input)?;
            check_name(&i.name)?;
            ensure!(!db.webhooks(me.id)?.iter().any(|w| w.0 == i.name), "you already have a webhook named {:?}", i.name);
            let token = crate::random_token();
            db.create_webhook(me.id, &i.name, &token)?;
            Ok(webhook_urls(hub, &token))
        }
        "delete_webhook" => {
            let i: Name = parse(input)?;
            ensure!(db.delete_webhook(me.id, &i.name)?, "you have no webhook named {:?}", i.name);
            Ok("Deleted.".into())
        }
        _ => bail!("there is no tool named {tool:?}"),
    }
}

pub fn webhook_urls(hub: &Hub, token: &str) -> String {
    format!("internal: {}/hook/{token}\npublic: {}/hook/{token}", hub.cfg.internal_url, hub.cfg.public_url)
}

/// One line per descendant.
pub fn overview(hub: &Hub, id: i64) -> Result<String> {
    let mut lines = vec![];
    let above = hub.db.path(id)?.len();
    for a in hub.db.subtree(id)?.iter().filter(|a| a.id != id) {
        let state = if hub.is_running(a.id) { "running" } else if a.state == "stopped" { "stopped" } else { "idle" };
        let last = match hub.db.last_run(a.id)? {
            Some((outcome, at)) => format!("last run ended {}: {outcome}", crate::time(at)),
            None => "never ran".into(),
        };
        lines.push(format!(
            "{}: {state}, {} open messages, ${:.2} of ${:.2} spent today, {:.2} of {} GB disk, {last}",
            hub.db.path(a.id)?[above..].join("/"),
            hub.db.open_count(a.id)?,
            hub.db.spent_today(a.id)?,
            a.budget,
            hub.disk_used(a.id),
            a.disk_limit,
        ));
    }
    Ok(lines.join("\n"))
}
