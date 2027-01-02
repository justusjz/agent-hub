//! Agent containers, through the docker command line.

use crate::{Hub, db::Agent};
use anyhow::{Context, Result, bail};
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

/// How much of a command's output an agent sees: this many bytes from each end.
const KEEP: usize = 15_000;

/// Change this when containers get different mounts or options, so that old ones are replaced.
const LAYOUT: &str = "agent-hub.layout=2";

/// Of the CPU, when there is not enough for everyone. The hub and everything else on the machine has 1024, so that
/// it stays fast whatever the agents do. Agents can still use all that is left.
const CPU_SHARES: &str = "64";

fn container(hub: &Hub, id: i64) -> String {
    format!("{}-{id}", hub.cfg.agent_prefix)
}

async fn docker(args: &[&str]) -> Result<String> {
    let out = Command::new("docker").args(args).stdin(Stdio::null()).kill_on_drop(true).output().await?;
    if !out.status.success() {
        bail!("docker {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `<data>/agents/root/children/<name>/children/...`, each with `home` and `logs` next to `children`.
/// Agents only ever get `home` writable, so they cannot replace a directory on this path
/// with a symlink and have the hub mount something else.
pub fn dir(hub: &Hub, id: i64) -> Result<PathBuf> {
    let path = hub.db.path(id)?;
    Ok(hub.cfg.data_dir.join("agents").join(path.join("/children/")))
}

/// Where the log of a run is, also for destroyed agents.
pub fn log_file(hub: &Hub, run: i64) -> Result<PathBuf> {
    let (agent, started_at) = hub.db.run(run)?;
    let file = PathBuf::from("logs").join(crate::log::name(run, started_at));
    // A destroyed directory contains the descendants that were destroyed together with it.
    let (mut next, mut below) = (Some(agent), PathBuf::new());
    while let Some(id) = next {
        let a = hub.db.agent(id)?;
        let path = hub.cfg.data_dir.join("destroyed").join(format!("{id}-{}", a.name)).join(&below).join(&file);
        if path.exists() {
            return Ok(path);
        }
        below = PathBuf::from("children").join(a.name).join(below);
        next = a.parent_id;
    }
    Ok(dir(hub, agent)?.join(file))
}

/// Makes sure the agent's container exists and runs.
pub async fn ensure(hub: &Hub, agent: &Agent) -> Result<()> {
    let _lock = hub.docker_lock.lock().await;
    if hub.db.agent(agent.id)?.state == "destroyed" {
        bail!("agent {:?} was destroyed", agent.name);
    }
    let name = container(hub, agent.id);
    match docker(&["inspect", "-f", "{{.State.Running}}", &name]).await {
        Ok(s) if s == "true" => return Ok(()),
        Ok(_) => return docker(&["start", &name]).await.map(drop),
        Err(e) if e.to_string().to_lowercase().contains("no such") => {}
        Err(e) => return Err(e),
    }
    let dir = dir(hub, agent.id)?;
    let (home, children, logs) = (dir.join("home"), dir.join("children"), dir.join("logs"));
    for d in [&home, &children, &logs] {
        std::fs::create_dir_all(d)?;
    }
    let c = &hub.cfg;
    let [memory, swap] = memory(hub.memory_limit(&hub.db.agent(agent.id)?));
    let mut args: Vec<String> = [
        "run", "-d", "--init", "--restart", "unless-stopped", "--name", &name, "--hostname", &agent.name,
        "--label", "agent-hub", "--label", LAYOUT, "--network", &c.agent_network,
        "--memory", &memory, "--memory-swap", &swap, "--cpus", &c.agent_cpus, "--cpu-shares", CPU_SHARES, "--pids-limit", "1024",
        "--security-opt", "no-new-privileges", "--cap-drop", "ALL",
    ]
    .map(String::from)
    .to_vec();
    // What a package manager needs, and binding low ports.
    for cap in ["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETUID", "SETGID", "KILL", "SYS_CHROOT", "NET_BIND_SERVICE"] {
        args.extend(["--cap-add".into(), cap.into()]);
    }
    args.extend(["-v".into(), format!("{}:/home/agent", home.display())]);
    args.extend(["-v".into(), format!("{}:/home/agent/children:ro", children.display())]);
    args.extend(["-v".into(), format!("{}:/home/agent/logs:ro", logs.display())]);
    args.push(c.agent_image.clone());
    docker(&args.iter().map(String::as_str).collect::<Vec<_>>()).await.map(drop)
}

/// The values for Docker: RAM, and RAM plus swap.
fn memory(gb: f64) -> [String; 2] {
    let bytes = (gb * (1u64 << 30) as f64) as u64;
    [bytes, bytes * 2].map(|b| b.to_string())
}

/// Changes how much RAM an agent can use, also in its running container.
/// Without a new limit, this applies the current one, and the CPU shares to containers from before there were any.
pub async fn set_memory(hub: &Hub, id: i64, new: Option<f64>) -> Result<()> {
    let _lock = hub.docker_lock.lock().await;
    let gb = new.unwrap_or(hub.memory_limit(&hub.db.agent(id)?));
    if !(0.25..=4096.0).contains(&gb) {
        bail!("the RAM limit must be at least 0.25 GB");
    }
    let [ram, swap] = memory(gb);
    match docker(&["update", "--cpu-shares", CPU_SHARES, "--memory", &ram, "--memory-swap", &swap, &container(hub, id)]).await {
        Err(e) if !e.to_string().to_lowercase().contains("no such") => return Err(e),
        _ => {} // a container that does not exist yet gets the limit when it is created
    }
    new.map_or(Ok(()), |gb| hub.db.set_memory_limit(id, gb))
}

/// Stops the container and everything in it. `ensure` starts it again.
pub async fn stop(hub: &Hub, agent: &Agent) -> Result<()> {
    let _lock = hub.docker_lock.lock().await;
    docker(&["stop", "-t", "3", &container(hub, agent.id)]).await.map(drop)
}

/// Bytes in the agent's home directory plus what was written elsewhere in its container.
pub async fn disk_usage(hub: &Hub, agent: &Agent) -> Result<u64> {
    let written = docker(&["inspect", "--size", "-f", "{{.SizeRw}}", &container(hub, agent.id)]).await?;
    let home = dir(hub, agent.id)?.join("home");
    // Files can vanish while du runs, which it reports as an error but counts the rest.
    let out = Command::new("du").arg("-skx").arg(home).kill_on_drop(true).output().await?;
    let kb = String::from_utf8_lossy(&out.stdout).split_whitespace().next().and_then(|n| n.parse::<u64>().ok());
    Ok(written.parse::<u64>()? + kb.context("du printed nothing")? * 1024)
}

/// Called at startup: gets the current agent image and removes containers made from an older one.
/// `ensure` then creates them again.
pub async fn update(hub: &Hub) -> Result<()> {
    if let Err(e) = docker(&["pull", "-q", &hub.cfg.agent_image]).await {
        eprintln!("using the local agent image: {e:#}");
    }
    let (label, layout) = LAYOUT.split_once('=').unwrap();
    let image = docker(&["image", "inspect", "-f", "{{.Id}}", &hub.cfg.agent_image]).await?;
    let wanted = format!("{image} {layout}");
    let format = format!("{{{{.Image}}}} {{{{index .Config.Labels \"{label}\"}}}}");
    for a in hub.db.agents()? {
        let name = container(hub, a.id);
        if docker(&["inspect", "-f", &format, &name]).await.is_ok_and(|used| used != wanted) {
            docker(&["rm", "-f", &name]).await?;
        }
    }
    Ok(())
}

/// Removes the containers of destroyed agents and moves the topmost one's directory away.
pub async fn remove(hub: &Hub, agents: &[Agent], dir: PathBuf) -> Result<()> {
    let _lock = hub.docker_lock.lock().await;
    for a in agents {
        if let Err(e) = docker(&["rm", "-f", &container(hub, a.id)]).await {
            eprintln!("removing container of agent {}: {e:#}", a.id);
        }
    }
    let attic = hub.cfg.data_dir.join("destroyed");
    std::fs::create_dir_all(&attic)?;
    if dir.exists() {
        std::fs::rename(&dir, attic.join(format!("{}-{}", agents[0].id, agents[0].name)))?;
    }
    Ok(())
}

/// Starts a program in a container that is already running, with a file as its input.
pub fn spawn(hub: &Hub, id: i64, program: &[&str], stdin: Option<std::fs::File>) -> Result<tokio::process::Child> {
    Command::new("docker")
        .args(["exec", "-i", &container(hub, id)])
        .args(program)
        .stdin(stdin.map_or(Stdio::null(), Stdio::from))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting docker")
}

/// Runs a program in a container that is already running. Returns its standard output.
pub async fn exec(hub: &Hub, id: i64, program: &[&str], stdin: &str) -> Result<String> {
    let mut child = Command::new("docker")
        .args(["exec", "-i", &container(hub, id)])
        .args(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting docker")?;
    let mut pipe = child.stdin.take().unwrap();
    let write = async move { pipe.write_all(stdin.as_bytes()).await.ok() }; // and closes it
    let (_, out) = tokio::join!(write, child.wait_with_output());
    let out = out?;
    if !out.status.success() {
        bail!("docker exec: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into())
}

/// Reads a file in the agent's container. Relative paths start in the home directory.
pub async fn read_file(hub: &Hub, agent: &Agent, path: &str, max: u64) -> Result<Vec<u8>> {
    ensure(hub, agent).await?;
    let path = path.strip_prefix("~/").unwrap_or(path);
    let out = Command::new("docker")
        .args(["exec", "-w", "/home/agent", &container(hub, agent.id), "timeout", "20"])
        .args(["head", "-c", &(max + 1).to_string(), "--", path])
        .kill_on_drop(true)
        .output()
        .await?;
    if !out.status.success() {
        bail!("cannot read the file: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    if out.stdout.len() as u64 > max {
        bail!("the file is larger than {} MB", max >> 20);
    }
    Ok(out.stdout)
}

/// Runs a short bash script for the hub in the agent's container. Returns the combined output and exit code.
pub async fn bash(hub: &Hub, agent: &Agent, script: &str, secs: u64) -> Result<(String, i32)> {
    ensure(hub, agent).await?;
    // The script goes through stdin because a single argument is limited to 128 KB.
    let run = r#"exec 2>&1; script=$(cat); eval "$script" </dev/null"#;
    let mut child = Command::new("docker")
        .args(["exec", "-i", "-w", "/home/agent", &container(hub, agent.id)])
        .args(["timeout", "-k", "5", &secs.to_string(), "bash", "-c", run])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting docker")?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();

    let mut out = Clipped::default();
    let mut err = vec![];
    let work = async {
        stdin.write_all(script.as_bytes()).await.ok();
        drop(stdin);
        let read_out = async {
            let mut buf = vec![0; 65536];
            while let Ok(n @ 1..) = stdout.read(&mut buf).await {
                out.push(&buf[..n]);
            }
        };
        let read_err = async { (&mut stderr).take(10_000).read_to_end(&mut err).await.ok() };
        tokio::join!(read_out, read_err);
        child.wait().await
    };
    // The inner `timeout` normally ends the command. This one is for when docker itself hangs.
    let code = match timeout(Duration::from_secs(secs + 20), work).await {
        Ok(status) => status?.code().unwrap_or(-1),
        Err(_) => 124,
    };
    let mut text = out.text();
    text += &String::from_utf8_lossy(&err); // only docker's own errors, see `exec 2>&1`
    Ok((text, code))
}

/// Keeps the beginning and the end of a stream of any length.
#[derive(Default)]
struct Clipped {
    head: Vec<u8>,
    tail: Vec<u8>,
    dropped: usize,
}

impl Clipped {
    fn push(&mut self, data: &[u8]) {
        let n = data.len().min(KEEP - self.head.len());
        self.head.extend(&data[..n]);
        self.tail.extend(&data[n..]);
        if self.tail.len() > KEEP {
            let extra = self.tail.len() - KEEP;
            self.tail.drain(..extra);
            self.dropped += extra;
        }
    }

    fn text(&self) -> String {
        if self.dropped == 0 {
            return String::from_utf8_lossy(&[&self.head[..], &self.tail[..]].concat()).into();
        }
        format!(
            "{}\n[... {} bytes left out; write long output to a file and read parts of it ...]\n{}",
            String::from_utf8_lossy(&self.head),
            self.dropped,
            String::from_utf8_lossy(&self.tail)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_the_middle() {
        let mut c = Clipped::default();
        for i in 0..10_000 {
            c.push(format!("line {i}\n").as_bytes());
        }
        let text = c.text();
        assert!(text.starts_with("line 0\n") && text.ends_with("line 9999\n"));
        assert!(text.contains("bytes left out") && text.len() < 2 * KEEP + 200);

        let mut c = Clipped::default();
        c.push(&vec![b'x'; KEEP + 5]);
        assert_eq!(c.text().len(), KEEP + 5);
    }
}
