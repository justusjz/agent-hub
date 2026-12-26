//! Passwords and tokens. Each is a file in `~/secrets` of the agent that uses it, and nowhere else.
//! Agents use them without seeing them: their values are hidden in everything the model reads.

use crate::{Hub, db::Agent, docker};
use anyhow::{Context, Result, ensure};
use rustix::fs::{Dir, FileType, Mode, OFlags, fstat, openat};
use std::{collections::BTreeMap, fs::File, io::Read, path::Path};

/// Shorter values would also match ordinary text.
const MIN_HIDDEN: usize = 8;
const MAX_SIZE: u64 = 64 * 1024;
const MAX_COUNT: usize = 200;

/// Stores a secret, or deletes it if there is no value.
pub async fn set(hub: &Hub, agent: &Agent, name: &str, value: Option<&str>) -> Result<()> {
    let ok = (1..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
    ensure!(ok, "invalid name {name:?}: use up to 64 letters, digits, dots, dashes and underscores");
    docker::ensure(hub, agent).await?;
    // Written inside the container, where a symlink made by the agent leads nowhere else.
    let Some(value) = value else {
        return docker::exec(hub, agent.id, &["rm", "-f", "--", &format!("/home/agent/secrets/{name}")], "").await.map(drop);
    };
    let value = value.replace("\r\n", "\n");
    let value = value.trim_matches('\n');
    ensure!(!value.trim().is_empty(), "the value is empty");
    ensure!(value.len() as u64 <= MAX_SIZE, "the value is too long");
    // Keys need the newline at the end, but in a token it would be in the way.
    let end = if value.contains('\n') { "\n" } else { "" };
    let script = "umask 077 && mkdir -p ~/secrets && cat >~/secrets/.new && mv -fT ~/secrets/.new ~/secrets/$0";
    docker::exec(hub, agent.id, &["bash", "-c", script, name], &format!("{value}{end}")).await.map(drop)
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

/// Copies one of the agent's secrets to a child.
pub async fn share(hub: &Hub, me: &Agent, name: &str, child: &Agent) -> Result<()> {
    let secrets = get(hub, me.id)?;
    let value = secrets.get(name).with_context(|| format!("there is no file ~/secrets/{name}"))?;
    set(hub, child, name, Some(value)).await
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
