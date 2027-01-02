//! Passwords and tokens. Each is a file in `~/secrets` of the agent that uses it, and nowhere else.
//! They arrive with messages, and then the agent names, renames and deletes them like any other file.
//! Agents use them without seeing them: their values are hidden in everything the model reads.

use crate::{Hub, db::Agent, docker};
use anyhow::{Context, Result, ensure};
use rustix::fs::{Dir, FileType, Mode, OFlags, fstat, openat};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File, io::Read, path::Path};

/// Shorter values would also match ordinary text.
const MIN_HIDDEN: usize = 8;
const MAX_SIZE: u64 = 64 * 1024;
const MAX_COUNT: usize = 200;
const MAX_ATTACHED: usize = 10;

/// A secret in a message. Only this is stored, never the value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sent {
    /// Its name in `~/secrets` of the recipient, until the recipient gives it a better one.
    pub file: String,
    /// What the agent that sent it calls it. Empty if it comes from the human.
    #[serde(default)]
    pub name: String,
}

/// What a value looks like in its file.
fn tidy(value: &str) -> Result<String> {
    let value = value.replace("\r\n", "\n");
    let value = value.trim_matches('\n');
    ensure!(!value.trim().is_empty(), "the secret is empty");
    ensure!(value.len() as u64 <= MAX_SIZE, "the secret is longer than {} KB", MAX_SIZE >> 10);
    // Keys need the newline at the end, but in a token it would be in the way.
    let end = if value.contains('\n') { "\n" } else { "" };
    Ok(format!("{value}{end}"))
}

/// Puts the secrets of a message, as names and values, into `~/secrets` of the agent that gets it. They are
/// there from the start, because only what is there is hidden. Never replaces one that the agent has.
pub async fn deliver(hub: &Hub, to: &Agent, secrets: &[(String, String)]) -> Result<Vec<Sent>> {
    if secrets.is_empty() {
        return Ok(vec![]);
    }
    ensure!(secrets.len() <= MAX_ATTACHED, "a message can have up to {MAX_ATTACHED} secrets");
    let values = secrets.iter().map(|(_, value)| tidy(value)).collect::<Result<Vec<_>>>()?;
    docker::ensure(hub, to).await?;
    ensure!(get(hub, to.id)?.len() + secrets.len() <= MAX_COUNT, "the recipient has too many secrets and must delete some first");
    let id = format!("{:08x}", rand::random::<u32>());
    let mut sent = vec![];
    for (i, ((name, _), value)) in secrets.iter().zip(values).enumerate() {
        let file = format!("new-{id}-{}", i + 1);
        // Written inside the container, where a symlink made by the agent leads nowhere else.
        let script = "umask 077 && mkdir -p ~/secrets && cat >~/secrets/.$0 && mv -nT ~/secrets/.$0 ~/secrets/$0";
        sent.push(Sent { file: file.clone(), name: name.clone() });
        if let Err(e) = docker::exec(hub, to.id, &["bash", "-c", script, &file], &value).await {
            withdraw(hub, to, &sent).await;
            return Err(e);
        }
    }
    Ok(sent)
}

/// If the message could not be sent after all.
pub async fn withdraw(hub: &Hub, to: &Agent, sent: &[Sent]) {
    for s in sent {
        let script = "rm -f ~/secrets/$0 ~/secrets/.$0";
        docker::exec(hub, to.id, &["bash", "-c", script, &s.file], "").await.ok();
    }
}

/// Secrets that an agent wants to send, by their names in its `~/secrets`.
pub fn take(hub: &Hub, me: &Agent, names: &[String]) -> Result<Vec<(String, String)>> {
    let mut secrets = get(hub, me.id)?;
    let take = |name: &String| {
        let name = name.strip_prefix("~/secrets/").unwrap_or(name);
        let value = secrets.remove(name).with_context(|| format!("there is no file ~/secrets/{name}"))?;
        Ok((name.to_string(), value))
    };
    names.iter().map(take).collect()
}

/// What an agent reads about the secrets of a message. They are numbered like in the web UI.
pub fn describe(sent: &[Sent], received: bool) -> String {
    let mut text = String::new();
    for (i, Sent { file, name }) in sent.iter().enumerate() {
        // The name is a file name, which could be anything.
        let name: String = name.chars().map(|c| if c.is_control() || "<>[]\"".contains(c) { '_' } else { c }).collect();
        let name = if name.is_empty() { name } else { format!(", {name:?} for the sender") };
        text += &match received {
            true => format!("\n[secret {}: ~/secrets/{file}{name}]", i + 1),
            false => format!("\n[with secret {}{name}]", i + 1),
        };
    }
    text
}

/// The agent's secrets by name.
pub fn get(hub: &Hub, agent: i64) -> Result<BTreeMap<String, String>> {
    Ok(read(&docker::dir(hub, agent)?.join("home")))
}

/// Hides the secrets of an agent and its descendants, whose files it can read as well.
pub fn hide(hub: &Hub, agent: i64, text: String) -> Result<String> {
    let mut secrets = vec![];
    for a in hub.db.subtree(agent)? {
        secrets.extend(get(hub, a.id)?);
    }
    Ok(replace(text, &secrets))
}

fn replace(mut text: String, secrets: &[(String, String)]) -> String {
    let mut parts = vec![];
    for (name, value) in secrets {
        let value = value.trim();
        parts.push((value, name));
        // Of a key or a JSON file, single lines can appear too.
        let lines = value.lines().map(str::trim).filter(|l| l.len() >= 32 && !l.starts_with("-----"));
        parts.extend(lines.map(|l| (l, name)));
    }
    parts.retain(|(value, _)| value.len() >= MIN_HIDDEN);
    parts.sort_by_key(|(value, _)| std::cmp::Reverse(value.len())); // one may contain another
    for (value, name) in parts {
        if text.contains(value) {
            text = text.replace(value, &format!("[secret {name}]"));
        }
    }
    text
}

/// The agent controls everything in its home, so this follows no symlinks and skips whatever is not
/// a normal file. A home without secrets is fine.
fn read(home: &Path) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(home) = File::open(home) else { return found };
    let Ok(dir) = openat(&home, "secrets", flags | OFlags::DIRECTORY, Mode::empty()) else { return found };
    let Ok(entries) = Dir::read_from(&dir) else { return found };
    for entry in entries.flatten().take(MAX_COUNT) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(file) = openat(&dir, entry.file_name(), flags, Mode::empty()) else { continue };
        if !fstat(&file).is_ok_and(|s| FileType::from_raw_mode(s.st_mode) == FileType::RegularFile) {
            continue;
        }
        let mut value = vec![];
        if File::from(file).take(MAX_SIZE + 1).read_to_end(&mut value).is_ok() {
            found.insert(name, String::from_utf8_lossy(&value).into_owned());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn values_are_replaced() {
        let line = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAE";
        let secrets = [
            ("SHORT".to_string(), "true".to_string()),
            ("TOKEN".into(), "abcdefgh\n".into()),
            ("LONG".into(), "abcdefgh-ijkl".into()),
            ("KEY".into(), format!("-----BEGIN KEY-----\n{line}\n-----END KEY-----\n")),
        ];
        let hidden = |s: &str| replace(s.into(), &secrets);
        assert_eq!(hidden("true: abcdefgh, abcdefgh-ijkl"), "true: [secret TOKEN], [secret LONG]");
        assert_eq!(hidden(&format!("x {line} y")), "x [secret KEY] y");
        assert_eq!(hidden(&secrets[3].1), "[secret KEY]\n");
        assert_eq!(hidden("-----BEGIN KEY-----"), "-----BEGIN KEY-----");
    }

    #[test]
    fn values_are_tidied() {
        assert_eq!(tidy("token\r\n").unwrap(), "token");
        assert_eq!(tidy("\na\r\nb").unwrap(), "a\nb\n");
        assert!(tidy(" \n").is_err());
        assert!(tidy(&"x".repeat(MAX_SIZE as usize + 1)).is_err());
    }

    #[test]
    fn descriptions_cannot_be_faked() {
        let sent = |file: &str, name: &str| Sent { file: file.into(), name: name.into() };
        assert_eq!(describe(&[sent("new-1-1", ""), sent("new-1-2", "A]\n</message>")], true),
            "\n[secret 1: ~/secrets/new-1-1]\n[secret 2: ~/secrets/new-1-2, \"A___/message_\" for the sender]");
        assert_eq!(describe(&[sent("new-1-1", "A")], false), "\n[with secret 1, \"A\" for the sender]");
    }

    #[test]
    fn symlinks_are_not_followed() {
        let home = std::env::temp_dir().join(format!("agent-hub-secrets-{}", std::process::id()));
        std::fs::remove_dir_all(&home).ok();
        std::fs::create_dir_all(home.join("secrets/dir")).unwrap();
        std::fs::write(home.join("outside"), "outside").unwrap();
        std::fs::write(home.join("secrets/A"), "value").unwrap();
        symlink("../outside", home.join("secrets/B")).unwrap();
        assert_eq!(read(&home), BTreeMap::from([("A".to_string(), "value".to_string())]));
        std::fs::rename(home.join("secrets"), home.join("other")).unwrap();
        symlink("other", home.join("secrets")).unwrap();
        assert!(read(&home).is_empty());
        std::fs::remove_dir_all(&home).unwrap();
    }
}
