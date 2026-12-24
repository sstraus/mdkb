//! A committed memory rewrite must not look fully indexed when the model fails.
#![cfg(unix)]

#[path = "common/cli.rs"]
mod cli;
#[path = "common/recall.rs"]
mod recall;

use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use mdkb::core::Context;
use mdkb::store::{memory, vectors};
use recall::{Model, Sandbox};
use serde_json::json;

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn seed(sandbox: &Sandbox) {
    sandbox.append_config("[embedding]\nmodel = \"minilm\"\n");
    sandbox.ok(&[
        "memory",
        "add",
        "rewrite",
        "--title",
        "Original title",
        "--content",
        "Original content",
    ]);
    let ctx = Context::open(&sandbox.root).unwrap();
    let rowid = memory::get_rowid(&ctx.conn, "rewrite").unwrap().unwrap();
    // The old vector is real stored state; its numeric values are irrelevant to invalidation.
    vectors::store_memory_embedding(&ctx.conn, rowid, &[0.5; 384], "AllMiniLML6V2").unwrap();
    assert_eq!(sandbox.count("SELECT count(*) FROM memory_embeddings"), 1);
}

fn assert_committed_without_vector(sandbox: &Sandbox) {
    let ctx = Context::open_read_only_migrating(&sandbox.root).unwrap();
    let entry = memory::get_entry_without_tracking(&ctx.conn, "rewrite")
        .unwrap()
        .unwrap();
    assert_eq!(entry.title, "Rewritten title");
    assert_eq!(
        entry.content,
        "The replacement text must survive model failure."
    );
    assert_eq!(sandbox.count("SELECT count(*) FROM memory_embeddings"), 0);
}

// Catches: successful acknowledgements hiding a failed replacement embedding on any adapter.
#[test]
fn deferred_embedding_feedback_preserves_committed_rewrites() {
    let expected = "Warning: memory entry 'rewrite' was saved, but its embedding is deferred. Run `mdkb update --reembed` to repair it.";
    for adapter in ["cli", "mcp", "mcp-batch", "daemon-cli"] {
        let sandbox = Sandbox::new(Model::Absent);
        seed(&sandbox);
        let mut daemon = None;
        let feedback = if adapter.starts_with("mcp") {
            let mut mcp = sandbox.mcp();
            let entry = json!({"id":"rewrite", "title":"Rewritten title", "content":"The replacement text must survive model failure.", "entry_type":"topic"});
            if adapter == "mcp-batch" {
                mcp.tool("memory_write_batch", json!({"entries":[entry]}))
            } else {
                mcp.tool("memory_write", entry)
            }
        } else {
            if adapter == "daemon-cli" {
                std::fs::write(
                    sandbox.home.join(".mdkb/daemon.toml"),
                    format!(
                        "whitelist_dirs = [{:?}]\n",
                        sandbox.root.parent().unwrap().to_string_lossy()
                    ),
                )
                .unwrap();
                daemon = Some(Daemon(
                    sandbox
                        .cmd()
                        .args(["serve", "--daemon"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .spawn()
                        .unwrap(),
                ));
                let start = Instant::now();
                while !sandbox.home.join(".mdkb/daemon-hook.sock").exists() {
                    assert!(
                        start.elapsed() < Duration::from_secs(10),
                        "daemon did not become ready"
                    );
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
            let mut command = sandbox.cmd();
            if daemon.is_some() {
                command.env_remove("MDKB_NO_DAEMON");
            }
            let output = command
                .args([
                    "memory",
                    "add",
                    "rewrite",
                    "--title",
                    "Rewritten title",
                    "--content",
                    "The replacement text must survive model failure.",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{adapter}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("Added memory entry 'rewrite'")
            );
            String::from_utf8(output.stderr).unwrap()
        };
        assert!(
            feedback.contains(expected),
            "{adapter} hid deferred embedding: {feedback}"
        );
        assert_eq!(
            feedback.matches(expected).count(),
            1,
            "duplicate warning: {feedback}"
        );
        assert_committed_without_vector(&sandbox);
        drop(daemon);
    }

    // Catches: warning about an intentional opt-out or a preview that never committed.
    let sandbox = Sandbox::new(Model::Absent);
    seed(&sandbox);
    let output = sandbox.run(&[
        "memory",
        "add",
        "rewrite",
        "--title",
        "Preview",
        "--content",
        "Preview text",
        "--dry-run",
    ]);
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("embedding is deferred"));
    assert_eq!(sandbox.count("SELECT count(*) FROM memory_embeddings"), 1);
    sandbox.append_config("[search]\nauto_embed_memory = false\n");
    let output = sandbox.run(&[
        "memory",
        "add",
        "rewrite",
        "--title",
        "Disabled",
        "--content",
        "Embedding intentionally disabled",
    ]);
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("embedding is deferred"));
}
