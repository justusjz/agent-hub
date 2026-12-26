//! Commands of agents. One that takes longer than a few seconds continues in the background as a
//! task, so that agents stay responsive. When it ends, the agent gets a message.
//! The work happens in `task.sh`, inside the container, so tasks survive a restart of the hub.

use crate::{
    Hub,
    db::{Agent, From, Task, now},
    docker,
};
use anyhow::{Context, Result};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, timeout};

/// Runs a command of agent `me` in the container of `place`, which is `me` or a descendant.
pub async fn run(hub: &Arc<Hub>, me: &Agent, place: &Agent, command: String) -> Result<String> {
    docker::ensure(hub, place).await?;
    let id = hub.db.create_task(me.id, place.id, &command)?;
    let task = Task { id, agent_id: me.id, place_id: place.id, command, started_at: now() };
    // On its own, so that the task is still looked after if the agent's run is aborted.
    tokio::spawn(start(hub.clone(), task)).await?
}

async fn start(hub: Arc<Hub>, task: Task) -> Result<String> {
    let started = timeout(Duration::from_secs(60), script(&hub, &task, "start", &task.command)).await;
    let (status, output) = match started.context("the container does not respond").flatten() {
        Ok(result) => result,
        Err(e) => {
            hub.db.delete_task(task.id)?;
            return Err(e);
        }
    };
    if let Some(pid) = status.strip_prefix("running ") {
        let id = task.id;
        let place = place(&hub, &task)?;
        tokio::spawn(watch(hub, task));
        return Ok(format!(
            "[Still running, continues in the background as task {id}. You get a message when it ends. Its output is in \
             /tmp/tasks/{id}{place}. To kill it, run: kill -- -{pid}. The output so far:]\n{output}"
        ));
    }
    hub.db.delete_task(task.id)?;
    Ok(match status.as_str() {
        "ended 0" if output.is_empty() => "(no output)".into(),
        "ended 0" => output,
        _ => format!("{output}\n[{}]", describe(&status)),
    })
}

/// Waits until a background task ends, and tells the agent.
pub async fn watch(hub: Arc<Hub>, task: Task) {
    let mut result = script(&hub, &task, "watch", "").await;
    for _ in 0..3 {
        if result.is_ok() {
            break;
        }
        // Docker had a problem or the container is gone.
        sleep(Duration::from_secs(3)).await;
        result = script(&hub, &task, "watch", "").await;
    }
    let (status, output) = result.unwrap_or(("lost".into(), String::new()));
    let told = (|| {
        if !hub.db.delete_task(task.id)? {
            return Ok(()); // the agent was destroyed
        }
        let command: String = task.command.chars().take(200).collect();
        let text = format!(
            "Task {}{} {} after {} seconds: {command}\n\n{output}",
            task.id,
            place(&hub, &task)?,
            describe(&status),
            now() - task.started_at
        );
        let text = crate::secrets::hide(&hub, task.agent_id, text)?;
        hub.post(From::Task(task.id), Some(task.agent_id), text.trim_end(), &[]).map(drop)
    })();
    if let Err(e) = told as Result<()> {
        eprintln!("task {}: {e:#}", task.id);
    }
}

/// Kills everything the agent has running in the background.
pub async fn kill_all(hub: &Hub, agent: i64) -> Result<()> {
    for task in hub.db.tasks(Some(agent))? {
        script(hub, &task, "kill", "").await.ok();
    }
    Ok(())
}

fn describe(status: &str) -> String {
    match status.split_once(' ') {
        Some(("ended", "0")) => "succeeded".into(),
        Some(("ended", "137")) => "was killed or ran out of memory".into(),
        Some(("ended", code)) => format!("ended with exit code {code}"),
        _ if status == "killed" => "was killed".into(),
        _ => "was lost because its container stopped".into(),
    }
}

/// Where the task runs, if that is not the agent's own container.
fn place(hub: &Hub, task: &Task) -> Result<String> {
    if task.place_id == task.agent_id {
        return Ok(String::new());
    }
    Ok(format!(" in the container of {:?}", hub.db.path(task.place_id)?.join("/")))
}

/// Returns the first line and the rest.
async fn script(hub: &Hub, task: &Task, action: &str, stdin: &str) -> Result<(String, String)> {
    let id = task.id.to_string();
    let program = ["bash", "-c", include_str!("task.sh"), "task", action, &id];
    let out = docker::exec(hub, task.place_id, &program, stdin).await?;
    if action == "kill" {
        return Ok(Default::default());
    }
    let (status, output) = out.split_once('\n').context("the command could not be started")?;
    Ok((status.into(), output.trim_end().into()))
}
