//! What happened in each run, as one text file per run. Agents see their own under `~/logs`,
//! read-only, and those of their descendants under `~/children`. The web UI shows the same files.

use crate::{Hub, db::now, docker};
use anyhow::Result;
use serde_json::Value;
use std::{fs, io::Write, path::PathBuf};

/// The file name of a run's log. Sorts by time.
pub fn name(run: i64, started_at: i64) -> String {
    let day = chrono::DateTime::from_timestamp(started_at, 0).unwrap_or_default().format("%Y-%m-%d");
    format!("{day}-{run:06}.txt")
}

pub struct Log(PathBuf);

impl Log {
    pub fn create(hub: &Hub, agent: i64, run: i64) -> Result<Self> {
        let dir = docker::dir(hub, agent)?.join("logs");
        fs::create_dir_all(&dir)?;
        Ok(Log(dir.join(name(run, hub.db.run(run)?.1))))
    }

    /// Adds content blocks as the API knows them.
    pub fn add(&self, who: &str, blocks: &impl serde::Serialize) -> Result<()> {
        let time = chrono::DateTime::from_timestamp(now(), 0).unwrap_or_default().format("%H:%M:%S");
        let text = text(&format!("{time} "), who, &serde_json::to_value(blocks)?);
        fs::OpenOptions::new().create(true).append(true).open(&self.0)?.write_all(text.as_bytes())?;
        Ok(())
    }
}

/// Content blocks as text, each with a title.
pub fn text(time: &str, who: &str, blocks: &Value) -> String {
    let mut text = String::new();
    for block in blocks.as_array().into_iter().flatten() {
        let (title, body) = readable(who, block);
        if !body.is_empty() {
            // The body must not be able to fake a title.
            let body = format!("\n{body}");
            text += &format!("=== {time}{title} ==={}\n\n", body.trim_end().replace("\n===", "\n ==="));
        }
    }
    text
}

fn readable(who: &str, block: &Value) -> (String, String) {
    let string = |v: &Value| v.as_str().map(String::from).unwrap_or_else(|| v.to_string());
    match block["type"].as_str().unwrap_or_default() {
        "text" => (who.into(), string(&block["text"])),
        "thinking" => ("thinking".into(), string(&block["thinking"])),
        "tool_use" if block["name"] == "bash" => {
            let place = block["input"]["agent"].as_str().map(|a| format!(" in {a}")).unwrap_or_default();
            (format!("bash{place}"), format!("$ {}", string(&block["input"]["command"])))
        }
        "tool_use" => (string(&block["name"]), serde_json::to_string_pretty(&block["input"]).unwrap_or_default()),
        "tool_result" => {
            let title = if block["is_error"] == true { "error" } else { "result" };
            let content = match block["content"].as_array() {
                Some(parts) => parts.iter().filter(|p| p["type"] == "text").map(|p| string(&p["text"])).collect::<Vec<_>>().join("\n"),
                None => string(&block["content"]),
            };
            (title.into(), content)
        }
        "redacted_thinking" | "image" => (String::new(), String::new()),
        other => (other.into(), block.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blocks_are_readable() {
        let bash = json!({"type": "tool_use", "name": "bash", "input": {"command": "ls\npwd", "agent": "x/y"}});
        assert_eq!(readable("agent", &bash), ("bash in x/y".into(), "$ ls\npwd".into()));
        let failed = json!({"type": "tool_result", "content": "no", "is_error": true});
        assert_eq!(readable("hub", &failed), ("error".into(), "no".into()));
        let parts = json!({"type": "tool_result", "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]});
        assert_eq!(readable("hub", &parts), ("result".into(), "a\nb".into()));
        assert_eq!(name(12, 1_798_281_868), "2026-12-26-000012.txt");
    }
}
