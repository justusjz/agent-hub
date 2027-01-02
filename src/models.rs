//! Model providers and models, managed in the web UI. Every agent runs on the model chosen for it,
//! or on the default one.

use crate::{Hub, claude, config, db::Agent, images, tools};
use anthropic::types::beta::messages::{
    BetaCacheControl, BetaContentBlockParam, BetaEffortLevel, BetaFallbacksParam, BetaMessageParam, BetaOutputConfig, BetaTextBlockParam,
    BetaThinkingConfigAdaptive, BetaThinkingDisplayMode, MessageCreateParams,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Low enough that the SDK allows it without streaming, and retries the whole request on errors.
pub const MAX_TOKENS: i64 = 20_000;

pub const SYSTEM: &str = include_str!("prompt.md");
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

#[derive(Clone, Serialize, Deserialize)]
pub struct Provider {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    /// Empty: Anthropic itself. `claude::URL`: no API, but Claude Code with its own login.
    pub url: String,
    /// Never sent to the browser. Empty when changing a provider: keep the old one.
    #[serde(skip_serializing, default)]
    pub key: String,
    pub enabled: bool,
    /// When the key was entered.
    #[serde(skip_deserializing)]
    pub key_at: Option<i64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Model {
    #[serde(default)]
    pub id: i64,
    pub provider_id: i64,
    /// What agents call it.
    pub name: String,
    /// What the provider calls it.
    pub api_name: String,
    /// Tells agents what to use it for.
    pub description: String,
    #[serde(flatten)]
    pub price: Price,
    /// Empty: send neither effort nor thinking, for models that don't know them.
    pub effort: String,
    /// Tokens after which an agent saves its state and starts with a fresh context.
    pub context_limit: i64,
    pub enabled: bool,
    #[serde(default)]
    pub is_default: bool,
}

/// USD per million tokens.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Price {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
}

/// List prices as of December 2026, and the context limit that makes sense.
pub const KNOWN: [(&str, f64, f64, f64, i64); 9] = [
    ("claude-opus-5-6", 4.0, 0.20, 20.0, 150_000),
    ("claude-opus-5-5", 4.0, 0.20, 20.0, 150_000),
    ("claude-sonnet-5-6", 2.0, 0.10, 10.0, 150_000),
    ("claude-sonnet-5-5", 2.0, 0.10, 10.0, 150_000),
    ("claude-haiku-5-5", 0.10, 0.01, 0.50, 75_000), // five times as expensive above 100000 tokens
    ("claude-fable-5-2", 8.0, 0.20, 40.0, 150_000),
    ("claude-opus-5", 5.0, 0.50, 25.0, 150_000),
    ("claude-opus-4-8", 5.0, 0.50, 25.0, 150_000),
    ("claude-sonnet-5", 2.0, 0.20, 10.0, 150_000),
];

pub fn list_price(model: &str) -> Option<Price> {
    let (_, input, cache_read, output, _) = *KNOWN.iter().find(|k| k.0 == model)?;
    Some(Price { input, cache_read, cache_write: input * 1.25, output })
}

impl Provider {
    pub fn check(&self) -> Result<()> {
        ensure!(!self.name.trim().is_empty(), "the provider needs a name");
        ensure!(self.url.is_empty() || self.is_claude_code() || self.url.starts_with("http"), "the URL must start with https:// or http://");
        ensure!(!self.is_claude_code() || !self.key.starts_with("sk-ant-api"), "this is an API key. Claude Code needs the token from `claude setup-token`");
        Ok(())
    }

    pub fn is_claude_code(&self) -> bool {
        self.url == claude::URL
    }

    pub fn client(&self) -> Result<anthropic::Client> {
        let mut c = anthropic::Client::builder().api_key(&self.key);
        if !self.url.is_empty() {
            // The key is sent as a bearer token. Some other servers expect it in this header.
            c = c.base_url(&self.url).default_header("x-api-key", &self.key);
        }
        c.build().with_context(|| format!("settings of the provider {:?}", self.name))
    }
}

impl Model {
    pub fn check(&self) -> Result<()> {
        ensure!(!self.name.trim().is_empty() && !self.api_name.trim().is_empty(), "the model needs a name");
        ensure!(self.effort.is_empty() || EFFORTS.contains(&self.effort.as_str()), "unknown effort {:?}", self.effort);
        ensure!(self.context_limit >= 20_000, "the context limit must be at least 20000 tokens");
        let p = self.price;
        ensure!([p.input, p.cache_read, p.cache_write, p.output].iter().all(|x| *x >= 0.0), "prices cannot be negative");
        Ok(())
    }

    /// A request with everything that is the same in every run.
    pub fn request(&self, provider: &Provider, first: BetaMessageParam) -> Result<MessageCreateParams> {
        let mut params = MessageCreateParams::new(&self.api_name, [first], MAX_TOKENS)
            // The first breakpoint is shared by all agents, the second one moves along with the run.
            .system([BetaTextBlockParam::new(SYSTEM).cache_control(BetaCacheControl::ephemeral())])
            .cache_control(BetaCacheControl::ephemeral());
        if !self.effort.is_empty() {
            let effort: BetaEffortLevel = serde_json::from_value(self.effort.clone().into())?;
            // Summaries of its thoughts are for the log. Without this, they are empty.
            params = params
                .thinking(BetaThinkingConfigAdaptive::new().display(BetaThinkingDisplayMode::Summarized))
                .output_config(BetaOutputConfig::new().effort(effort));
        }
        for tool in tools::definitions() {
            params = params.add_tool(tool);
        }
        if provider.url.is_empty() && !self.api_name.contains("haiku") {
            // If a safety classifier declines, the API answers with another model.
            params = params.add_beta("server-side-fallback-2026-07-01").fallbacks(BetaFallbacksParam::Default);
        }
        Ok(params)
    }
}

/// The model an agent runs on: its own if that is enabled, otherwise the default one.
pub fn of(hub: &Hub, agent: &Agent) -> Result<Option<(Model, Provider)>> {
    let usable = usable(hub)?;
    let own = usable.iter().find(|(m, _)| Some(m.id) == agent.model_id);
    Ok(own.or(usable.iter().find(|(m, _)| m.is_default)).cloned())
}

/// Enabled models of enabled providers.
fn usable(hub: &Hub) -> Result<Vec<(Model, Provider)>> {
    let providers = hub.db.providers()?;
    let models = hub.db.models()?.into_iter().filter(|m| m.enabled);
    Ok(models.filter_map(|m| Some((m.clone(), providers.iter().find(|p| p.id == m.provider_id && p.enabled)?.clone()))).collect())
}

/// What an agent can choose from for its children.
pub fn list(hub: &Hub) -> Result<String> {
    let line = |m: &Model| {
        let default = if m.is_default { " (default)" } else { "" };
        format!("{}{default}: ${} in, ${} out per million tokens. {}", m.name, m.price.input, m.price.output, m.description)
    };
    Ok(usable(hub)?.iter().map(|(m, _)| line(m).trim_end().to_string()).collect::<Vec<_>>().join("\n"))
}

/// Finds a model that an agent named. "default" stands for whatever the default is.
pub fn named(hub: &Hub, name: &str) -> Result<Option<i64>> {
    if name == "default" {
        return Ok(None);
    }
    match usable(hub)?.iter().find(|(m, _)| m.name == name) {
        Some((m, _)) => Ok(Some(m.id)),
        None => bail!("there is no model named {name:?}. Choose one of these:\n{}", list(hub)?),
    }
}

/// The names of the models that a provider offers. Not through the SDK, because compatible endpoints
/// often describe their models differently. The names are in the same place everywhere.
pub async fn available(hub: &Hub, provider: i64) -> Result<Vec<String>> {
    let p = hub.db.provider(provider)?;
    if p.is_claude_code() {
        return Ok(KNOWN.iter().map(|k| k.0.to_string()).collect());
    }
    let base = if p.url.is_empty() { "https://api.anthropic.com" } else { &p.url };
    let request = hub.http.get(format!("{base}/v1/models?limit=1000")).header("anthropic-version", "2023-06-01");
    let request = if p.url.is_empty() { request } else { request.bearer_auth(&p.key) };
    let reply = request.header("x-api-key", &p.key).send().await?.error_for_status()?;
    let reply: serde_json::Value = serde_json::from_str(&reply.text().await?).context("the answer is not JSON")?;
    let list = reply["data"].as_array().context("the answer has no list of models")?;
    let mut names: Vec<_> = list.iter().filter_map(|m| m["id"].as_str().map(String::from)).collect();
    names.sort();
    Ok(names)
}

/// Makes a tiny request that looks like a real one, to find out whether the provider accepts it.
pub async fn test(hub: &Hub, id: i64) -> Result<String> {
    let model = hub.db.model(id)?;
    let provider = hub.db.provider(model.provider_id)?;
    let text = "This is a test of the connection. Call the tool post_message once, to \"parent\", with the colour of this \
                square in English as the body. Do nothing else.";
    let first = vec![images::red()?.into(), BetaContentBlockParam::text(text)];
    let call = async {
        if provider.is_claude_code() {
            return claude::test(hub, (&model, &provider), first).await;
        }
        let params = model.request(&provider, BetaMessageParam::user(first))?;
        let reply = provider.client()?.beta().messages().create(&params).await?;
        reply.tool_uses().next().map(|call| Ok(serde_json::to_value(&call.input)?)).transpose()
    };
    let input = tokio::time::timeout(Duration::from_secs(60), call).await.context("no answer within 60 seconds")??;
    // The message is not really sent.
    let input = input.context("the model answered, but did not call a tool as it was told to")?;
    let answer = input["body"].as_str().unwrap_or_default().to_lowercase();
    ensure!(answer.contains("red"), "tools work, but the model does not see images: it called a red square {answer:?}");
    Ok("It works, including tools and images.".into())
}

/// Takes over the model from the environment variables when there is none yet.
pub fn import(hub: &Hub) -> Result<()> {
    if !hub.db.providers()?.is_empty() {
        return Ok(());
    }
    let Some((provider, mut model)) = config::first_model()? else { return Ok(()) };
    model.provider_id = hub.db.save_provider(&provider)?;
    hub.db.save_model(&model).map(drop)
}
