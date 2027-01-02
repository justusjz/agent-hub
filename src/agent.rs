//! One run of an agent: from being woken to having nothing left to say.

use crate::{
    Hub,
    db::{Agent, Message},
    docker, images,
    log::Log,
    models::{self, MAX_TOKENS, Model},
    notes::MEMORY_SHOWN,
    secrets, tools, voice,
};
use anthropic::{
    ApiErrorKind, CallError,
    error::ErrorCode,
    types::beta::messages::{BetaContentBlock, BetaContentBlockParam, BetaMessage, BetaMessageParam, BetaStopReason},
};
use anyhow::{Result, anyhow};
use std::sync::Arc;

/// How much of the conversation with the human root sees in every run: messages, characters of all together and of each.
const RECENT: (i64, usize, usize) = (60, 40_000, 3000);

/// How a run ended.
pub enum Outcome {
    Done,
    /// The context was nearly full. The agent saved its state and continues in a fresh run.
    ContextFull,
    /// The daily budget of this agent, or of the given ancestor, is used up.
    OverBudget(Agent),
    /// The model API does not work, which is not the agent's fault. With the provider's id and name.
    ApiDown(i64, String, String),
    /// No model is set up or enabled.
    NoModel,
}

pub async fn run(hub: Arc<Hub>, me: Agent, run: i64) -> Result<Outcome> {
    // Before touching anything: a run without budget must not mark messages as delivered.
    if let Some(a) = hub.db.over_budget(me.id)? {
        return Ok(Outcome::OverBudget(a));
    }
    let Some((model, provider)) = models::of(&hub, &me)? else { return Ok(Outcome::NoModel) };
    let api = provider.client()?;
    docker::ensure(&hub, &me).await?;
    let mut images = 0;
    let (first, messages) = context(&hub, &me, &model).await?;
    let mut first = vec![BetaContentBlockParam::text(secrets::hide(&hub, me.id, first)?)];
    first.extend(images::of_new(&hub, &messages, &mut images).await?);
    let log = Log::create(&hub, me.id, run)?;
    log.add("hub", &first)?;

    let mut params = model.request(&provider, BetaMessageParam::user(first))?;
    let mut cut_off = 0;
    let mut context_full = false;
    loop {
        if let Some(a) = hub.db.over_budget(me.id)? {
            return Ok(Outcome::OverBudget(a));
        }
        let mut reply = match api.beta().messages().create(&params).await {
            Ok(reply) => reply,
            Err(e) if is_outage(&e) => return Ok(Outcome::ApiDown(provider.id, provider.name, e.to_string())),
            Err(e) => return Err(e.into()),
        };
        hub.api_down.lock().unwrap().remove(&provider.id);
        let used = record(&hub, &me, run, &model, &reply)?;
        log.add("agent", &reply.content)?;
        // The API sends empty text blocks but does not accept them.
        reply.content.retain(|b| !matches!(b, BetaContentBlock::Text(t) if t.text.is_empty()));

        // What the model sees next. The conversation only ever grows, because the API
        // rejects thinking blocks when anything before them was changed.
        let mut next: Vec<BetaContentBlockParam> = vec![];
        let mut finished = false;
        match reply.stop_reason.clone() {
            Some(BetaStopReason::ToolUse) => {
                let calls: Vec<_> = reply.tool_uses().collect();
                // Commands next to each other run at the same time. Everything else runs in order,
                // because creating an agent and posting to it often come together.
                for group in calls.chunk_by(|a, b| a.name == "bash" && b.name == "bash") {
                    images += group.iter().filter(|c| c.name == "view_image").count();
                    let results = group.iter().map(|call| async {
                        let input = serde_json::to_value(&call.input)?;
                        if call.name == "view_image" {
                            let result = if images <= images::MAX_COUNT {
                                images::view(&hub, &me, input).await
                            } else {
                                Err(anyhow!("you can look at {} images in one run. Save what you know, and end the run", images::MAX_COUNT))
                            };
                            return Ok(match result {
                                Ok((image, text)) => call.result(images::content(image, secrets::hide(&hub, me.id, text)?)).into(),
                                Err(e) => call.error_result(secrets::hide(&hub, me.id, format!("{e:#}"))?).into(),
                            });
                        }
                        anyhow::Ok(match tools::run(&hub, &me, &call.name, input).await {
                            Ok(text) => call.result(secrets::hide(&hub, me.id, text)?).into(),
                            Err(e) => call.error_result(secrets::hide(&hub, me.id, format!("{e:#}"))?).into(),
                        })
                    });
                    next.extend(futures_util::future::try_join_all(results).await?);
                }
                params = params.add_message(reply);
            }
            Some(BetaStopReason::EndTurn | BetaStopReason::StopSequence) => {
                finished = true;
                if !reply.content.is_empty() {
                    params = params.add_message(reply);
                }
            }
            Some(BetaStopReason::MaxTokens) => {
                // The reply may end in half a tool call, so it is dropped.
                cut_off += 1;
                if cut_off == 3 {
                    return Err(anyhow!("three replies were longer than {MAX_TOKENS} tokens"));
                }
                next.push(BetaContentBlockParam::text(
                    "[hub] Your reply was too long and was cut off and discarded. Take smaller steps.",
                ));
            }
            other => return Err(anyhow!("the model stopped with {other:?}: {:?}", reply.stop_details)),
        }

        if finished && context_full {
            return Ok(Outcome::ContextFull);
        }
        let new = hub.db.deliver(me.id, true)?;
        if finished && new.is_empty() {
            return Ok(Outcome::Done);
        }
        for m in &new {
            let text = secrets::hide(&hub, me.id, format!("New message:\n{}", hub.render(&me, m)?))?;
            next.push(BetaContentBlockParam::text(text));
        }
        next.extend(images::of_new(&hub, &new, &mut images).await?);
        if used > model.context_limit * 5 / 4 {
            return Ok(Outcome::ContextFull);
        }
        if used > model.context_limit && !context_full {
            context_full = true;
            next.push(BetaContentBlockParam::text(
                "[hub] Your context is nearly full. Write what you need to continue to ~/MEMORY.md now, then end the \
                 run by replying without a tool call. You will be woken again right away with a fresh context.",
            ));
        }
        log.add("hub", &next)?;
        params = params.add_message(BetaMessageParam::user(next));
    }
}

/// Everything an agent knows when it wakes up.
/// What an agent sees first, and the messages in it.
async fn context(hub: &Hub, me: &Agent, model: &Model) -> Result<(String, Vec<Message>)> {
    let db = &hub.db;
    // Read inside the container: on the host, MEMORY.md could be a symlink to the hub's own files.
    let script = format!("head -c 10M MEMORY.md 2>/dev/null | wc -c; head -c {MEMORY_SHOWN} MEMORY.md 2>/dev/null");
    let (out, _) = docker::bash(hub, me, &script, 20).await?;
    let (size, memory) = out.split_once('\n').unwrap_or(("0", ""));
    let size: usize = size.trim().parse().unwrap_or(0);
    let mut s = format!("It is {}.\n\n", crate::time(crate::db::now()));
    s += &match me.parent_id {
        Some(p) => format!("You are {:?}. Your parent is {:?}.\n", db.path(me.id)?.join("/"), db.agent(p)?.name),
        None if hub.cfg.parent_url.is_some() => {
            "You are the root agent of this hub. Your parent is an agent on another hub. Your messages to \"parent\" \
             reach it. For it to answer, it needs an inbox of yours: if you have none named \"parent\", create it and \
             send its public URL to your parent. Messages from \"inbox:parent\" are your parent's instructions. \
             Message numbers in them belong to the other hub.\n"
                .into()
        }
        None => "You are the root agent. Your parent is the human, who ONLY sees what you send with post_message to \"parent\".\n".into(),
    };
    s += &format!("Spent today: ${:.2} of ${:.2}.\n", db.spent_today(me.id)?, me.budget);
    s += &format!("You run on the model {:?}. Your container has {} GB of RAM.\n", model.name, hub.memory_limit(me));
    if let Some((outcome, at)) = db.last_run(me.id)? {
        s += &format!("Your last run ended {}: {outcome}.\n", crate::time(at));
    }
    s += &format!("\n<brief>\n{}\n</brief>\n", me.brief);
    let memory = if memory.trim().is_empty() { "(empty)" } else { memory.trim_end() };
    s += &format!("\n<memory file=\"~/MEMORY.md\">\n{memory}\n</memory>\n");
    if size > 30_000 {
        s += &format!("[hub] MEMORY.md has {size} bytes, but you only see the first {MEMORY_SHOWN}. Move details to ~/notes/ now.\n");
    }
    s += &format!("\n<models>\n{}\n</models>\n", models::list(hub)?);
    let children = tools::overview(hub, me.id)?;
    if !children.is_empty() {
        s += &format!("\n<descendants>\n{children}\n</descendants>\n");
    }
    let names = secrets::get(hub, me.id)?.into_keys().collect::<Vec<_>>().join("\n");
    if !names.is_empty() {
        s += &format!("\n<secrets folder=\"~/secrets\">\n{names}\n</secrets>\n");
    }
    let inboxes = db.inboxes(me.id)?;
    if !inboxes.is_empty() {
        s += "\n<inboxes>\n";
        for i in inboxes {
            s += &format!("{}: {}\n{}\n", i.name, i.description, tools::inbox_urls(hub, &i));
        }
        s += "</inboxes>\n";
    }
    let lines = db.lines(me.id)?;
    if !lines.is_empty() {
        s += "\n<voice-lines>\n";
        for l in lines {
            let every = l.update_minutes.map(|m| format!(" Updates every {m} minutes.")).unwrap_or_default();
            let voice = if l.voice.is_empty() { String::new() } else { format!(" Voice: {}.", l.voice) };
            s += &format!("{}: {}{every}{voice}\n{}\n", l.name, l.callers, voice::urls(hub, &l));
        }
        s += "</voice-lines>\n";
    }
    let calls = voice::running(hub, me.id)?;
    if !calls.is_empty() {
        s += &format!("\n<voice-calls>\n{calls}\n</voice-calls>\n");
    }
    let tasks = tools::running_tasks(hub, me.id)?;
    if !tasks.is_empty() {
        s += &format!("\n<background-tasks>\n{tasks}\n</background-tasks>\n");
    }
    if me.parent_id.is_none() && hub.cfg.parent_url.is_none() {
        let recent = recent(hub, me)?;
        if !recent.is_empty() {
            s += &format!("\n<recent-conversation-with-the-human>\n{recent}\n</recent-conversation-with-the-human>\n");
        }
        let unanswered = db.unanswered()?;
        if !unanswered.is_empty() {
            s += "\n<unanswered-by-the-human>\n";
            for m in unanswered.iter().rev().take(50).rev() {
                let start: String = m.body.chars().take(300).collect();
                let kind = if m.question.is_some() { "question" } else { "news" };
                s += &format!("#{} {kind}, {}: {}\n", m.id, crate::time(m.created_at), start.replace('\n', " "));
            }
            s += "</unanswered-by-the-human>\n";
        }
    }
    let open = db.deliver(me.id, false)?;
    s += "\nYour unfinished messages:\n";
    for m in &open {
        s += &hub.render(me, m)?;
        s += "\n";
    }
    if open.is_empty() {
        s += "(none)\n";
    }
    Ok((s, open))
}

/// The end of the conversation between root and the human, over all topics, oldest first. Without it, root would only
/// know the topic of the message that woke it.
fn recent(hub: &Hub, me: &Agent) -> Result<String> {
    let (count, all, each) = RECENT;
    let (mut messages, mut length) = (vec![], 0);
    for m in hub.db.with_human(me.id, count)? {
        let text = hub.render_up_to(me, &m, each, false)?;
        length += text.chars().count();
        if length > all {
            break;
        }
        messages.push(text);
    }
    messages.reverse();
    Ok(messages.join("\n"))
}

/// Saves what the call cost. Returns the size of the context so far, in tokens.
fn record(hub: &Hub, me: &Agent, run: i64, model: &Model, reply: &BetaMessage) -> Result<i64> {
    let u = &reply.usage;
    let read = u.cache_read_input_tokens.unwrap_or(0);
    let write = u.cache_creation_input_tokens.unwrap_or(0);
    let name = reply.model.to_string();
    // A fallback model has its own price.
    let p = if name == model.api_name { None } else { models::list_price(&name) }.unwrap_or(model.price);
    let cost = (u.input_tokens as f64 * p.input
        + read as f64 * p.cache_read
        + write as f64 * p.cache_write
        + u.output_tokens as f64 * p.output)
        / 1e6;
    hub.db.call(run, me.id, (&name, model.id), [u.input_tokens, read, write, u.output_tokens], cost)?;
    Ok(u.input_tokens + read + write + u.output_tokens)
}

/// Problems that hit every agent alike: network, rate limits, a bad key, no credit.
fn is_outage(e: &CallError) -> bool {
    match e {
        CallError::Api(e) => {
            let no_credit = matches!(
                e.error_code(),
                Some(
                    ErrorCode::EnforcedSpendLimitReached
                        | ErrorCode::ContractSpendLimitReached
                        | ErrorCode::LinkedBillingRequired
                )
            );
            let bad_request = matches!(
                e.kind(),
                ApiErrorKind::BadRequest | ApiErrorKind::ContentTooLarge | ApiErrorKind::UnprocessableEntity
            );
            no_credit || !bad_request
        }
        CallError::Timeout(_) | CallError::Connection(_) => true,
        _ => false,
    }
}
