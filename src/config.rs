//! Settings, all from environment variables. See docker-compose.yml.

use anyhow::{Context, Result, bail};
use std::{env, path::PathBuf, str::FromStr};

pub struct Config {
    pub data_dir: PathBuf,
    pub listen: String,
    pub public_url: String,
    pub password: String,
    pub model: String,
    pub effort: String,
    /// Not Anthropic's own API, but something compatible with it.
    pub api_url: Option<String>,
    pub price: Price,
    pub root_budget: f64,
    pub agent_budget: f64,
    /// GB per agent.
    pub agent_disk: f64,
    /// GB to keep free on the machine. By default a tenth of the disk, but at most 10 GB.
    pub disk_reserve: Option<f64>,
    pub disk_check_seconds: u64,
    pub max_runs: usize,
    pub max_agents: usize,
    pub context_limit: i64,
    /// An agent dreams after this many runs. 0: never.
    pub dream_runs: i64,
    /// Wait this long after a failed run, and longer after each further failure.
    pub retry_seconds: i64,
    pub agent_image: String,
    /// Container names start with this. Two hubs on one machine need different ones.
    pub agent_prefix: String,
    pub agent_network: String,
    /// The hub as seen from agent containers.
    pub internal_url: String,
    pub agent_memory: String,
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

/// USD per million tokens.
#[derive(Clone, Copy)]
pub struct Price {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
}

/// List prices as of December 2026. MODEL_PRICE overrides them.
pub fn list_price(model: &str) -> Option<Price> {
    let (input, cache_read, output) = match model {
        "claude-opus-5-6" | "claude-opus-5-5" => (4.0, 0.20, 20.0),
        "claude-sonnet-5-6" | "claude-sonnet-5-5" => (2.0, 0.10, 10.0),
        "claude-fable-5-2" => (8.0, 0.20, 40.0),
        "claude-opus-5" | "claude-opus-4-8" => (5.0, 0.50, 25.0),
        "claude-sonnet-5" => (2.0, 0.20, 10.0),
        _ => return None,
    };
    Some(Price { input, cache_read, cache_write: input * 1.25, output })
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

fn need(name: &str) -> Result<String> {
    var(name).with_context(|| format!("{name} is not set"))
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let model = or("MODEL", "claude-opus-5-6".to_string())?;
        let price = match var("MODEL_PRICE") {
            Some(v) => {
                let p: Vec<f64> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                let [input, cache_read, cache_write, output] = p[..] else {
                    bail!("MODEL_PRICE must be: input,cache_read,cache_write,output (USD per million tokens)");
                };
                Price { input, cache_read, cache_write, output }
            }
            None => list_price(&model).with_context(|| format!("no known price for {model}: set MODEL_PRICE"))?,
        };
        let effort = or("EFFORT", "medium".to_string())?;
        if !["low", "medium", "high", "xhigh", "max"].contains(&effort.as_str()) {
            bail!("EFFORT must be low, medium, high, xhigh or max");
        }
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
            model,
            effort,
            api_url: var("ANTHROPIC_BASE_URL"),
            price,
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
            context_limit: or("CONTEXT_LIMIT", 150_000)?,
            retry_seconds: or("RETRY_SECONDS", 60)?,
            agent_prefix: or("AGENT_PREFIX", "agent".into())?,
            agent_image: or("AGENT_IMAGE", "agent-hub-agent".into())?,
            agent_network: or("AGENT_NETWORK", "agents".into())?,
            internal_url: or("INTERNAL_URL", "http://hub:8080".into())?,
            agent_memory: or("AGENT_MEMORY", "2g".into())?,
            agent_cpus: or("AGENT_CPUS", "2".into())?,
            ntfy,
            parent_url: var("PARENT_URL"),
        })
    }
}
