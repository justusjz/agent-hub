//! One run of an agent: from being woken to having nothing left to say.

use crate::{Hub, db::Agent, docker, log::Log, secrets, tools};
use anthropic::{
    ApiErrorKind, CallError,
    error::ErrorCode,
    types::beta::messages::{
        BetaCacheControl, BetaContentBlock, BetaContentBlockParam, BetaEffortLevel, BetaFallbacksParam, BetaMessage,
        BetaMessageParam, BetaOutputConfig, BetaStopReason, BetaTextBlockParam, BetaThinkingConfigAdaptive,
        BetaThinkingDisplayMode, MessageCreateParams,
    },
};
use anyhow::{Result, anyhow};
use std::sync::Arc;

/// Low enough that the SDK allows it without streaming, and retries the whole request on errors.
const MAX_TOKENS: i64 = 20_000;

const SYSTEM: &str = include_str!("prompt.md");

/// How a run ended.
pub enum Outcome {
    Done,
    /// The context was nearly full. The agent saved its state and continues in a fresh run.
    ContextFull,
    /// The daily budget of this agent, or of the given ancestor, is used up.
    OverBudget(Agent),
    /// The model API does not work, which is not the agent's fault.
    ApiDown(String),
}

pub async fn run(hub: Arc<Hub>, me: Agent, run: i64) -> Result<Outcome> {
    // Before touching anything: a run without budget must not mark messages as delivered.
    if let Some(a) = hub.db.over_budget(me.id)? {
        return Ok(Outcome::OverBudget(a));
    }
    docker::ensure(&hub, &me).await?;
    let first = secrets::hide(&hub, me.id, context(&hub, &me).await?)?;
    let log = Log::create(&hub, me.id, run)?;
    log.add("hub", &[BetaContentBlockParam::text(&first)])?;

    let effort: BetaEffortLevel = serde_json::from_value(hub.cfg.effort.clone().into())?;
    let mut params = MessageCreateParams::new(&hub.cfg.model, [BetaMessageParam::user(first)], MAX_TOKENS)
        // The first breakpoint is shared by all agents, the second one moves along with the run.
        .system([BetaTextBlockParam::new(SYSTEM).cache_control(BetaCacheControl::ephemeral())])
        .cache_control(BetaCacheControl::ephemeral())
        // Summaries of its thoughts are for the log. Without this, they are empty.
        .thinking(BetaThinkingConfigAdaptive::new().display(BetaThinkingDisplayMode::Summarized))
        .output_config(BetaOutputConfig::new().effort(effort));
    for tool in tools::definitions() {
        params = params.add_tool(tool);
    }
    if hub.cfg.api_url.is_none() && !hub.cfg.model.contains("haiku") {
        // If a safety classifier declines, the API answers with another model.
        params = params.add_beta("server-side-fallback-2026-07-01").fallbacks(BetaFallbacksParam::Default);
    }

    let mut cut_off = 0;
    let mut context_full = false;
    loop {
        if let Some(a) = hub.db.over_budget(me.id)? {
            return Ok(Outcome::OverBudget(a));
        }
        let mut reply = match hub.api.beta().messages().create(&params).await {
            Ok(reply) => reply,
            Err(e) if is_outage(&e) => return Ok(Outcome::ApiDown(e.to_string())),
            Err(e) => return Err(e.into()),
        };
        let used = record(&hub, &me, run, &reply)?;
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
                    let results = group.iter().map(|call| async {
                        let input = serde_json::to_value(&call.input)?;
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
        if used > hub.cfg.context_limit * 5 / 4 {
            return Ok(Outcome::ContextFull);
        }
        if used > hub.cfg.context_limit && !context_full {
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
async fn context(hub: &Hub, me: &Agent) -> Result<String> {
    let db = &hub.db;
    // Read inside the container: on the host, MEMORY.md could be a symlink to the hub's own files.
    let script = "head -c 10M MEMORY.md 2>/dev/null | wc -c; head -c 30000 MEMORY.md 2>/dev/null";
    let (out, _) = docker::bash(hub, me, script, 20).await?;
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
        None => "You are the root agent. Your parent is the human.\n".into(),
    };
    s += &format!("Spent today: ${:.2} of ${:.2}.\n", db.spent_today(me.id)?, me.budget);
    if let Some((outcome, at)) = db.last_run(me.id)? {
        s += &format!("Your last run ended {}: {outcome}.\n", crate::time(at));
    }
    s += &format!("\n<brief>\n{}\n</brief>\n", me.brief);
    let memory = if memory.trim().is_empty() { "(empty)" } else { memory.trim_end() };
    s += &format!("\n<memory file=\"~/MEMORY.md\">\n{memory}\n</memory>\n");
    if size > 30_000 {
        s += &format!("[hub] MEMORY.md has {size} bytes, but you only see the first 30000. Move details to ~/notes/ now.\n");
    }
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
    let tasks = tools::running_tasks(hub, me.id)?;
    if !tasks.is_empty() {
        s += &format!("\n<background-tasks>\n{tasks}\n</background-tasks>\n");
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
    Ok(s)
}

/// Saves what the call cost. Returns the size of the context so far, in tokens.
fn record(hub: &Hub, me: &Agent, run: i64, reply: &BetaMessage) -> Result<i64> {
    let u = &reply.usage;
    let read = u.cache_read_input_tokens.unwrap_or(0);
    let write = u.cache_creation_input_tokens.unwrap_or(0);
    let model = reply.model.to_string();
    // A fallback model has its own price.
    let p = if model == hub.cfg.model { None } else { crate::config::list_price(&model) }.unwrap_or(hub.cfg.price);
    let cost = (u.input_tokens as f64 * p.input
        + read as f64 * p.cache_read
        + write as f64 * p.cache_write
        + u.output_tokens as f64 * p.output)
        / 1e6;
    hub.db.call(run, me.id, &model, [u.input_tokens, read, write, u.output_tokens], cost)?;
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
