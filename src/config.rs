//! Settings from environment variables. See docker-compose.yml.

use crate::models::{Model, Price, Provider, list_price};
use anyhow::{Context, Result, bail};
use std::{env, path::PathBuf, str::FromStr};

pub struct Config {
    pub data_dir: PathBuf,
    pub listen: String,
    pub public_url: String,
    pub password: String,
    /// From `claude setup-token`, for models that run in Claude Code. Only Claude Code gets it.
    pub claude_token: Option<String>,
    /// Only for tests.
    pub claude_api: Option<String>,
    pub root_budget: f64,
    pub agent_budget: f64,
    /// GB per agent.
    pub agent_disk: f64,
    /// GB to keep free on the machine. By default a tenth of the disk, but at most 10 GB.
    pub disk_reserve: Option<f64>,
    pub disk_check_seconds: u64,
    pub max_runs: usize,
    pub max_agents: usize,
    /// An agent dreams after this many runs. 0: never.
    pub dream_runs: i64,
    /// An agent keeps its context until nothing happened for this long. Providers cache it for 5 minutes, and
    /// afterwards, taking notes would be expensive.
    pub context_seconds: i64,
    /// Wait this long after a failed run, and longer after each further failure.
    pub retry_seconds: i64,
    pub agent_image: String,
    /// Container names start with this. Two hubs on one machine need different ones.
    pub agent_prefix: String,
    pub agent_network: String,
    /// The hub as seen from agent containers.
    pub internal_url: String,
    /// GB of RAM.
    pub agent_memory: f64,
    pub agent_cpus: String,
    pub ntfy: Option<Ntfy>,
    /// Set when this hub's root agent belongs to an agent on another hub.
    pub parent_url: Option<String>,
}

pub struct Ntfy {
    pub url: String,
    pub topic: String,
    pub user: String,
    pub password: String,
}

fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn or<T: FromStr>(name: &str, default: T) -> Result<T> {
    match var(name) {
        Some(v) => v.parse().ok().with_context(|| format!("{name}: cannot parse {v:?}")),
        None => Ok(default),
    }
}

/// Understands what Docker does, such as 2g or 512m.
fn gigabytes(name: &str, default: &str) -> Result<f64> {
    let v = or(name, default.to_string())?.to_lowercase();
    let v = v.trim_end_matches('b');
    let number = v.trim_end_matches(['k', 'm', 'g']);
    let unit = match &v[number.len()..] {
        "g" => 1.0,
        "m" => 1024.0,
        "k" => 1024.0 * 1024.0,
        "" => 1024.0 * 1024.0 * 1024.0,
        _ => bail!("{name}: cannot parse {v:?}"),
    };
    let n: f64 = number.trim().parse().ok().with_context(|| format!("{name}: cannot parse {v:?}"))?;
    Ok(n / unit)
}

fn need(name: &str) -> Result<String> {
    var(name).with_context(|| format!("{name} is not set"))
}

/// The provider and model in the environment variables, if any. Only used until there is one in the database.
pub fn first_model() -> Result<Option<(Provider, Model)>> {
    let Some(key) = var("ANTHROPIC_API_KEY") else { return Ok(None) };
    let url: String = or("ANTHROPIC_BASE_URL", String::new())?;
    let url = if url.trim_end_matches('/') == "https://api.anthropic.com" { String::new() } else { url };
    let host = url.split('/').nth(2).unwrap_or("Anthropic").to_string();
    let name: String = or("MODEL", "claude-opus-5-6".into())?;
    let price = match var("MODEL_PRICE") {
        Some(v) => {
            let p: Vec<f64> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
            let [input, cache_read, cache_write, output] = p[..] else {
                bail!("MODEL_PRICE must be: input,cache_read,cache_write,output (USD per million tokens)");
            };
            Price { input, cache_read, cache_write, output }
        }
        None => list_price(&name).with_context(|| format!("no known price for {name}: set MODEL_PRICE"))?,
    };
    let provider = Provider { id: 0, name: host, url, key, enabled: true };
    let model = Model {
        id: 0,
        provider_id: 0,
        api_name: name.clone(),
        name,
        description: String::new(),
        price,
        effort: or("EFFORT", "medium".into())?,
        context_limit: or("CONTEXT_LIMIT", 150_000)?,
        enabled: true,
        is_default: false,
    };
    Ok(Some((provider, model)))
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let password = need("HUB_PASSWORD")?;
        if password.len() < 16 {
            bail!("HUB_PASSWORD must have at least 16 characters");
        }
        let ntfy = match var("NTFY_URL") {
            Some(url) => Some(Ntfy {
                url,
                topic: need("NTFY_TOPIC")?,
                user: need("NTFY_USER")?,
                password: need("NTFY_PASSWORD")?,
            }),
            None => None,
        };
        Ok(Config {
            data_dir: need("DATA_DIR")?.into(),
            listen: or("LISTEN", "0.0.0.0:8080".into())?,
            public_url: need("PUBLIC_URL")?.trim_end_matches('/').into(),
            password,
            claude_token: var("CLAUDE_CODE_OAUTH_TOKEN").map(|t| t.trim().into()),
            claude_api: var("CLAUDE_CODE_TEST_API"),
            root_budget: or("ROOT_BUDGET", 20.0)?,
            agent_budget: or("AGENT_BUDGET", 5.0)?,
            agent_disk: or("AGENT_DISK", 10.0)?,
            disk_reserve: match var("DISK_RESERVE") {
                Some(_) => Some(or("DISK_RESERVE", 0.0)?),
                None => None,
            },
            disk_check_seconds: or("DISK_CHECK_SECONDS", 60)?,
            max_runs: or("MAX_RUNS", 4)?,
            max_agents: or("MAX_AGENTS", 50)?,
            dream_runs: or("DREAM_RUNS", 20)?,
            context_seconds: or("CONTEXT_SECONDS", 240)?,
            retry_seconds: or("RETRY_SECONDS", 60)?,
            agent_prefix: or("AGENT_PREFIX", "agent".into())?,
            agent_image: or("AGENT_IMAGE", "agent-hub-agent".into())?,
            agent_network: or("AGENT_NETWORK", "agents".into())?,
            internal_url: or("INTERNAL_URL", "http://hub:8080".into())?,
            agent_memory: gigabytes("AGENT_MEMORY", "2g")?,
            agent_cpus: or("AGENT_CPUS", "2".into())?,
            ntfy,
            parent_url: var("PARENT_URL"),
        })
    }
}
