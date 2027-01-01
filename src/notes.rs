//! Shows the human what an agent remembers: MEMORY.md and everything in notes/.

use crate::{Hub, docker, secrets};
use anyhow::{Context, Result, ensure};
use rustix::fs::{Dir, FileType, Mode, OFlags, ResolveFlags, fstat, openat2};
use serde::Serialize;
use std::{fs::File, io::Read, path::Path};

/// Agents see no more than this of it.
pub const MEMORY_SHOWN: usize = 30_000;
const MAX_SIZE: u64 = 1 << 20;
const MAX_FILES: usize = 500;

#[derive(Serialize, Debug, PartialEq)]
pub struct Note {
    path: String,
    size: i64,
    changed_at: i64,
}

/// The agent's files, MEMORY.md first. Files that don't exist are left out.
pub fn list(hub: &Hub, agent: i64) -> Result<Vec<Note>> {
    if hub.db.agent(agent)?.state == "destroyed" {
        return Ok(vec![]); // there may be a new agent with the same name
    }
    let Ok(home) = File::open(docker::dir(hub, agent)?.join("home")) else { return Ok(vec![]) };
    let mut found = vec![];
    add(&home, "MEMORY.md", 0, &mut found);
    add(&home, "notes", 0, &mut found);
    found.sort_by(|a, b| a.path.cmp(&b.path)); // capitals come first
    Ok(found)
}

/// The text of one of them, without secrets.
pub fn read(hub: &Hub, agent: i64, path: &str) -> Result<String> {
    ensure!(hub.db.agent(agent)?.state != "destroyed", "the agent was destroyed");
    let text = read_file(&File::open(docker::dir(hub, agent)?.join("home"))?, path)?;
    secrets::hide(hub, agent, text)
}

fn read_file(home: &File, path: &str) -> Result<String> {
    let mut parts = path.split('/');
    let allowed = path == "MEMORY.md" || parts.next() == Some("notes") && parts.all(|p| p != "..");
    ensure!(allowed, "only MEMORY.md and notes can be shown");
    let file = open(home, path).with_context(|| format!("{path} does not exist or cannot be shown"))?;
    ensure!(file.metadata()?.is_file(), "{path} is not a file");
    let mut bytes = vec![];
    file.take(MAX_SIZE).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The agent controls everything in its home, so nothing on the path may be a symlink or lead out of it.
fn open(home: &File, path: &str) -> Option<File> {
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
    openat2(home, Path::new(path), flags, Mode::empty(), resolve).ok().map(File::from)
}

fn add(home: &File, path: &str, depth: usize, found: &mut Vec<Note>) {
    let Some(file) = open(home, path) else { return };
    let Ok(stat) = fstat(&file) else { return };
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile if found.len() < MAX_FILES => {
            found.push(Note { path: path.into(), size: stat.st_size, changed_at: stat.st_mtime });
        }
        FileType::Directory if depth < 5 => {
            let Ok(entries) = Dir::read_from(&file) else { return };
            for entry in entries.flatten().take(MAX_FILES) {
                // A name that is not valid text cannot be asked for.
                if let Ok(name) = entry.file_name().to_str()
                    && name != "."
                    && name != ".."
                {
                    add(home, &format!("{path}/{name}"), depth + 1, found);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn nothing_outside_is_shown() {
        let dir = std::env::temp_dir().join(format!("agent-hub-notes-{}", std::process::id()));
        fs::create_dir_all(dir.join("home/notes/deep")).unwrap();
        fs::write(dir.join("outside"), "hub").unwrap();
        fs::write(dir.join("home/notes/deep/a.md"), "hi").unwrap();
        fs::write(dir.join("home/private"), "x").unwrap();
        symlink("../outside", dir.join("home/MEMORY.md")).unwrap();
        symlink("../..", dir.join("home/notes/up")).unwrap();
        let home = File::open(dir.join("home")).unwrap();
        let mut found = vec![];
        add(&home, "MEMORY.md", 0, &mut found);
        add(&home, "notes", 0, &mut found);
        assert_eq!(found.iter().map(|n| &*n.path).collect::<Vec<_>>(), ["notes/deep/a.md"]);
        assert_eq!(read_file(&home, "notes/deep/a.md").unwrap(), "hi");
        for path in ["MEMORY.md", "notes/up/outside", "notes/../../outside", "notes/../private", "private", "/etc/passwd", "notes/deep"] {
            assert!(read_file(&home, path).is_err(), "{path}");
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
