//! The conversation of an agent with its model, which carries on from one run to the next. It is a file next to the
//! agent's home that no agent can see. It is only deleted after the agent was asked to take notes, or when it does
//! not work any more.

use crate::{
    Hub,
    docker,
    models::Model,
};
use anthropic::types::beta::messages::BetaMessageParam;
use anyhow::Result;
use serde::{Deserialize, Serialize};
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

/// The next run starts fresh.
pub fn forget(hub: &Hub, agent: i64) -> Result<()> {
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
    use serde_json::json;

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
