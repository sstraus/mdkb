//! The debug event log records every call type through its shared entry point,
//! query text included, and nothing at all when it is off (story 096-8769).

#[allow(dead_code)] // only the stdio harness is used here
mod common;

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

/// Every line of every day file under `home`.
fn debug_events(home: &Path) -> Vec<Value> {
    let dir = home.join(".mdkb/debug-events");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .flat_map(|entry| {
            std::fs::read_to_string(entry.unwrap().path())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect::<Vec<Value>>()
        })
        .collect()
}

fn mdkb(repo: &Path, home: &Path, debug: Option<&str>, args: &[&str]) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mdkb"));
    command
        .args(args)
        .current_dir(repo)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("MDKB_NO_DAEMON", "1")
        .env_remove("MDKB_DEBUG_TELEMETRY")
        .env("CLAUDE_CODE_SESSION_ID", "session-under-test");
    if let Some(value) = debug {
        command.env("MDKB_DEBUG_TELEMETRY", value);
    }
    command.output().expect("run mdkb");
}

fn repo() -> (tempfile::TempDir, tempfile::TempDir) {
    let repo = tempfile::tempdir().unwrap();
    mdkb::cli::handlers::handle_init(repo.path()).unwrap();
    (repo, tempfile::tempdir().unwrap())
}

/// Catches: a call type bypassing the shared entry point and recording nothing,
/// or a line without the query text, the call type or the agent session.
#[test]
fn debug_records_cli_search_code_and_mcp_call() {
    let (repo, home) = repo();
    mdkb(
        repo.path(),
        home.path(),
        Some("1"),
        &["search", "why", "is", "recall", "empty"],
    );
    mdkb(
        repo.path(),
        home.path(),
        Some("1"),
        &["code", "search", "dispatch_call"],
    );

    let mut server = common::McpTestHarness::with_env(&[
        ("HOME", home.path().to_str().unwrap()),
        ("USERPROFILE", home.path().to_str().unwrap()),
        ("MDKB_DEBUG_TELEMETRY", "1"),
    ]);
    server.initialize();
    server.call_tool("search", json!({"query": "zero result recall"}));
    drop(server);

    let events = debug_events(home.path());
    let find = |origin: &str, op: &str| {
        events
            .iter()
            .find(|e| e["origin"] == origin && e["op"] == op)
            .unwrap_or_else(|| panic!("no {origin} {op} event in {events:#?}"))
    };

    let search = find("cli", "search");
    assert_eq!(
        search["args"],
        json!(["search", "why", "is", "recall", "empty"])
    );
    assert_eq!(search["agent"], "CLAUDE_CODE_SESSION_ID=session-under-test");
    assert!(search["ms"].is_u64());

    let code = find("cli", "code:search");
    assert_eq!(code["args"], json!(["code", "search", "dispatch_call"]));

    let mcp = find("mcp", "search");
    assert_eq!(mcp["args"]["query"], "zero result recall");
    assert_eq!(mcp["agent"], "test-client 1.0.0");
    assert_eq!(mcp["ok"], true);
    assert!(mcp["out_bytes"].as_u64().unwrap() > 0);
}

/// Catches: query text written for a user who never opted in, or an explicit
/// `0` failing to silence the log.
#[test]
fn debug_off_records_nothing() {
    let (repo, home) = repo();
    mdkb(
        repo.path(),
        home.path(),
        None,
        &["search", "private", "words"],
    );
    mdkb(
        repo.path(),
        home.path(),
        Some("0"),
        &["search", "private", "words"],
    );
    assert!(!home.path().join(".mdkb/debug-events").exists());
}
