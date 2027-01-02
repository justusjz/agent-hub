//! The tools every agent has. All of them act on behalf of one agent, `me`.

use crate::{
    Hub,
    db::{Agent, From, Inbox, Question},
    docker, files, images, models, secrets, voice,
};
use anthropic::types::beta::messages::{BetaTool, BetaToolInputSchema};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::sync::Arc;

/// Answers that a question can offer.
const MAX_OPTIONS: usize = 8;

pub fn definitions() -> Vec<BetaTool> {
    let list = [
        (
            "bash",
            "Run a bash script in your container, or in the container of a descendant. Every call starts a new shell \
             in the home directory. Returns stdout and stderr together. A command that takes longer than 5 seconds continues \
             in the background, and you get a message when it ends. Several calls in one reply run at the same time, \
             so put commands that depend on each other into one call.",
            json!({
                "command": {"type": "string"},
                "agent": {"type": "string", "description": "Run in this descendant's container instead of yours, e.g. \"clickup\" or \"clickup/worker\"."},
            }),
            vec!["command"],
        ),
        (
            "wait",
            "Wait until a new message arrives. The end of a background task is one too. If this could take more than a \
             few minutes, end the run instead: any message wakes you again, and waiting long costs extra.",
            json!({"timeout": {"type": "integer", "description": "Wait at most this many seconds, up to 3600. Default 3600."}}),
            vec![],
        ),
        (
            "view_image",
            "Look at an image file (PNG, JPEG, GIF or WebP), such as a screenshot, in your container or in that of a \
             descendant. Large images are shrunk, so small text may become unreadable: then look at a region. An image costs up \
             to 1600 tokens. Secrets in images are not hidden.",
            json!({
                "path": {"type": "string"},
                "region": {"type": "array", "items": {"type": "integer"}, "description": "Show only this part: [x, y, width, height] in pixels of the original image."},
                "agent": {"type": "string", "description": "Path of a descendant, such as \"child\" or \"child/grandchild\"."},
            }),
            vec!["path"],
        ),
        (
            "create_agent",
            "Create a child agent with its own container and memory. It starts when you post it a message.",
            json!({
                "name": {"type": "string", "description": "Lowercase letters, digits and dashes."},
                "brief": {"type": "string", "description": "What the agent is permanently responsible for. Shown to it in every run."},
                "daily_budget": {"type": "number", "description": "USD per day, including its own children. Leave out for the default."},
                "model": {"type": "string", "description": "One of the listed models. Leave out for the default."},
            }),
            vec!["name", "brief"],
        ),
        (
            "configure_agent",
            "Change a child's daily budget, disk limit, RAM limit or model. If its budget ran out, it continues right away. A new model \
             is used from its next run on.",
            json!({
                "name": {"type": "string"},
                "daily_budget": {"type": "number", "description": "USD per day, including its own children."},
                "disk": {"type": "number", "description": "GB for its home directory and installed packages."},
                "memory": {"type": "number", "description": "GB of RAM for its container. Applies right away."},
                "model": {"type": "string", "description": "One of the listed models, or \"default\"."},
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
            "Post a message to your parent, a child, or any inbox whose URL you have. This is the only way to tell anyone anything: \
             other text you write is not seen by anybody. Wakes the recipient. A child that \
             was stopped is started again. Returns the message's number.",
            json!({
                "to": {"type": "string", "description": "\"parent\", the name of a child, the URL of an inbox, or a voice call in progress, e.g. \"call:7\", whose caller hears it."},
                "body": {"type": "string"},
                "refs": {"type": "array", "items": {"type": "integer"}, "description": "Numbers of related messages."},
                "images": {"type": "array", "items": {"type": "string"}, "description": "Paths of image files in your container, up to 5, which the recipient sees. Not for inboxes and calls."},
                "files": {"type": "array", "items": {"type": "string"}, "description": format!("Paths of other files or whole folders in your container, up to {} with {} MB each. The recipient gets copies. Not for inboxes and calls.", files::MAX_ATTACHED, files::MAX_SIZE >> 20)},
                "secrets": {"type": "array", "items": {"type": "string"}, "description": "Names of files in your ~/secrets, up to 10. The recipient gets copies in its ~/secrets, and nobody sees the values. Only for your parent and your children, not for the human."},
                "question": {
                    "type": "object",
                    "description": "Only from root to the human: this is a question, which waits until it is answered. One message for each question. Leave it out for everything that needs no answer.",
                    "properties": {
                        "options": {"type": "array", "items": {"type": "string"}, "description": format!("Short answers to choose from, up to {MAX_OPTIONS}, the one you recommend first. The human can always write something else, so don't add \"other\". Leave out if there is nothing to choose from.")},
                        "multiple": {"type": "boolean", "description": "More than one option can be chosen."},
                        "urgent": {"type": "boolean", "description": "Show it before all other questions, because something important cannot continue without it."},
                    },
                },
                "silent": {"type": "boolean", "description": "Only for calls: the voice should know this, but not say it now."},
            }),
            vec!["to", "body"],
        ),
        (
            "finish_messages",
            "Mark messages to you as finished. They will not be shown to you again. The root agent can also give the numbers \
             of messages to the human, to take them off the human's screen: once they are dealt with, for example in a call, or when they are outdated.",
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
            "create_inbox",
            "Create an inbox: a URL that turns everything posted to it into a message to you. Give the URL to whoever \
             should be able to reach you, whether an agent, a program or an outside service.",
            json!({
                "name": {"type": "string", "description": "Tells you where a message came from. Lowercase letters, digits and dashes."},
                "description": {"type": "string", "description": "A note to yourself: who has the URL and what for."},
            }),
            vec!["name", "description"],
        ),
        (
            "create_voice_line",
            "Create a voice line: a URL for WebRTC calls, with which people can talk to you. A voice model speaks with them, and \
             you get what was said as text. Give the URL to a program that connects a microphone, a phone or a meeting to it.",
            json!({
                "name": {"type": "string", "description": "Lowercase letters, digits and dashes."},
                "callers": {"type": "string", "description": "A note to yourself, shown with everything said on this line: who has the URL, what for, and how far you trust whoever speaks there."},
                "instructions": {"type": "string", "description": "What the voice should know and how it should behave, e.g. who it speaks for, when to ask you and when to be quiet. Callers may get to know it."},
                "greeting": {"type": "string", "description": "What the voice says first. Leave out if it should wait until somebody speaks."},
                "update_minutes": {"type": "integer", "description": "Also get what was said every so many minutes, e.g. for taking notes. Each update wakes you, which costs money. Leave out to get only what the voice needs you for, and the rest at the end."},
                "voice": {"type": "string", "description": format!("How it sounds. Every voice speaks all languages, but is a native speaker of one, so choose by the callers' language. {}. Leave out for the one that the human has chosen.", voice::VOICES.map(|(language, names)| format!("{language}: {names}")).join("; "))},
            }),
            vec!["name", "callers", "instructions"],
        ),
        ("delete_voice_line", "Delete one of your voice lines. Its URL stops working and its calls end.", json!({"name": {"type": "string"}}), vec!["name"]),
        ("delete_inbox", "Delete one of your inboxes. Its URL stops working.", json!({"name": {"type": "string"}}), vec!["name"]),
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
    agent: Option<String>,
}

#[derive(Deserialize)]
struct CreateAgent {
    name: String,
    brief: String,
    daily_budget: Option<f64>,
    model: Option<String>,
}

#[derive(Deserialize)]
struct ConfigureAgent {
    name: String,
    daily_budget: Option<f64>,
    disk: Option<f64>,
    memory: Option<f64>,
    model: Option<String>,
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
struct Wait {
    timeout: Option<u64>,
}

#[derive(Deserialize)]
struct CreateInbox {
    name: String,
    description: String,
}

#[derive(Deserialize)]
struct CreateVoiceLine {
    name: String,
    callers: String,
    instructions: String,
    #[serde(default)]
    greeting: String,
    update_minutes: Option<i64>,
    #[serde(default)]
    voice: String,
}

#[derive(Deserialize)]
struct Post {
    to: String,
    body: String,
    #[serde(default)]
    refs: Vec<i64>,
    #[serde(default)]
    images: Vec<String>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    secrets: Vec<String>,
    #[serde(default)]
    silent: bool,
    question: Option<Question>,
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

pub fn parse<T: DeserializeOwned>(input: Value) -> Result<T> {
    Ok(serde_json::from_value(input)?)
}

fn check_name(name: &str) -> Result<()> {
    let ok = (1..=40).contains(&name.len())
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    ensure!(ok, "invalid name {name:?}: use up to 40 lowercase letters, digits and dashes");
    Ok(())
}

pub async fn run(hub: &Arc<Hub>, me: &Agent, tool: &str, input: Value) -> Result<String> {
    let db = &hub.db;
    match tool {
        "bash" => {
            let i: Bash = parse(input)?;
            let target = descendant(hub, me, i.agent.as_deref())?;
            crate::task::run(hub, me, &target, i.command).await
        }
        "wait" => {
            let i: Wait = parse(input)?;
            let secs = i.timeout.unwrap_or(3600).clamp(1, 3600);
            let tasks = running_tasks(hub, me.id)?;
            ensure!(!tasks.is_empty() || i.timeout.is_some(), "nothing is running, so end the run or set a timeout");
            Ok(match hub.wait_for_message(me.id, secs).await? {
                true => "A message arrived.".into(),
                false => format!("No message in {secs} seconds. Running tasks:\n{}", if tasks.is_empty() { "(none)" } else { &tasks }),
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
            let model = i.model.as_deref().map_or(Ok(None), |name| models::named(hub, name))?;
            let child = db.agent(db.create_agent(Some(me.id), &i.name, &i.brief, budget, hub.cfg.agent_disk)?)?;
            db.set_model(child.id, model)?;
            docker::ensure(hub, &child).await?;
            Ok(format!("Created {:?} with a budget of ${budget:.2} per day. Post it a message to start it.", i.name))
        }
        "configure_agent" => {
            let i: ConfigureAgent = parse(input)?;
            let child = db.child(me.id, &i.name)?;
            let limits = [i.daily_budget, i.disk, i.memory];
            ensure!(i.model.is_some() || limits.iter().any(Option::is_some), "give a daily_budget, disk, memory or model");
            ensure!(limits.iter().flatten().all(|x| *x > 0.0), "limits must be positive");
            if let Some(gb) = i.memory {
                docker::set_memory(hub, child.id, Some(gb)).await?;
            }
            if let Some(name) = &i.model {
                db.set_model(child.id, models::named(hub, name)?)?;
                hub.wake.notify_one();
            }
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
            if let Some(q) = &i.question {
                ensure!(me.parent_id.is_none() && i.to == "parent", "only root can use `question`, and only for the human. Ask others in the body");
                ensure!(q.options.len() <= MAX_OPTIONS, "a question can have up to {MAX_OPTIONS} options");
                ensure!(q.options.iter().all(|o| !o.trim().is_empty() && o.chars().count() <= 200), "every option needs 1 to 200 characters");
            }
            if i.to.starts_with("http://") || i.to.starts_with("https://") {
                ensure!(i.images.is_empty() && i.files.is_empty() && i.secrets.is_empty(), "images, files and secrets can only be sent to your parent and your children");
                return post_to_url(hub, me, &i).await;
            }
            if let Some(call) = i.to.strip_prefix("call:") {
                ensure!(i.images.is_empty() && i.files.is_empty() && i.secrets.is_empty(), "images, files and secrets cannot be sent to a call");
                let call = call.parse().with_context(|| format!("there is no {:?}", i.to))?;
                voice::answer(hub, me.id, call, &i.body, &i.refs, i.silent)?;
                let id = db.post_outside(me.id, &i.to, &i.body, &i.refs)?;
                return Ok(format!("Posted as #{id}. The voice {}.", if i.silent { "knows it now" } else { "is saying it" }));
            }
            let to = match i.to.as_str() {
                "parent" => me.parent_id,
                name => Some(db.child(me.id, name)?.id),
            };
            ensure!(i.images.len() <= images::MAX_ATTACHED, "a message can have up to {} images", images::MAX_ATTACHED);
            ensure!(i.files.len() <= files::MAX_ATTACHED, "a message can have up to {} files", files::MAX_ATTACHED);
            ensure!(i.secrets.is_empty() || to.is_some(), "secrets cannot be sent to the human");
            let values = secrets::take(hub, me, &i.secrets)?;
            let mut files = vec![];
            for path in &i.files {
                files.push(files::take(hub, me, path, to.is_none()).await.with_context(|| path.clone())?);
            }
            let mut pictures = vec![];
            for path in &i.images {
                pictures.push(docker::read_file(hub, me, path, images::MAX_UPLOAD).await.with_context(|| path.clone())?);
            }
            let images = images::store(hub, to, pictures).await?;
            files::deliver(hub, to, &files).await?;
            let secrets = match to {
                Some(to) => secrets::deliver(hub, &db.agent(to)?, &values).await?,
                None => vec![],
            };
            let id = hub.post_with(From::Agent(me.id), to, &i.body, &i.refs, &images, &files, &secrets, i.question.as_ref())?;
            Ok(format!("Posted as #{id}."))
        }
        "finish_messages" => {
            let i: Ids = parse(input)?;
            let mut unknown = vec![];
            for id in i.ids {
                // Root knows from calls what the human has answered.
                if !db.finish(Some(me.id), id)? && !(me.parent_id.is_none() && db.finish(None, id)?) {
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
        "create_inbox" => {
            let i: CreateInbox = parse(input)?;
            check_name(&i.name)?;
            ensure!(!db.inboxes(me.id)?.iter().any(|x| x.name == i.name), "you already have an inbox named {:?}", i.name);
            let token = crate::random_token();
            let inbox = Inbox { token, agent_id: me.id, name: i.name, description: i.description };
            db.create_inbox(&inbox)?;
            Ok(inbox_urls(hub, &inbox))
        }
        "create_voice_line" => {
            let i: CreateVoiceLine = parse(input)?;
            check_name(&i.name)?;
            let settings = db.voice()?.context("voice is not set up. The human can do that in the web UI, on the page Models")?;
            // Otherwise it would only turn out when somebody calls. The human may know newer ones.
            let known = i.voice.is_empty() || i.voice == settings.voice || voice::VOICES.iter().any(|(_, names)| names.split(' ').any(|n| n == i.voice));
            ensure!(known, "there is no voice {:?}", i.voice);
            ensure!(!db.lines(me.id)?.iter().any(|x| x.name == i.name), "you already have a voice line named {:?}", i.name);
            ensure!(i.instructions.len() + i.greeting.len() <= 20_000, "the instructions are too long");
            ensure!(i.update_minutes.is_none_or(|m| (1..=600).contains(&m)), "update_minutes must be between 1 and 600");
            let line = voice::Line {
                token: crate::random_token(),
                agent_id: me.id,
                name: i.name,
                callers: i.callers,
                instructions: i.instructions,
                greeting: i.greeting,
                update_minutes: i.update_minutes,
                voice: i.voice,
            };
            db.create_line(&line)?;
            Ok(voice::urls(hub, &line))
        }
        "delete_voice_line" => {
            let i: Name = parse(input)?;
            ensure!(db.delete_line(me.id, &i.name)?, "you have no voice line named {:?}", i.name);
            Ok("Deleted.".into())
        }
        "delete_inbox" => {
            let i: Name = parse(input)?;
            ensure!(db.delete_inbox(me.id, &i.name)?, "you have no inbox named {:?}", i.name);
            Ok("Deleted.".into())
        }
        _ => bail!("there is no tool named {tool:?}"),
    }
}

pub fn inbox_urls(hub: &Hub, i: &Inbox) -> String {
    let token = &i.token;
    format!("internal: {}/inbox/{token}\npublic: {}/inbox/{token}", hub.cfg.internal_url, hub.cfg.public_url)
}

/// The agent with this path below `me`, or `me`.
pub fn descendant(hub: &Hub, me: &Agent, path: Option<&str>) -> Result<Agent> {
    let mut agent = me.clone();
    for name in path.iter().flat_map(|path| path.split('/')) {
        agent = hub.db.child(agent.id, name)?;
    }
    Ok(agent)
}

async fn post_to_url(hub: &Hub, me: &Agent, p: &Post) -> Result<String> {
    let here = [&hub.cfg.internal_url, &hub.cfg.public_url];
    if let Some(token) = here.iter().find_map(|url| p.to.strip_prefix(url.as_str())?.strip_prefix("/inbox/")) {
        let inbox = hub.db.inbox(token)?.context("this inbox does not exist any more")?;
        ensure!(inbox.agent_id != me.id, "this is your own inbox");
        let id = hub.post_to_inbox(&inbox, Some(me.id), &p.body, &p.refs)?;
        let waits = if hub.db.agent(inbox.agent_id)?.state == "stopped" { " Its owner is stopped at the moment." } else { "" };
        return Ok(format!("Posted as #{id}.{waits}"));
    }
    // From the agent's container, because the hub can reach things that agents must not.
    let id = hub.db.post_outside(me.id, &p.to, &p.body, &p.refs)?;
    let quote = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let body = crate::with_numbers(id, &p.refs, &p.body);
    let script = format!("printf %s {} | curl -sS --fail-with-body -m 10 --data-binary @- {}", quote(&body), quote(&p.to));
    match docker::bash(hub, me, &script, 15).await {
        Ok((out, 0)) => Ok(format!("Posted as #{id}. The other side answered: {out}")),
        result => {
            hub.db.delete_message(id)?;
            bail!("not delivered: {}", result?.0)
        }
    }
}

/// One line per background task.
pub fn running_tasks(hub: &Hub, agent: i64) -> Result<String> {
    let mut lines = vec![];
    for t in hub.db.tasks(Some(agent))? {
        let place = if t.place_id == agent { String::new() } else { format!(" in {:?}", hub.db.path(t.place_id)?.join("/")) };
        let command: String = t.command.chars().take(200).collect();
        lines.push(format!("task {}{place}, for {} seconds: {command}", t.id, crate::db::now() - t.started_at));
    }
    Ok(lines.join("\n"))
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
            "{}: {state}, model {}, {} open messages, ${:.2} of ${:.2} spent today, {:.2} of {} GB disk, {} GB RAM, {last}",
            hub.db.path(a.id)?[above..].join("/"),
            models::of(hub, a)?.map_or("none".into(), |(m, _)| m.name),
            hub.db.open_count(a.id)?,
            hub.db.spent_today(a.id)?,
            a.budget,
            hub.disk_used(a.id),
            a.disk_limit,
            hub.memory_limit(a),
        ));
    }
    Ok(lines.join("\n"))
}
