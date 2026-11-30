//! Debug event log: one JSON line per mdkb call, query text included.
//!
//! Off by default and machine-wide (`[telemetry] debug_events` in `daemon.toml`
//! or `MDKB_DEBUG_TELEMETRY=1`). It exists for the developer machine, where
//! the privacy-minimized `query_events` rows cannot say which query failed, who
//! sent it, or which call type it was. Events go to
//! `~/.mdkb/debug-events/<UTC day>.jsonl`, never into a store; files older than
//! the retention window are deleted when a new day's file starts.
//!
//! Recording is best-effort: a failed write never fails the call it describes.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;

/// Directory under `~/.mdkb` that holds the daily files.
pub const DEBUG_EVENTS_DIR: &str = "debug-events";

/// Environment variables that identify the calling agent session, in order.
/// The first one set wins; its name is recorded with the value.
const SESSION_ENV: &[&str] = &[
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_SESSION_ID",
    "TUIC_SESSION",
    "SESSION_ID",
];

/// One recorded call.
#[derive(Debug, Clone, Serialize)]
pub struct DebugEvent {
    /// Unix seconds.
    pub ts: i64,
    /// `cli`, `mcp` or `rpc` (daemon socket: hooks, routed CLI writes, apps).
    pub origin: &'static str,
    /// Command or tool name.
    pub op: String,
    /// Full arguments: argv for the CLI, the JSON params for MCP and RPC.
    pub args: Value,
    /// Working directory of the caller (CLI) or the repository root (RPC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// `<env var>=<value>` of the agent session, or the MCP client identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub ms: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Result count, when the call reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// Size of the returned text in bytes (MCP) or tokens (RPC), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_tokens: Option<u64>,
}

/// A call being timed. Build it before the call, finish it after.
#[derive(Debug)]
pub struct DebugCall {
    started: Instant,
    retention_days: u32,
    event: DebugEvent,
}

impl DebugCall {
    /// Start timing a call; `None` when debug telemetry is off, so a disabled
    /// log costs one `daemon.toml` read and nothing else: `args` is only built
    /// when the event is recorded.
    pub fn start(
        origin: &'static str,
        op: &str,
        args: impl FnOnce() -> Value,
        root: Option<&Path>,
    ) -> Option<Self> {
        let retention_days = crate::daemon::config::debug_telemetry()?;
        Some(Self {
            started: Instant::now(),
            retention_days,
            event: DebugEvent {
                ts: chrono::Utc::now().timestamp(),
                origin,
                op: op.to_string(),
                args: args(),
                root: root.map(|r| r.display().to_string()),
                agent: session_from_env(|name| std::env::var(name).ok()),
                ms: 0,
                ok: true,
                error: None,
                count: None,
                out_bytes: None,
                out_tokens: None,
            },
        })
    }

    /// Override the agent identity (MCP: the client name the peer announced).
    #[must_use]
    pub fn agent(mut self, agent: Option<String>) -> Self {
        if agent.is_some() {
            self.event.agent = agent;
        }
        self
    }

    /// Record the outcome. `fill` adds what the result reports (count, size).
    pub fn finish(mut self, error: Option<String>, fill: impl FnOnce(&mut DebugEvent)) {
        self.event.ms = self.started.elapsed().as_millis() as u64;
        self.event.ok = error.is_none();
        self.event.error = error;
        fill(&mut self.event);
        let dir = crate::daemon::config::DaemonConfig::daemon_home().join(DEBUG_EVENTS_DIR);
        if let Err(error) = record_at(&dir, &self.event, self.retention_days) {
            tracing::debug!("debug event not recorded: {error}");
        }
    }
}

/// The first agent session variable that is set, as `NAME=value`.
fn session_from_env(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    SESSION_ENV.iter().find_map(|name| {
        get(name)
            .filter(|v| !v.is_empty())
            .map(|v| format!("{name}={v}"))
    })
}

/// Append `event` to the file of its UTC day under `dir`. Starting a new day's
/// file deletes the files older than `retention_days`.
pub fn record_at(dir: &Path, event: &DebugEvent, retention_days: u32) -> std::io::Result<()> {
    use std::io::Write as _;

    let day = chrono::DateTime::from_timestamp(event.ts, 0)
        .unwrap_or_default()
        .date_naive();
    let path = day_file(dir, day);
    if !path.exists() {
        std::fs::create_dir_all(dir)?;
        prune(dir, day - chrono::Days::new(u64::from(retention_days)))?;
    }
    let mut line = serde_json::to_string(event).map_err(std::io::Error::other)?;
    line.push('\n');
    // One `write_all` of a whole line on an `O_APPEND` file: concurrent
    // processes interleave lines, never bytes within a line.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?
        .write_all(line.as_bytes())
}

fn day_file(dir: &Path, day: chrono::NaiveDate) -> PathBuf {
    dir.join(format!("{}.jsonl", day.format("%Y-%m-%d")))
}

/// Delete the day files dated before `oldest_kept`.
fn prune(dir: &Path, oldest_kept: chrono::NaiveDate) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let day = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|_| path.extension().is_some_and(|e| e == "jsonl"))
            .and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok());
        if day.is_some_and(|day| day < oldest_kept) {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Count and token fields of a dispatch result (`{"count": n, "tokens": n}`).
pub fn fill_from_result(event: &mut DebugEvent, result: &Value) {
    event.count = result.get("count").and_then(Value::as_u64);
    event.out_tokens = result.get("tokens").and_then(Value::as_u64);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(ts: i64) -> DebugEvent {
        DebugEvent {
            ts,
            origin: "cli",
            op: "search".into(),
            args: serde_json::json!(["search", "why is recall empty"]),
            root: None,
            agent: None,
            ms: 3,
            ok: true,
            error: None,
            count: Some(0),
            out_bytes: None,
            out_tokens: None,
        }
    }

    const DAY: i64 = 24 * 60 * 60;
    // 2026-11-25T12:00:00Z
    const NOW: i64 = 1_795_608_000;

    /// Catches: the query text or the call type missing from the line, which is
    /// the whole reason the debug log exists.
    #[test]
    fn records_query_text_and_call_type_in_the_day_file() {
        let dir = tempfile::tempdir().unwrap();
        record_at(dir.path(), &event(NOW), 30).unwrap();
        let text = std::fs::read_to_string(dir.path().join("2026-11-25.jsonl")).unwrap();
        let row: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(row["args"][1], "why is recall empty");
        assert_eq!(row["op"], "search");
        assert_eq!(row["origin"], "cli");
        assert_eq!(row["count"], 0);
    }

    /// Catches: retention never applied, or applied to the current day's file.
    #[test]
    fn a_new_day_deletes_files_beyond_retention_only() {
        let dir = tempfile::tempdir().unwrap();
        record_at(dir.path(), &event(NOW - 31 * DAY), 30).unwrap();
        record_at(dir.path(), &event(NOW - 30 * DAY), 30).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "keep").unwrap();
        record_at(dir.path(), &event(NOW), 30).unwrap();
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["2026-10-26.jsonl", "2026-11-25.jsonl", "notes.txt"]);
    }

    /// Catches: a second call on the same day replacing the first line.
    #[test]
    fn same_day_calls_append() {
        let dir = tempfile::tempdir().unwrap();
        record_at(dir.path(), &event(NOW), 30).unwrap();
        record_at(dir.path(), &event(NOW + 60), 30).unwrap();
        let text = std::fs::read_to_string(dir.path().join("2026-11-25.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 2);
    }

    /// Catches: an empty variable masking a later one that names the session.
    #[test]
    fn session_skips_empty_variables() {
        let got = session_from_env(|name| match name {
            "CLAUDE_CODE_SESSION_ID" => Some(String::new()),
            "TUIC_SESSION" => Some("abc".into()),
            _ => None,
        });
        assert_eq!(got.as_deref(), Some("TUIC_SESSION=abc"));
    }
}
