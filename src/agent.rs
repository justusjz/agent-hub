//! One run of an agent: from being woken to having nothing left to say. Its context carries on into the next one.

use crate::{
    Hub, claude,
    db::{Agent, Message},
    docker, images,
    log::Log,
    memory::{self, Context},
    models::{self, MAX_TOKENS, Model},
    notes::MEMORY_SHOWN,
    secrets, tools, voice,
};
use anthropic::{
    ApiErrorKind, CallError,
    error::ErrorCode,
    types::beta::messages::{BetaContentBlock, BetaContentBlockParam, BetaMessageParam, BetaStopReason},
};
use anyhow::{Result, anyhow};
use std::{collections::BTreeMap, sync::Arc};

/// How a run ended.
pub enum Outcome {
    Done,
    /// The agent had nothing left to do, took notes, and starts with a fresh context next time.
    TookNotes,
    /// The context was nearly full. The agent took notes and continues in a fresh run.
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
    docker::ensure(&hub, &me).await?;
    let log = Log::create(&hub, me.id, run)?;
    // Nothing happened for a while, and soon the provider's cache would be gone.
    let quiet = hub.db.undelivered(me.id)? == 0 && hub.db.last_run(me.id)?.is_some_and(|(outcome, _)| outcome == "done");
    let situation = situation(&hub, &me, &model).await?;
    let (mut context, first, messages) = match Context::load(&hub, me.id, &model).await? {
        Some(mut c) => {
            let (text, messages) = carry_on(&hub, &me, &mut c, &situation)?;
            (c, text, messages)
        }
        None => {
            let (text, messages) = start(&hub, &me, &situation)?;
            (Context::new(&model), text, messages)
        }
    };
    context.situation = situation.into_iter().map(|(name, text)| (name.to_string(), text)).collect();
    context.shown.extend(messages.iter().map(|m| m.id));
    let mut first = vec![BetaContentBlockParam::text(secrets::hide(&hub, me.id, first)?)];
    first.extend(images::of_new(&hub, &messages, &mut context.images).await?);
    // Whether the agent was asked to take notes, and had nothing else left to do then.
    let mut saving: Option<bool> = None;
    if quiet && !context.messages.is_empty() {
        saving = Some(true);
        first.push(BetaContentBlockParam::text(take_notes("It has been quiet for a while, so your context ends here.", true)));
    }
    if provider.is_claude_code() {
        return claude::run(&hub, &me, run, (&model, &provider), &log, context, first, saving).await;
    }
    log.add("hub", &first)?;

    let api = provider.client()?;
    context.for_api()?;
    context.messages.push(BetaMessageParam::user(first));
    let mut params = model.request(&provider, BetaMessageParam::user(""))?;
    params.messages = context.messages.clone();
    context.save(&hub, me.id).await?;
    let mut cut_off = 0;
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
        let u = &reply.usage;
        let tokens = [u.input_tokens, u.cache_read_input_tokens.unwrap_or(0), u.cache_creation_input_tokens.unwrap_or(0), u.output_tokens];
        context.used = record(&hub, &me, run, &model, reply.model.as_ref(), tokens)?;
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
                    context.images += group.iter().filter(|c| c.name == "view_image").count();
                    let seen = context.images;
                    let results = group.iter().map(|call| async {
                        let input = serde_json::to_value(&call.input)?;
                        if call.name == "view_image" {
                            let result = if seen <= images::MAX_COUNT {
                                images::view(&hub, &me, input).await
                            } else {
                                Err(anyhow!("there are already {} images in your context. You can look at more when you start with a fresh one", images::MAX_COUNT))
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

        match between(&hub, &me, &model, &mut context, &mut saving, finished).await? {
            Next::Say(blocks) => next.extend(blocks),
            Next::End(outcome) => {
                if matches!(outcome, Outcome::Done) {
                    context.messages = params.messages;
                    context.save(&hub, me.id).await?;
                }
                return Ok(outcome);
            }
        }
        log.add("hub", &next)?;
        params = params.add_message(BetaMessageParam::user(next));
        // So that the next run can carry on here if this one is interrupted.
        context.messages = params.messages.clone();
        context.save(&hub, me.id).await?;
    }
}

pub enum Next {
    /// The run goes on. After tool calls, this can be empty.
    Say(Vec<BetaContentBlockParam>),
    /// If it is done, the context still has to be saved.
    End(Outcome),
}

/// Decides how a run goes on between two steps: new messages, and taking notes before the context is deleted.
/// `finished`: the agent has nothing left to do. `saving`: whether it was asked to take notes, and had nothing else
/// left to do then.
pub async fn between(hub: &Hub, me: &Agent, model: &Model, context: &mut Context, saving: &mut Option<bool>, finished: bool) -> Result<Next> {
    let full = context.used > model.context_limit || context.images >= images::MAX_COUNT;
    // A message that came meanwhile keeps the context, unless it is full.
    if finished && let Some(was_idle) = *saving && (full || hub.db.undelivered(me.id)? == 0) {
        memory::forget(hub, me.id)?;
        return Ok(Next::End(if was_idle { Outcome::TookNotes } else { Outcome::ContextFull }));
    }
    let new = hub.db.deliver(me.id, true)?;
    if !new.is_empty() && saving.is_some() {
        // If it is full, somebody has to look at the new messages in the next run.
        *saving = full.then_some(false);
    }
    let idle = finished && new.is_empty();
    if idle && !full {
        return Ok(Next::End(Outcome::Done));
    }
    let mut next = vec![];
    for m in &new {
        let text = secrets::hide(hub, me.id, format!("New message:\n{}", hub.render(me, m)?))?;
        next.push(BetaContentBlockParam::text(text));
    }
    context.shown.extend(new.iter().map(|m| m.id));
    next.extend(images::of_new(hub, &new, &mut context.images).await?);
    if saving.is_some() && context.used > model.context_limit * 5 / 4 {
        memory::forget(hub, me.id)?;
        return Ok(Next::End(Outcome::ContextFull));
    }
    if full && saving.is_none() {
        *saving = Some(idle);
        next.push(BetaContentBlockParam::text(take_notes("Your context is nearly full.", idle)));
    }
    Ok(Next::Say(next))
}

/// The agent always gets this before its context is deleted.
fn take_notes(why: &str, idle: bool) -> String {
    let after = if idle { "The next message will wake you" } else { "You will be woken again right away" };
    format!(
        "[hub] {why} After this you will forget the whole conversation, and only have your notes. None of these messages will be shown to you \
         again, except those that are unfinished. Go through it now and write to ~/MEMORY.md and ~/notes/ \
         what will matter later and is not there yet: what your parent told you, also in passing, decisions and their \
         reasons, the state of every open topic, what you promised, and what you found out. If everything is there, write \
         nothing. Don't start anything new and don't tell anyone about this. Then end the run by replying without a tool \
         call. {after} with a fresh context."
    )
}

/// What an agent should know when it wakes up, by topic.
type Situation = Vec<(&'static str, String)>;

/// Only for a fresh context, because afterwards the agent knows what it changed.
const ONLY_FRESH: &str = "memory";

/// A fresh context: everything, and all unfinished messages.
fn start(hub: &Hub, me: &Agent, situation: &Situation) -> Result<(String, Vec<Message>)> {
    let mut s = format!(
        "It is {}. This is a fresh context: of everything before, you only have your notes and what is below. Look up the rest \
         with search_messages and in ~/logs.\n\n",
        crate::time(crate::db::now())
    );
    if let Some((outcome, at)) = hub.db.last_run(me.id)? {
        s += &format!("Your last run ended {}: {outcome}. What happened in it is in ~/logs.\n", crate::time(at));
    }
    s.extend(situation.iter().map(|(_, text)| text.as_str()));
    let open = hub.db.deliver(me.id, false)?;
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

/// A context that carries on: only what changed, and the messages that are not in it.
fn carry_on(hub: &Hub, me: &Agent, context: &mut Context, situation: &Situation) -> Result<(String, Vec<Message>)> {
    let mut s = format!("[hub] You are woken again. It is {}.\n", crate::time(crate::db::now()));
    if let Some((outcome, _)) = hub.db.last_run(me.id)?.filter(|(outcome, _)| outcome != "done") {
        s += &format!("Your last run did not end normally: {outcome}. Check whether what you did last has worked.\n");
    }
    for (name, text) in changes(&context.situation, situation) {
        s += &text.unwrap_or_else(|| format!("\n<{name}>\n(none)\n</{name}>\n"));
    }
    let (old, new): (Vec<_>, Vec<_>) = hub.db.deliver(me.id, false)?.into_iter().partition(|m| context.shown.contains(&m.id));
    let seen: Vec<_> = old.iter().map(|m| m.id).collect();
    context.shown.retain(|id| seen.contains(id));
    s += "\nYour unfinished messages:\n";
    if !seen.is_empty() {
        s += &format!("{} from before, which you have seen.\n", seen.iter().map(|id| format!("#{id}")).collect::<Vec<_>>().join(" "));
    }
    for m in &new {
        s += &hub.render(me, m)?;
        s += "\n";
    }
    Ok((s, new))
}

/// What is different now. None: it is gone.
fn changes<'a>(before: &'a BTreeMap<String, String>, now: &'a Situation) -> Vec<(&'a str, Option<String>)> {
    let gone = before.keys().filter(|name| !now.iter().any(|(n, _)| n == name)).map(|name| (name.as_str(), None));
    let new = now.iter().filter(|(name, text)| before.get(*name) != Some(text)).map(|(name, text)| (*name, Some(text.clone())));
    gone.chain(new).filter(|(name, _)| *name != ONLY_FRESH).collect()
}

async fn situation(hub: &Hub, me: &Agent, model: &Model) -> Result<Situation> {
    let db = &hub.db;
    // Read inside the container: on the host, MEMORY.md could be a symlink to the hub's own files.
    let script = format!("head -c 10M MEMORY.md 2>/dev/null | wc -c; head -c {MEMORY_SHOWN} MEMORY.md 2>/dev/null");
    let (out, _) = docker::bash(hub, me, &script, 20).await?;
    let (size, memory) = out.split_once('\n').unwrap_or(("0", ""));
    let size: usize = size.trim().parse().unwrap_or(0);
    let mut all: Situation = vec![];
    let you = match me.parent_id {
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
    all.push(("you", you));
    all.push(("spent", format!("Spent today: ${:.2} of ${:.2}.\n", db.spent_today(me.id)?, me.budget)));
    all.push(("limits", format!("You run on the model {:?}. Your container has {} GB of RAM.\n", model.name, hub.memory_limit(me))));
    all.push(("brief", format!("\n<brief>\n{}\n</brief>\n", me.brief)));
    let memory = if memory.trim().is_empty() { "(empty)" } else { memory.trim_end() };
    all.push(("memory", format!("\n<memory file=\"~/MEMORY.md\">\n{memory}\n</memory>\n")));
    if size > 30_000 {
        let text = format!("[hub] MEMORY.md has {size} bytes, but you only see the first {MEMORY_SHOWN}. Move details to ~/notes/ now.\n");
        all.push(("memory-size", text));
    }
    let mut add = |name: &'static str, attributes: &str, text: &str| {
        if !text.is_empty() {
            all.push((name, format!("\n<{name}{attributes}>\n{}\n</{name}>\n", text.trim_end())));
        }
    };
    add("models", "", &models::list(hub)?);
    add("descendants", "", &tools::overview(hub, me.id)?);
    let names = secrets::get(hub, me.id)?.into_keys().collect::<Vec<_>>().join("\n");
    add("secrets", " folder=\"~/secrets\"", &names);
    let inboxes = db.inboxes(me.id)?.into_iter().map(|i| format!("{}: {}\n{}\n", i.name, i.description, tools::inbox_urls(hub, &i)));
    add("inboxes", "", &inboxes.collect::<String>());
    let lines = db.lines(me.id)?.into_iter().map(|l| {
        let every = l.update_minutes.map(|m| format!(" Updates every {m} minutes.")).unwrap_or_default();
        let voice = if l.voice.is_empty() { String::new() } else { format!(" Voice: {}.", l.voice) };
        format!("{}: {}{every}{voice}\n{}\n", l.name, l.callers, voice::urls(hub, &l))
    });
    add("voice-lines", "", &lines.collect::<String>());
    add("voice-calls", "", &voice::running(hub, me.id)?);
    add("background-tasks", "", &tools::running_tasks(hub, me.id)?);
    if me.parent_id.is_none() && hub.cfg.parent_url.is_none() {
        let unanswered = db.unanswered()?;
        let lines = unanswered.iter().rev().take(50).rev().map(|m| {
            let start: String = m.body.chars().take(300).collect();
            let kind = if m.question.is_some() { "question" } else { "news" };
            format!("#{} {kind}, {}: {}\n", m.id, crate::time(m.created_at), start.replace('\n', " "))
        });
        add("unanswered-by-the-human", "", &lines.collect::<String>());
    }
    // It is kept in a file, where secrets have no business either.
    all.into_iter().map(|(name, text)| Ok((name, secrets::hide(hub, me.id, text)?))).collect()
}

/// Saves what the call cost: tokens of input, cache reads, cache writes and output. `name` is the model that answered.
/// Returns the size of the context so far, in tokens.
pub fn record(hub: &Hub, me: &Agent, run: i64, model: &Model, name: &str, tokens: [i64; 4]) -> Result<i64> {
    let [input, read, write, output] = tokens;
    // A fallback model has its own price.
    let p = if name == model.api_name { None } else { models::list_price(name) }.unwrap_or(model.price);
    let cost = (input as f64 * p.input
        + read as f64 * p.cache_read
        + write as f64 * p.cache_write
        + output as f64 * p.output)
        / 1e6;
    hub.db.call(run, me.id, (name, model.id), tokens, cost)?;
    Ok(tokens.iter().sum())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_are_told_again() {
        let before = [("brief", "b"), ("spent", "$1"), ("background-tasks", "t"), ("memory", "old")].map(|(a, b)| (a.to_string(), b.to_string()));
        let now = vec![("brief", "b".to_string()), ("spent", "$2".into()), ("memory", "new".into()), ("secrets", "s".into())];
        let before = before.into_iter().collect();
        assert_eq!(changes(&before, &now), [("background-tasks", None), ("spent", Some("$2".into())), ("secrets", Some("s".into()))]);
    }
}
