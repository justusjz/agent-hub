//! The conversation of an agent with its model, which carries on from one run to the next. It is a file next to the
//! agent's home that no agent can see. It is only deleted after the agent was asked to take notes, or when it does
//! not work any more.

use crate::{
    Hub, claude, docker,
    models::Model,
};
use anthropic::types::beta::messages::BetaMessageParam;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};
use tokio::fs;

#[derive(Default, Serialize, Deserialize)]
pub struct Context {
    /// Other models cannot read the thoughts in it.
    model: String,
    /// Its size in tokens.
    pub used: i64,
    pub images: usize,
    /// Messages to the agent that are in it. May miss some after a crash, which are then shown again.
    pub shown: Vec<i64>,
    /// What the agent was last told about its situation, by topic.
    pub situation: BTreeMap<String, String>,
    pub messages: Vec<BetaMessageParam>,
    /// The conversation in Claude Code, if that had the last run. It keeps its own copy of the messages, next to this file.
    #[serde(default)]
    pub session: Option<String>,
}

fn name(m: &Model) -> String {
    format!("{} {}", m.id, m.api_name)
}

fn file(hub: &Hub, agent: i64) -> Result<PathBuf> {
    Ok(docker::dir(hub, agent)?.join("context.json"))
}

impl Context {
    pub fn new(model: &Model) -> Self {
        Context { model: name(model), ..Default::default() }
    }

    /// Lets this model carry on, even if it was another one before.
    fn adapt(mut self, model: &Model) -> Result<Self> {
        if self.model != name(model) {
            let mut messages = serde_json::to_value(&self.messages)?;
            for m in messages.as_array_mut().into_iter().flatten() {
                if let Some(blocks) = m["content"].as_array_mut() {
                    blocks.retain(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")));
                    if blocks.is_empty() {
                        blocks.push(serde_json::json!({"type": "text", "text": "(only thoughts)"}));
                    }
                }
            }
            self.messages = serde_json::from_value(messages)?;
            self.model = name(model);
        }
        Ok(self)
    }

    /// Lets a model of the API carry on after Claude Code, which may have been stopped in the middle of a step.
    pub fn for_api(&mut self) -> Result<()> {
        if self.session.take().is_some() {
            self.messages = serde_json::from_value(answer_all(serde_json::to_value(&self.messages)?))?;
        }
        Ok(())
    }

    /// The context of the last run, if there is one.
    pub async fn load(hub: &Hub, agent: i64, model: &Model) -> Result<Option<Self>> {
        let Ok(text) = fs::read(file(hub, agent)?).await else { return Ok(None) };
        match serde_json::from_slice::<Context>(&text).map_err(Into::into).and_then(|c| c.adapt(model)) {
            Ok(c) => Ok(Some(c)),
            Err(e) => {
                eprintln!("the context of agent {agent} cannot be read: {e:#}");
                Ok(None)
            }
        }
    }

    pub async fn save(&self, hub: &Hub, agent: i64) -> Result<()> {
        let file = file(hub, agent)?;
        let new = file.with_extension("new");
        fs::write(&new, serde_json::to_vec(self)?).await?;
        Ok(fs::rename(new, file).await?)
    }
}

/// The API rejects tool calls without a result.
fn answer_all(messages: Value) -> Value {
    let mut all: Vec<Value> = vec![];
    let mut open: Vec<Value> = vec![];
    for mut m in messages.as_array().cloned().unwrap_or_default() {
        if let Some(text) = m["content"].as_str() {
            m["content"] = json!([{"type": "text", "text": text}]);
        }
        let blocks = m["content"].as_array().cloned().unwrap_or_default();
        open.retain(|id| !blocks.iter().any(|b| b["tool_use_id"] == *id));
        if !open.is_empty() {
            let lost = open.drain(..).map(|id| json!({"type": "tool_result", "tool_use_id": id, "is_error": true, "content": "[hub] The run was interrupted here."}));
            if m["role"] == "user" {
                m["content"] = lost.chain(blocks.iter().cloned()).collect();
            } else {
                all.push(json!({"role": "user", "content": lost.collect::<Vec<_>>()}));
            }
        }
        if m["role"] == "assistant" {
            open = blocks.iter().filter(|b| b["type"] == "tool_use").map(|b| b["id"].clone()).collect();
        }
        all.push(m);
    }
    if !open.is_empty() {
        // The next message of the hub may come separately, which the API accepts.
        let lost = open.iter().map(|id| json!({"type": "tool_result", "tool_use_id": id, "is_error": true, "content": "[hub] The run was interrupted here."}));
        all.push(json!({"role": "user", "content": lost.collect::<Vec<_>>()}));
    }
    all.into()
}

/// The next run starts fresh.
pub fn forget(hub: &Hub, agent: i64) -> Result<()> {
    claude::forget(hub, agent)?;
    match std::fs::remove_file(file(hub, agent)?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Price;
    use anthropic::types::beta::messages::BetaMessage;

    #[test]
    fn interrupted_tool_calls_get_an_answer() {
        let call = |id: &str| json!({"type": "tool_use", "id": id, "name": "bash", "input": {}});
        let result = |id: &str| json!({"type": "tool_result", "tool_use_id": id, "content": "ok"});
        let text = json!({"type": "text", "text": "hi"});
        let before = json!([{"role": "user", "content": "hi"}, {"role": "assistant", "content": [call("a"), call("b")]}, {"role": "user", "content": [result("a"), text]}, {"role": "assistant", "content": [call("c")]}]);
        let after = answer_all(before);
        let ids = |i: usize| after[i]["content"].as_array().unwrap().iter().filter_map(|b| b["tool_use_id"].as_str()).collect::<Vec<_>>();
        assert_eq!(after.as_array().unwrap().len(), 5);
        assert_eq!((ids(2), ids(4)), (vec!["b", "a"], vec!["c"]));
        assert_eq!(after[2]["content"][2], text);
        assert_eq!(answer_all(after.clone()), after);
    }

    #[test]
    fn a_context_survives_a_restart() {
        let model = |id| Model {
            id, provider_id: 1, name: "m".into(), api_name: "m".into(), description: String::new(),
            price: Price { input: 1.0, cache_read: 1.0, cache_write: 1.0, output: 1.0 },
            effort: String::new(), context_limit: 50_000, enabled: true, is_default: true,
        };
        let mut c = Context::new(&model(1));
        let reply: BetaMessage = serde_json::from_value(json!({
            "id": "msg", "type": "message", "role": "assistant", "model": "m", "stop_reason": "tool_use", "stop_sequence": null,
            "content": [{"type": "thinking", "thinking": "hm", "signature": "s"}, {"type": "tool_use", "id": "t", "name": "bash", "input": {"b": 1, "a": 2}}],
            "usage": {"input_tokens": 1, "output_tokens": 1},
        })).unwrap();
        c.messages = vec![BetaMessageParam::user("hi"), reply.into()];
        let text = serde_json::to_string(&c).unwrap();
        let again: Context = serde_json::from_str(&text).unwrap();
        // Any difference would make the cache useless.
        assert_eq!(serde_json::to_string(&again).unwrap(), text);
        assert!(text.contains(r#""signature":"s""#) && text.contains(r#"{"b":1,"a":2}"#), "{text}");
        assert_eq!(serde_json::to_string(&again.adapt(&model(1)).unwrap()).unwrap(), text);
        // Another model gets everything but the thoughts.
        let other = serde_json::to_string(&c.adapt(&model(2)).unwrap()).unwrap();
        assert!(!other.contains("signature") && other.contains(r#"{"b":1,"a":2}"#), "{other}");
    }
}
