//! A user-facing daemon mutation must produce a reconciled, body-free trace.
#![cfg(unix)]

#[path = "common/cli.rs"]
mod cli;
#[path = "common/recall.rs"]
mod recall;

use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use recall::{Model, Sandbox};
use serde_json::Value;

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn routed_memory_add_records_each_phase_without_request_data() {
    let sandbox = Sandbox::new(Model::Absent);
    let mut daemon = Daemon(
        sandbox
            .cmd()
            .args(["serve", "--daemon"])
            .env("MDKB_DISPATCH_TIMING", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start isolated daemon"),
    );
    let state = sandbox.home.join(".mdkb");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !state.join("daemon-hook.sock").exists() {
        assert!(daemon.0.try_wait().unwrap().is_none(), "daemon exited");
        assert!(Instant::now() < deadline, "daemon socket never appeared");
        std::thread::sleep(Duration::from_millis(50));
    }

    const ID: &str = "timing-private-id-719c";
    const TITLE: &str = "Timing private title 719c";
    const BODY: &str = "Timing private body 719c";
    let output = sandbox
        .cmd()
        .env_remove("MDKB_NO_DAEMON")
        .env("MDKB_DISPATCH_TIMING", "0")
        .args([
            "-v", "memory", "add", ID, "-t", TITLE, "-c", BODY, "-T", "decision",
        ])
        .output()
        .expect("send CLI mutation RPC");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "memory add failed: {stderr}");
    assert!(
        !stderr.contains("writing in-process"),
        "RPC fell back: {stderr}"
    );

    let trace = std::fs::read_to_string(state.join("dispatch-timing.jsonl"))
        .expect("successful routed mutation must emit a trace before replying");
    assert_eq!(
        trace.lines().count(),
        1,
        "one trace per dispatched mutation"
    );
    for private in [ID, TITLE, BODY, sandbox.root.to_str().unwrap()] {
        assert!(
            !trace.contains(private),
            "trace contains private request data"
        );
    }
    let row: Value = serde_json::from_str(trace.trim()).unwrap();
    assert_eq!(row["operation"], "memory_add");
    assert_eq!(row["ok"], true);
    assert_eq!(row["deadline"], false);
    let phases = row["phases_ms"].as_object().expect("phase durations");
    for phase in [
        "context",
        "queue",
        "lock_wait",
        "work",
        "verify",
        "encode",
        "remainder",
    ] {
        assert!(
            phases.get(phase).is_some_and(Value::is_u64),
            "missing phase {phase}: {row}"
        );
    }
    let total: u64 = phases
        .values()
        .map(|duration| duration.as_u64().unwrap())
        .sum();
    assert_eq!(
        row["elapsed_ms"].as_u64(),
        Some(total),
        "phases must reconcile"
    );

    sandbox.write_doc("docs/guide.md", TITLE, BODY);
    let update = sandbox
        .cmd()
        .env_remove("MDKB_NO_DAEMON")
        .arg("update")
        .output()
        .unwrap();
    assert!(update.status.success(), "{update:?}");
    let mut hook = sandbox.cmd();
    hook.env_remove("MDKB_NO_DAEMON");
    let (_, stderr, code) = recall::hook_with(hook, BODY);
    assert_eq!(code, 0, "{stderr}");
    let traces = std::fs::read_to_string(state.join("dispatch-timing.jsonl")).unwrap();
    for private in [
        ID,
        TITLE,
        BODY,
        sandbox.root.to_str().unwrap(),
        "recall-e2e-",
    ] {
        assert!(!traces.contains(private));
    }
    let rows: Vec<Value> = traces
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 3, "{rows:?}");
    for (row, op) in rows[1..].iter().zip(["update", "prompt"]) {
        assert_eq!(row["operation"], op);
        assert_eq!(row["ok"], true);
        let phases = row["phases_ms"].as_object().unwrap();
        let sum: u64 = phases.values().map(|v| v.as_u64().unwrap()).sum();
        assert_eq!(row["elapsed_ms"], sum);
        assert!(phases.contains_key("work"), "{row}");
        assert!(phases.contains_key("lock_wait"), "{row}");
    }
    drop(daemon);
    let stored = sandbox.ok(&["--format", "json", "memory", "show", ID]);
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["title"], TITLE);
    assert_eq!(stored["content"], BODY);
}
