//! Body-free, opt-in local RPC timings, with sequential phase boundaries.
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};

use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Operation {
    MemoryAdd,
    Update,
    Prompt,
}

impl Operation {
    pub(crate) fn from_rpc(method: &str, params: &Value) -> Option<Self> {
        match (method, params.get("command").and_then(Value::as_str)) {
            ("cli.mutate", Some("memory_add")) => Some(Self::MemoryAdd),
            ("cli.mutate", Some("update")) => Some(Self::Update),
            ("hook.user_prompt_submit", _) => Some(Self::Prompt),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Remainder,
    Queue,
    LockWait,
    Context,
    Work,
    Verify,
    Encode,
    PromptSearchAwait,
    PromptEmbedAwait,
    PromptPriorAwait,
}

#[derive(Serialize)]
struct Summary {
    operation: Operation,
    ok: bool,
    deadline: bool,
    elapsed_ms: u64,
    phases_ms: BTreeMap<Phase, u64>,
}

pub(crate) struct Timing {
    started: Instant,
    active: Phase,
    last: u64,
    phases: BTreeMap<Phase, u64>,
    deadline: bool,
}

impl Timing {
    fn new(started: Instant) -> Self {
        Self {
            started,
            active: Phase::Remainder,
            last: 0,
            phases: Default::default(),
            deadline: false,
        }
    }
    fn begin_at(&mut self, phase: Phase, now: Instant) {
        let elapsed = now.duration_since(self.started).as_millis() as u64;
        *self.phases.entry(self.active).or_default() += elapsed.saturating_sub(self.last);
        self.last = elapsed;
        self.active = phase;
    }
    fn finish(mut self, operation: Operation, ok: bool, now: Instant) -> Summary {
        self.begin_at(Phase::Remainder, now);
        Summary {
            operation,
            ok,
            deadline: self.deadline,
            elapsed_ms: self.last,
            phases_ms: self.phases,
        }
    }
}

pub(crate) type Shared = Arc<Mutex<Option<Timing>>>;
tokio::task_local! { static CURRENT: Shared; }

pub(crate) fn current() -> Option<Shared> {
    CURRENT.try_with(Arc::clone).ok()
}

pub(crate) fn begin(phase: Phase) {
    let _ = CURRENT.try_with(|shared| {
        if let Ok(mut guard) = shared.lock()
            && let Some(timing) = guard.as_mut()
        {
            timing.begin_at(phase, Instant::now());
        }
    });
}

pub(crate) fn deadline() {
    let _ = CURRENT.try_with(|shared| {
        if let Ok(mut guard) = shared.lock()
            && let Some(timing) = guard.as_mut()
        {
            timing.deadline = true;
        }
    });
}

pub(crate) fn blocking<T>(shared: Option<Shared>, work: impl FnOnce() -> T) -> T {
    match shared {
        Some(shared) => CURRENT.sync_scope(shared, work),
        None => work(),
    }
}

fn enabled(value: Option<&std::ffi::OsStr>) -> bool {
    matches!(value.and_then(|v| v.to_str()), Some("1" | "true"))
}

pub(crate) async fn measure<T, E>(
    operation: Option<Operation>,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let active = enabled(std::env::var_os("MDKB_DISPATCH_TIMING").as_deref());
    measure_at(
        operation,
        active,
        crate::daemon::config::DaemonConfig::daemon_home,
        work,
    )
    .await
}

async fn measure_at<T, E>(
    operation: Option<Operation>,
    active: bool,
    dir: impl FnOnce() -> std::path::PathBuf,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let Some(operation) = operation.filter(|_| active) else {
        return work.await;
    };
    let shared = Arc::new(Mutex::new(Some(Timing::new(Instant::now()))));
    let result = CURRENT.scope(Arc::clone(&shared), work).await;
    let timing = shared.lock().ok().and_then(|mut guard| guard.take());
    if let Some(timing) = timing {
        let summary = timing.finish(operation, result.is_ok(), Instant::now());
        let dir = dir();
        // Dispatch has returned and released its guards. Diagnostic I/O is outside the measurement.
        if !matches!(
            tokio::task::spawn_blocking(move || append(&dir, &summary, 1024 * 1024)).await,
            Ok(Ok(()))
        ) {
            tracing::debug!("dispatch timing not recorded");
        }
    }
    result
}

fn append(dir: &Path, summary: &Summary, cap: u64) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    static OUTPUT: Mutex<()> = Mutex::new(());
    let _guard = OUTPUT
        .lock()
        .map_err(|_| std::io::Error::other("timing lock poisoned"))?;
    let mut line = serde_json::to_vec(summary).map_err(std::io::Error::other)?;
    line.push(b'\n');
    if line.len() as u64 > cap {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let path = dir.join("dispatch-timing.jsonl");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    if file.metadata()?.len().saturating_add(line.len() as u64) > cap {
        file.set_len(0)?;
    }
    file.seek(SeekFrom::End(0))?;
    file.write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    // Catches: overlapping elapsed intervals, dropped repeated phases, leaked request bodies, or unbounded output.
    #[test]
    fn summary_reconciles_and_caps_body_free_failure_rows() {
        let secret = "private-canary";
        let operation = Operation::from_rpc(
            "cli.mutate",
            &json!({"command":"memory_add","id":secret,"content":secret}),
        )
        .unwrap();
        let start = Instant::now();
        let mut timing = Timing::new(start);
        for (ms, phase) in [
            (2, Phase::LockWait),
            (7, Phase::Work),
            (18, Phase::LockWait),
            (21, Phase::Verify),
        ] {
            timing.begin_at(phase, start + Duration::from_millis(ms));
        }
        let summary = timing.finish(operation, false, start + Duration::from_millis(32));
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..4 {
            append(dir.path(), &summary, 256).unwrap();
        }
        let body = std::fs::read_to_string(dir.path().join("dispatch-timing.jsonl")).unwrap();
        assert!(!body.contains(secret));
        assert!(body.len() <= 256);
        let row: Value = serde_json::from_str(body.trim()).unwrap();
        assert_eq!(
            row,
            json!({"operation":"memory_add","ok":false,"deadline":false,"elapsed_ms":32,"phases_ms":{"remainder":2,"lock_wait":8,"work":11,"verify":11}})
        );
    }

    // Catches: a disabled call writing diagnostics, an enabled error changing the returned error,
    // a lost prompt deadline marker, or the dispatch wrapper recording two summaries.
    #[tokio::test]
    async fn dispatch_wrapper_preserves_results_and_records_only_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let operation = Some(Operation::Prompt);
        let result = measure_at(operation, false, || dir.path().to_path_buf(), async {
            begin(Phase::Work);
            Ok::<_, &str>("private-response")
        })
        .await;
        assert_eq!(result, Ok("private-response"));
        let path = dir.path().join("dispatch-timing.jsonl");
        assert!(!path.exists());
        let result = measure_at(operation, true, || dir.path().to_path_buf(), async {
            begin(Phase::Context);
            deadline();
            Err::<(), _>("private-response")
        })
        .await;
        assert_eq!(result, Err("private-response"));
        let text = std::fs::read_to_string(path).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(!text.contains("private-response"));
        let row: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(row["operation"], "prompt");
        assert_eq!(row["ok"], false);
        assert_eq!(row["deadline"], true);
        let accounted: u64 = row["phases_ms"]
            .as_object()
            .unwrap()
            .values()
            .map(|value| value.as_u64().unwrap())
            .sum();
        assert_eq!(row["elapsed_ms"], accounted);
    }

    // A warm slot blocked by indexing must not look like a slow database open.
    #[tokio::test]
    async fn warm_repository_slot_contention_is_lock_wait() {
        use crate::daemon::{config::DaemonConfig, registry::RepoHandle};
        use crate::mcp::dispatch::ensure_handle_context;

        let dir = tempfile::tempdir().unwrap();
        let handle = RepoHandle::open(dir.path(), &DaemonConfig::default()).unwrap();
        ensure_handle_context(&handle).await.unwrap();
        let held = handle.ctx.lock().await;
        let wait = Duration::from_millis(50);
        let request = measure_at(
            Some(Operation::MemoryAdd),
            true,
            || dir.path().to_path_buf(),
            ensure_handle_context(&handle),
        );
        let (result, ()) = tokio::join!(biased; request, async {
            tokio::time::sleep(wait).await;
            drop(held);
        });
        result.unwrap();
        let trace = std::fs::read_to_string(dir.path().join("dispatch-timing.jsonl")).unwrap();
        let row: Value = serde_json::from_str(trace.trim()).unwrap();
        assert!(
            row["phases_ms"]["lock_wait"].as_u64().unwrap() >= 49,
            "{row}"
        );
    }

    // Catches: collecting unknown RPC methods or enabling diagnostics without explicit opt in.
    #[test]
    fn timing_is_opt_in_and_operations_are_closed() {
        assert!(!enabled(None));
        assert!(!enabled(Some("0".as_ref())));
        assert!(enabled(Some("1".as_ref())));
        assert!(Operation::from_rpc("private-canary", &Value::Null).is_none());
        assert!(Operation::from_rpc("cli.mutate", &json!({"command":"private-canary"})).is_none());
        assert!(matches!(
            Operation::from_rpc("cli.mutate", &json!({"command":"update"})),
            Some(Operation::Update)
        ));
        assert!(matches!(
            Operation::from_rpc(
                "hook.user_prompt_submit",
                &json!({"prompt":"private-canary"})
            ),
            Some(Operation::Prompt)
        ));
    }
}
