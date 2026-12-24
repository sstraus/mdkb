use std::fs;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use mdkb::code::indexing::pipeline::{PipelineConfig, index_files};
use mdkb::code::storage::CodeDb;

#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

// Catches: per-file or per-reader warnings, lost counts, schedule-dependent
// examples, a changed size cap, masked read errors, and counts leaking across runs.
#[test]
fn oversized_files_emit_one_summary_per_run_and_preserve_read_errors() {
    let captured = CapturedLog::default();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish(),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = CodeDb::create(root.join("code.sqlite")).unwrap();
    let config = PipelineConfig {
        read_threads: 4,
        ..Default::default()
    };

    let small = root.join("small.rs");
    fs::write(&small, "pub fn still_indexed() {}").unwrap();
    let missing = root.join("missing.rs");
    let mut paths = Vec::new();
    for (name, size) in [
        ("z.rs", 1_048_600),
        ("a.rs", 1_048_600),
        ("b.rs", 1_048_577),
    ] {
        let path = root.join(name);
        fs::File::create(&path).unwrap().set_len(size).unwrap();
        paths.push(path);
    }
    paths.extend([small.clone(), missing]);

    index_files(&paths, root, &db, &config).unwrap();
    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let summaries: Vec<_> = log
        .lines()
        .filter(|line| line.contains("likely minified/generated"))
        .collect();
    assert_eq!(summaries.len(), 1, "{log}");
    assert!(summaries[0].contains("Skipped 3 oversized files (1048576 bytes cap)"));
    assert!(summaries[0].contains("Largest example: a.rs (1048600 bytes)"));
    assert!(!summaries[0].contains(root.display().to_string().as_str()));
    assert!(log.lines().any(|line| {
        line.contains("ERROR")
            && line.contains("Failed to read file")
            && line.contains("missing.rs")
    }));
    assert_eq!(db.file_count().unwrap(), 1);
    assert_eq!(db.find_symbols_by_name("still_indexed").unwrap().len(), 1);

    captured.0.lock().unwrap().clear();
    index_files(&paths[..1], root, &db, &config).unwrap();
    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert_eq!(log.matches("likely minified/generated").count(), 1);
    assert!(log.contains("Skipped 1 oversized files (1048576 bytes cap)"));
    assert!(log.contains("Largest example: z.rs (1048600 bytes)"));

    captured.0.lock().unwrap().clear();
    let another_small = root.join("another.rs");
    fs::write(&another_small, "pub fn another_symbol() {}").unwrap();
    index_files(&[another_small], root, &db, &config).unwrap();
    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(!log.contains("likely minified/generated"), "{log}");
}
