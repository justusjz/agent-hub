//! Keeps agents from filling the disk. Works on any file system, but not instantly: an agent
//! can write for some seconds before it is noticed.

use crate::{
    Hub,
    db::{Agent, From},
    docker,
};
use anyhow::Result;
use std::{collections::HashMap, path::Path, sync::Arc, time::Duration};
use tokio::time::{Instant, sleep};

pub const GB: f64 = 1e9;

/// Growth below this is not what fills a disk.
const RUNAWAY: u64 = 50_000_000;

pub async fn watch(hub: Arc<Hub>) {
    let mut next = Instant::now();
    let mut told = false;
    // Sizes when there was last enough space. Growth counts from there, so that slow writers are found too.
    let mut baseline = HashMap::new();
    loop {
        let low = low_space(&hub);
        if low || Instant::now() >= next {
            if let Err(e) = check(&hub, low, &mut told, &mut baseline).await {
                eprintln!("checking disk usage: {e:#}");
            }
            next = Instant::now() + Duration::from_secs(hub.cfg.disk_check_seconds);
        }
        sleep(Duration::from_secs(hub.cfg.disk_check_seconds.min(5))).await;
    }
}

/// Looks at the data directory and at Docker's storage, which is where the hub's own `/` is.
fn low_space(hub: &Hub) -> bool {
    [hub.cfg.data_dir.as_path(), Path::new("/")].iter().any(|path| match rustix::fs::statvfs(*path) {
        Ok(s) => {
            let (free, size) = ((s.f_bavail * s.f_frsize) as f64, (s.f_blocks * s.f_frsize) as f64);
            free < hub.cfg.disk_reserve.map_or((size / 10.0).min(10.0 * GB), |gb| gb * GB)
        }
        Err(_) => false,
    })
}

async fn check(hub: &Hub, low: bool, told: &mut bool, baseline: &mut HashMap<i64, u64>) -> Result<()> {
    let mut sizes = HashMap::new();
    let mut fastest: Option<(u64, Agent)> = None;
    for a in hub.db.agents()? {
        // An agent can disappear while its files are counted.
        let Ok(size) = docker::disk_usage(hub, &a).await else { continue };
        let before = *baseline.entry(a.id).or_insert(size);
        sizes.insert(a.id, size);
        enforce(hub, &a, size).await?;
        let growth = size.saturating_sub(before);
        if growth > fastest.as_ref().map_or(RUNAWAY, |f| f.0) {
            fastest = Some((growth, a));
        }
    }
    *hub.disk.lock().unwrap() = sizes.clone();

    if !low {
        *told = false;
        *baseline = sizes;
        return Ok(());
    }
    if let Some((growth, a)) = fastest {
        let why = format!("the machine's disk is almost full and it has written {:.2} GB since there was enough space", growth as f64 / GB);
        baseline.insert(a.id, sizes[&a.id]);
        stop(hub, &a, &why).await?;
    }
    if !*told {
        *told = true;
        let text = "The machine's disk is almost full. While it is, I stop agents that write a lot.";
        hub.post(From::Hub, None, text, &[])?;
    }
    Ok(())
}

async fn enforce(hub: &Hub, a: &Agent, size: u64) -> Result<()> {
    let limit = a.disk_limit * GB;
    let used = size as f64;
    if used < limit * 0.8 {
        if a.disk_mark > 0 {
            hub.db.mark_disk(a.id, 0)?;
        }
    } else if used <= limit {
        if a.disk_mark == 0 {
            hub.db.mark_disk(a.id, 1)?;
            let text = format!(
                "You use {:.2} of {:.2} GB of disk space. Clean up. Above the limit, I stop your container.",
                used / GB,
                a.disk_limit
            );
            hub.post(From::Hub, Some(a.id), &text, &[])?;
        }
    } else if a.disk_mark <= 1 || used > a.disk_mark as f64 + limit * 0.05 {
        // Once stopped, it may run again above its limit to clean up, as long as it does not grow.
        hub.db.mark_disk(a.id, size as i64)?;
        stop(hub, a, &format!("it used {:.2} of {:.2} GB of disk space", used / GB, a.disk_limit)).await?;
    }
    Ok(())
}

async fn stop(hub: &Hub, a: &Agent, why: &str) -> Result<()> {
    hub.db.stop(a.id)?;
    hub.abort(a.id);
    docker::stop(hub, a).await?;
    let how = if a.parent_id.is_some() {
        "Clean up with bash and its `agent` parameter, which starts the container again, or raise the limit with \
         configure_agent. Then post it a message to start it again."
    } else {
        "Raise its limit in the web UI, or post it a message to start it again and clean up."
    };
    let text = format!("I stopped {:?} and its container because {why}. {how}", hub.db.path(a.id)?.join("/"));
    hub.post(From::Hub, a.parent_id, &text, &[])?;
    Ok(())
}
