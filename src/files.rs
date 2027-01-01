//! Files and folders in messages. They go through the hub's disk, never through its memory, and folders
//! travel as archives. Agents find them in ~/received.

use crate::{Defer, Hub, db::{Agent, now}, docker};
use anyhow::{Context, Result, ensure};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

pub const MAX_ATTACHED: usize = 10;
pub const MAX_SIZE: u64 = 500 << 20;
const MAX_TIME: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Shared {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub folder: bool,
    /// In bytes. Of the archive if it is a folder.
    #[serde(default)]
    pub size: u64,
    /// The human can download it.
    #[serde(default)]
    pub kept: bool,
}

/// What nobody has sent yet, or what is on its way from one agent to another.
fn pending(hub: &Hub) -> PathBuf {
    hub.cfg.data_dir.join("uploads/pending")
}

fn kept(hub: &Hub) -> PathBuf {
    hub.cfg.data_dir.join("uploads/files")
}

/// At startup: nobody comes back for these.
pub fn clear_pending(hub: &Hub) -> Result<()> {
    std::fs::remove_dir_all(pending(hub)).ok();
    std::fs::create_dir_all(pending(hub))?;
    Ok(std::fs::create_dir_all(kept(hub))?)
}

fn new_id() -> String {
    format!("{}-{:08x}", now(), rand::random::<u32>())
}

fn check_id(id: &str) -> Result<()> {
    ensure!(!id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'), "no such file");
    Ok(())
}

/// Names end up in paths and in what agents read.
fn clean(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        let c = if c.is_control() || "/\\<>\"".contains(c) { '_' } else { c };
        if out.len() + c.len_utf8() > 200 {
            break;
        }
        out.push(c);
    }
    if out.is_empty() || out == "." || out == ".." { "file".into() } else { out }
}

/// Saves what the browser sends. Returns its id and size.
pub async fn upload<B, E>(hub: &Hub, mut body: impl Stream<Item = Result<B, E>> + Unpin) -> Result<(String, u64)>
where
    B: AsRef<[u8]>,
    E: std::error::Error + Send + Sync + 'static,
{
    let id = new_id();
    let part = pending(hub).join(format!("{id}.part"));
    let _remove = Defer(|| drop(std::fs::remove_file(&part))); // also if the browser goes away
    let mut file = fs::File::create(&part).await?;
    let mut size = 0;
    while let Some(bytes) = body.next().await {
        let bytes = bytes?;
        size += bytes.as_ref().len() as u64;
        ensure!(size <= MAX_SIZE, "it is larger than {} MB", MAX_SIZE >> 20);
        file.write_all(bytes.as_ref()).await?;
    }
    file.flush().await?;
    fs::rename(&part, pending(hub).join(&id)).await?;
    Ok((id, size))
}

/// Checks what the browser says about its uploads.
pub async fn uploaded(hub: &Hub, files: Vec<Shared>) -> Result<Vec<Shared>> {
    ensure!(files.len() <= MAX_ATTACHED, "a message can have up to {MAX_ATTACHED} files");
    let mut checked = vec![];
    for f in files {
        check_id(&f.id)?;
        let size = fs::metadata(pending(hub).join(&f.id)).await.context("the file is gone. Add it again")?.len();
        checked.push(Shared { name: clean(&f.name), size, kept: true, ..f });
    }
    Ok(checked)
}

/// Gets a file or folder out of an agent's container. Folders become a zip file for the human, because every
/// system opens those, and a tar file for agents, which keeps links and permissions.
pub async fn take(hub: &Hub, agent: &Agent, path: &str, for_human: bool) -> Result<Shared> {
    docker::ensure(hub, agent).await?;
    let path = match path.strip_prefix("~/") {
        Some(rest) => format!("./{rest}"),
        None if path == "~" => ".".into(),
        None => path.into(),
    };
    let find = r#"cd ~ && p=$(realpath -e -- "$0") && if [ -d "$p" ]; then echo "d$p"; elif [ -f "$p" ]; then echo "f$p"; else echo "$0 is not a file or folder" >&2; exit 1; fi"#;
    let found = docker::exec(hub, agent.id, &["bash", "-c", find, &path], "").await?;
    let found = found.trim_end_matches('\n');
    let (folder, path) = (found.starts_with('d'), &found[1..]);
    ensure!(path != "/", "this is the whole container");
    // tar returns 1 if a file changed meanwhile, which is normal in a folder somebody works in.
    let script = match (folder, for_human) {
        (false, _) => r#"exec cat -- "$0""#,
        (true, false) => r#"tar -cf - -C "$(dirname -- "$0")" -- "$(basename -- "$0")"; [ $? -le 1 ]"#,
        (true, true) => {
            r#"set -o pipefail; { tar -cf - -C "$(dirname -- "$0")" -- "$(basename -- "$0")"; [ $? -le 1 ]; } | bsdtar --format zip -cf - @-"#
        }
    };
    let id = new_id();
    let part = pending(hub).join(format!("{id}.part"));
    let _remove = Defer(|| drop(std::fs::remove_file(&part)));
    let copy = async {
        let mut child = docker::spawn(hub, agent.id, &["bash", "-c", script, path], None)?;
        let mut file = fs::File::create(&part).await?;
        let mut out = child.stdout.take().context("no output")?.take(MAX_SIZE + 1);
        let size = tokio::io::copy(&mut out, &mut file).await?;
        ensure!(size <= MAX_SIZE, "it is larger than {} MB", MAX_SIZE >> 20); // which also ends the program
        file.flush().await?;
        let end = child.wait_with_output().await?;
        ensure!(end.status.success(), "cannot read it: {}", String::from_utf8_lossy(&end.stderr).trim());
        Ok(size)
    };
    let size = timeout(MAX_TIME, copy).await.context("copying took too long")??;
    fs::rename(&part, pending(hub).join(&id)).await?;
    let name = clean(path.rsplit('/').next().unwrap_or_default());
    Ok(Shared { id, name, folder, size, kept: for_human })
}

/// Puts the files of a message into ~/received of the agent that gets it, if it is one, and keeps those
/// that the human sends or gets.
pub async fn deliver(hub: &Hub, to: Option<i64>, files: &[Shared]) -> Result<()> {
    for f in files {
        let path = pending(hub).join(&f.id);
        if let Some(agent) = to {
            docker::ensure(hub, &hub.db.agent(agent)?).await?;
            let put = if f.folder {
                r#"mkdir -p "$d/$1" && bsdtar -xf - --no-same-owner --strip-components 1 -C "$d/$1""#
            } else {
                r#"mkdir -p "$d" && cat >"$d/$1""#
            };
            let script = format!(r#"d=~/received/$0; {{ {put}; }} || {{ rm -rf "$d"; exit 1; }}"#);
            let input = std::fs::File::open(&path)?;
            let child = docker::spawn(hub, agent, &["bash", "-c", &script, &f.id, &f.name], Some(input))?;
            let end = timeout(MAX_TIME, child.wait_with_output()).await.context("copying took too long")??;
            ensure!(end.status.success(), "{} could not be delivered: {}", f.name, String::from_utf8_lossy(&end.stderr).trim());
        }
        if !f.kept {
            fs::remove_file(&path).await?;
        }
    }
    // Only when all have arrived, so that the human can try again.
    for f in files.iter().filter(|f| f.kept) {
        fs::rename(pending(hub).join(&f.id), kept(hub).join(&f.id)).await?;
    }
    Ok(())
}

/// For a download.
pub async fn open(hub: &Hub, id: &str) -> Result<(fs::File, u64)> {
    check_id(id)?;
    let file = fs::File::open(kept(hub).join(id)).await.context("no such file")?;
    let size = file.metadata().await?.len();
    Ok((file, size))
}

/// What the agent that got the message reads about it.
pub fn describe(f: &Shared, received: bool) -> String {
    let Shared { id, name, .. } = f;
    match (received, f.folder) {
        (true, true) => format!("[folder: ~/received/{id}/{name}/]"),
        (true, false) => format!("[file: ~/received/{id}/{name}, {}]", size(f.size)),
        (false, true) => format!("[with the folder {name}]"),
        (false, false) => format!("[with the file {name}]"),
    }
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1000 => format!("{bytes} bytes"),
        1000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

/// Only reads, for the browser.
pub fn stream(file: fs::File) -> axum::body::Body {
    axum::body::Body::from_stream(futures_util::stream::unfold(Some(file), |file| async {
        let mut file = file?;
        let mut buffer = vec![0; 64 << 10];
        match file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(n) => {
                buffer.truncate(n);
                Some((Ok(buffer), Some(file)))
            }
            Err(e) => Some((Err(e), None)),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_harmless() {
        let cases = [("a b.pdf", "a b.pdf"), ("../x", ".._x"), ("..", "file"), (" ", "file"), ("a\n</message>", "a___message_"), ("-rf", "-rf")];
        for (name, want) in cases {
            assert_eq!(clean(name), want);
        }
        assert!(clean(&"ü".repeat(300)).len() <= 200);
        for id in ["", "../x", "a/b", "1.part"] {
            assert!(check_id(id).is_err());
        }
        assert!(check_id(&new_id()).is_ok());
    }
}
