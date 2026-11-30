//! ASCII renderer for `StatsReport`. Takes data, produces a `String`.
//!
//! Rendering and data collection are separate so tests can snapshot
//! the output without touching the database.

use std::fmt::Write as FmtWrite;

use crate::cli::stats_render::{bar, frame};
use crate::cli::stats_report::{
    CodeSummary, CollectionsSummary, HeaderInfo, HooksSummary, IndexHealth, MemorySummary,
    RECALL_MIN_LABELLED, RecallBand, RecallReport, SessionsSummary, StatsReport,
};

const WIDTH: usize = 72;

/// Render a full `StatsReport` to a UTF-8 string.
///
/// Pass `color = true` to emit ANSI escape sequences; callers decide based
/// on tty detection and the `--no-color` flag.
pub fn render(report: &StatsReport, _color: bool) -> String {
    let mut out = String::with_capacity(4096);
    render_quarantine(&mut out, &report.quarantine, report.index.document_count);
    render_header(&mut out, &report.header);
    render_problems(&mut out, &report.doctor);
    let stale_fix = |stale: bool| {
        if stale {
            "; run: mdkb update --reembed"
        } else {
            ""
        }
    };
    let _ = writeln!(
        out,
        "Embedding: selected {} | current {:?} | pending {:?} | stale {}{}",
        report.embedding.selected_model,
        report.embedding.current_model,
        report.embedding.pending_model,
        report.embedding.stale,
        stale_fix(report.embedding.stale)
    );
    let _ = writeln!(
        out,
        "Code embedding: current {:?} | stale {}{}",
        report.code_embedding.current_model,
        report.code_embedding.stale,
        stale_fix(report.code_embedding.stale)
    );
    render_index(&mut out, &report.index);
    render_collections(&mut out, &report.collections);
    render_memory(&mut out, &report.memory);
    render_code(&mut out, &report.code);
    render_sessions(&mut out, &report.sessions);
    render_hooks(&mut out, &report.hooks);
    render_daemon(&mut out, &report.daemon);
    render_telemetry(&mut out, &report.telemetry);
    render_recall(&mut out, &report.recall);
    out
}

/// The daemon frame alone, for `mdkb status` where no store can be opened.
pub fn render_daemon_only(d: &crate::cli::daemon::DaemonSummary) -> String {
    let mut out = String::new();
    render_daemon(&mut out, d);
    out
}

/// Findings that are not plain information, one per line, each ending with its fix.
fn render_problems(out: &mut String, findings: &[crate::domain::doctor::Finding]) {
    use crate::domain::doctor::Severity;
    let problems: Vec<_> = findings
        .iter()
        .filter(|f| f.severity != Severity::Info)
        .collect();
    if problems.is_empty() {
        return;
    }
    let _ = writeln!(out, "Problems:");
    for f in problems {
        let _ = writeln!(out, "{}", crate::cli::doctor::render_line(f));
    }
    out.push('\n');
}

fn render_daemon(out: &mut String, d: &crate::cli::daemon::DaemonSummary) {
    let mut lines = Vec::new();
    match (d.running, d.pid) {
        (true, Some(pid)) => {
            let up = d
                .uptime_secs
                .map(|s| {
                    format!(
                        ", up {}",
                        crate::cli::daemon::format_duration(std::time::Duration::from_secs(s))
                    )
                })
                .unwrap_or_default();
            lines.push(format!("  running (pid {pid}{up})"));
        }
        _ if d.stale_pid => {
            lines.push("  not running (stale pid file); run: mdkb daemon restart".to_string());
        }
        _ => lines.push("  not running; run: mdkb daemon restart".to_string()),
    }
    lines.push(format!("  base {}", d.base));
    if d.running && !(d.mcp_socket_present && d.hook_socket_present) {
        lines.push("  a socket is missing; run: mdkb daemon restart".to_string());
    }
    match (&d.repos_known, &d.repos_error) {
        (Some(n), _) => lines.push(format!("  repos {n} known; `mdkb repos list` lists them")),
        (None, Some(e)) => lines.push(format!("  repos unavailable: {e}")),
        (None, None) => {}
    }
    out.push_str(&frame("Daemon", &lines.join("\n"), WIDTH));
    // Outside the frame, which would cut the parser's message at the margin.
    if let Some(e) = &d.config_error {
        let _ = writeln!(
            out,
            "warning: daemon.toml does not parse, the daemon cannot apply it; fix ~/.mdkb/daemon.toml: {e}"
        );
    }
}

fn render_telemetry(out: &mut String, t: &crate::core::ops::TelemetryStatus) {
    let state = if t.enabled {
        "enabled"
    } else {
        "disabled; run: mdkb setup developer"
    };
    let key = if t.key_present || !t.enabled {
        ""
    } else {
        "\n  private key missing; run: mdkb setup developer"
    };
    let debug = if t.debug_events {
        "\n  debug events on: every call with query text, ~/.mdkb/debug-events/"
    } else {
        ""
    };
    let body = format!(
        "  {state}\n  retention {} days, {} stored events{key}{debug}",
        t.retention_days, t.stored_events
    );
    out.push_str(&frame("Telemetry", &body, WIDTH));
}

// ── Sections ─────────────────────────────────────────────────────────────────

fn render_quarantine(
    out: &mut String,
    reports: &[crate::store::heal::QuarantineReport],
    document_count: usize,
) {
    if reports.is_empty() {
        return;
    }
    // `document_count` > 0 means a rebuild (automatic post-heal, or a manual
    // `mdkb update`) already repopulated the (wiped) documents table — don't
    // keep telling the operator to do work that's already done.
    let docs_status = if document_count > 0 {
        format!("docs already re-indexed ({document_count} currently indexed)")
    } else {
        "docs not yet re-indexed; run `mdkb update`".to_string()
    };
    // One field per short line: `frame` silently ellipsizes anything wider than
    // WIDTH - 2, and packing the filename, the salvage counts and the cleanup
    // command onto two lines pushed the only actionable part off the edge.
    let mut lines = Vec::new();
    for r in reports {
        let date = chrono::DateTime::from_timestamp(r.quarantined_at, 0)
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "unknown".to_string());
        lines.push(format!("  {} ({date})", r.corrupt_file));
        lines.push(format!(
            "    salvaged {} memory entries, {} edges",
            r.memory_entries_salvaged, r.memory_edges_salvaged
        ));
        // The sweep keeps a copy whose report cannot prove the salvage
        // finished (every 3.8/3.9 report). Promising removal for it made the
        // banner a standing false statement (story 066-bbd4).
        if !r.salvage_succeeded {
            lines.push("    kept: report cannot prove the salvage; delete by hand".to_string());
        }
    }
    // Status and remediation are per-store, not per-file: emit them once.
    lines.push(String::new());
    lines.push(format!("  {docs_status}"));
    // No manual remedy: `store::heal::sweep_expired_quarantines` deletes the
    // copy on a store open once it is older than the retention, and the banner
    // goes with it. Say when, so the warning does not read as permanent.
    if reports.iter().any(|r| r.salvage_succeeded) {
        lines.push(format!(
            "  copy removed automatically {} days after quarantine",
            crate::store::heal::QUARANTINE_RETENTION_DAYS
        ));
    }
    out.push_str(&frame(
        "⚠ INDEX QUARANTINED (was corrupt)",
        &lines.join("\n"),
        WIDTH,
    ));
}

fn render_header(out: &mut String, h: &HeaderInfo) {
    let db_kb = h.db_size_bytes / 1024;
    let last = h
        .last_updated
        .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
        .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "never".to_string());

    let body = format!(
        "  repo    {}\n  version {}\n  db size {} KB\n  updated {}",
        h.repo, h.version, db_kb, last
    );
    out.push_str(&frame("mdkb", &body, WIDTH));
}

fn render_index(out: &mut String, h: &IndexHealth) {
    let bar_w = 20;
    let free_bar = bar((h.free_page_ratio * 100.0) as u64, 100, bar_w);
    let body = format!(
        "  documents  {:>6}\n  memory     {:>6}\n  free pages [{free_bar}] {:.0}%",
        h.document_count,
        h.memory_count,
        h.free_page_ratio * 100.0,
    );
    out.push_str(&frame("Index Health", &body, WIDTH));
}

fn render_collections(out: &mut String, c: &CollectionsSummary) {
    if c.collections.is_empty() {
        out.push_str(&frame(
            "Collections",
            "  (none); run: mdkb collection add NAME PATH",
            WIDTH,
        ));
        return;
    }
    let mut body = String::new();
    for col in &c.collections {
        let _ = writeln!(
            body,
            "  {:20} {:>5} docs  {}",
            col.name, col.doc_count, col.path
        );
    }
    out.push_str(&frame("Collections", body.trim_end(), WIDTH));
}

fn render_memory(out: &mut String, m: &MemorySummary) {
    let max = m.counts_by_type.values().copied().max().unwrap_or(0) as u64;
    let bar_w = 16;

    let mut lines = Vec::new();
    let mut types: Vec<(&String, &usize)> = m.counts_by_type.iter().collect();
    types.sort_by(|a, b| b.1.cmp(a.1));

    for (t, count) in &types {
        let b = bar(**count as u64, max.max(1), bar_w);
        lines.push(format!("  {:10} [{b}] {:>4}", t, count));
    }

    if m.reminders_due > 0 {
        lines.push(format!("  reminders DUE       {:>4}", m.reminders_due));
    }
    if m.reminders_upcoming_7d > 0 {
        lines.push(format!(
            "  upcoming (7d)       {:>4}",
            m.reminders_upcoming_7d
        ));
    }
    if lines.is_empty() {
        lines.push("  (no entries)".to_string());
    }
    if m.pending_embeddings > 0 {
        lines.push(format!(
            "  ⚠ {} pending embedding{} — run: mdkb update",
            m.pending_embeddings,
            if m.pending_embeddings == 1 { "" } else { "s" }
        ));
    }
    // Projection drift, shown only when non-zero: a permanently-displayed "0
    // orphans" trains the eye to skip the line, and the whole point is that it
    // gets noticed the one time it isn't zero. The remedy is named because
    // neither number is self-explanatory.
    if m.files_unreadable > 0 {
        lines.push(format!(
            "  ⚠ {} entry file{} UNREADABLE — never imported, never searched; \
             fix the frontmatter or merge markers and run: mdkb memory sync",
            m.files_unreadable,
            if m.files_unreadable == 1 { "" } else { "s" }
        ));
    }
    if m.entries_unprojected > 0 {
        lines.push(format!(
            "  ⚠ {} entr{} with no file — DB-only, not shared or backed up; \
             run: mdkb memory sync",
            m.entries_unprojected,
            if m.entries_unprojected == 1 {
                "y"
            } else {
                "ies"
            }
        ));
    }

    out.push_str(&frame("Memory", &lines.join("\n"), WIDTH));
}

fn render_code(out: &mut String, c: &CodeSummary) {
    if c.files == 0 {
        out.push_str(&frame(
            "Code Index",
            "  (not indexed); run: mdkb update --code",
            WIDTH,
        ));
        return;
    }

    let bar_w = 14;
    let mut lines = Vec::new();

    lines.push(format!(
        "  files {:>6}  symbols {:>6}  relations {:>6}",
        c.files, c.symbols, c.relations,
    ));
    if let Some(ts) = c
        .last_indexed
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
    {
        lines.push(format!("  indexed {}", ts.format("%Y-%m-%d %H:%M UTC")));
    }

    if !c.languages.is_empty() {
        let max = c.languages.iter().map(|l| l.symbols).max().unwrap_or(0) as u64;
        lines.push(String::new());
        lines.push("  Languages:".to_string());
        for l in &c.languages {
            let b = bar(l.symbols as u64, max.max(1), bar_w);
            lines.push(format!(
                "    {:10} [{b}] {:>4} files {:>5} syms",
                truncate(&l.language, 10),
                l.files,
                l.symbols,
            ));
        }
    }

    if !c.symbols_by_kind.is_empty() {
        let max = c.symbols_by_kind.iter().map(|k| k.count).max().unwrap_or(0) as u64;
        lines.push(String::new());
        lines.push("  Symbol kinds:".to_string());
        for k in &c.symbols_by_kind {
            let b = bar(k.count as u64, max.max(1), bar_w);
            lines.push(format!(
                "    {:12} [{b}] {:>6}",
                truncate(&k.kind, 12),
                k.count
            ));
        }
    }

    if !c.relations_by_kind.is_empty() {
        let max = c
            .relations_by_kind
            .iter()
            .map(|k| k.count)
            .max()
            .unwrap_or(0) as u64;
        lines.push(String::new());
        lines.push("  Relations:".to_string());
        for k in &c.relations_by_kind {
            let b = bar(k.count as u64, max.max(1), bar_w);
            lines.push(format!(
                "    {:12} [{b}] {:>6}",
                truncate(&k.kind, 12),
                k.count
            ));
        }
    }

    if !c.top_files.is_empty() {
        lines.push(String::new());
        lines.push("  Top files by symbols:".to_string());
        for f in &c.top_files {
            lines.push(format!(
                "    {:>5} syms  {}",
                f.symbols,
                truncate(&f.path, 48)
            ));
        }
    }

    out.push_str(&frame("Code Index", &lines.join("\n"), WIDTH));
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn render_sessions(out: &mut String, s: &SessionsSummary) {
    let mut lines = Vec::new();
    lines.push(format!(
        "  sessions {:>6}  calls {:>6}",
        s.total_sessions, s.total_calls
    ));

    if !s.top_tools.is_empty() {
        let max_calls = s.top_tools.iter().map(|t| t.call_count).max().unwrap_or(1);
        let bar_w = 14;
        lines.push(String::new());
        lines.push("  Top tools:".to_string());
        for t in &s.top_tools {
            let b = bar(t.call_count as u64, max_calls as u64, bar_w);
            lines.push(format!("    {:22} [{b}] {:>5}", t.tool_name, t.call_count));
        }
    }

    out.push_str(&frame("Sessions", &lines.join("\n"), WIDTH));
}

/// "7d" when the log covers the whole window, else the real start of coverage.
fn window_label(since: Option<i64>) -> String {
    match since.and_then(|ts| chrono::DateTime::from_timestamp(ts, 0)) {
        Some(t) => format!("since {} UTC", t.format("%Y-%m-%d %H:%M")),
        None => "7d".to_string(),
    }
}

fn render_hooks(out: &mut String, h: &HooksSummary) {
    let mut body = if h.telemetry_enabled {
        format!("  slow events (7d)  {:>4}", h.slow_events_7d)
    } else {
        "  telemetry off      set [telemetry] hook_events = true in ~/.mdkb/daemon.toml".to_string()
    };

    if !h.events.is_empty() {
        body.push_str("\n\n  Event              Calls  Fired   Conv  Hit%   Avg    P95");
        body.push_str("\n  ─────────────────  ─────  ─────  ─────  ────  ─────  ─────");
        for e in &h.events {
            let hit_pct = if e.invocations > 0 {
                (e.fired as f64 / e.invocations as f64 * 100.0) as u64
            } else {
                0
            };
            let _ = write!(
                body,
                "\n  {:<17}  {:>5}  {:>5}  {:>5}  {:>3}%  {:>4}ms {:>4}ms",
                e.event, e.invocations, e.fired, e.converted, hit_pct, e.avg_ms, e.p95_ms
            );
            if e.deadline_hits > 0 {
                let _ = write!(body, "\n    deadline hits   {}", e.deadline_hits);
            }
            if e.payload_bytes > 0 {
                let _ = write!(body, "\n    payload         {} B", e.payload_bytes);
                for (block, bytes) in &e.payload_blocks {
                    let _ = write!(body, "\n      {block:<20} {bytes} B");
                }
            }
        }
    }

    let _ = write!(
        body,
        "\n\n  mining           {}",
        if h.mining.enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    let _ = write!(body, "\n    reason         {}", h.mining.reason);
    if h.mining.candidate_count > 0 {
        let _ = write!(body, "\n    candidates     {}", h.mining.candidate_count);
    }
    // "enabled" only means the switch is on. These counts are what distinguishes
    // a distiller that works from one that is rejected on every call.
    for o in &h.mining.outcomes_7d {
        let _ = write!(
            body,
            "\n    {:<14} {} ({})",
            o.outcome,
            o.count,
            window_label(h.events_since)
        );
        if let Some(reason) = &o.last_reason {
            // Its own line, because the useful part of a distiller error is at
            // the end ("...stream error: 400") and sharing the count's line left
            // only ~40 columns before the frame cut it off.
            let _ = write!(
                body,
                "\n      ↳ {}",
                truncate(&reason.replace('\n', " "), WIDTH - 12)
            );
        }
    }

    if !h.drift.is_clean() {
        body.push_str("\n\n  ⚠ stale hook registrations — run: mdkb setup hooks");
        if !h.drift.duplicated.is_empty() {
            let _ = write!(body, "\n     duplicated: {}", h.drift.duplicated.join(", "));
        }
        if !h.drift.missing.is_empty() {
            let _ = write!(body, "\n     missing:    {}", h.drift.missing.join(", "));
        }
    }

    out.push_str(&frame("Hooks", &body, WIDTH));
}

fn render_recall(out: &mut String, r: &RecallReport) {
    if r.prompts_by_mode.is_empty() {
        return;
    }
    let modes: Vec<String> = r
        .prompts_by_mode
        .iter()
        .map(|(mode, n)| format!("{mode} {n}"))
        .collect();
    let mut body = format!("  prompts          {}", modes.join(" · "));
    if r.insufficient_data {
        let _ = write!(
            body,
            "\n  labelled         {} — insufficient data (need {RECALL_MIN_LABELLED})",
            r.labelled
        );
    } else {
        let _ = write!(body, "\n  labelled         {}", r.labelled);
    }
    let table = |body: &mut String, title: &str, bands: &[RecallBand]| {
        if bands.is_empty() {
            return;
        }
        let _ = write!(
            body,
            "\n\n  {title:<10} {:<8}  Offer  Inj  Lab   +    −  Miss  Prec",
            "Type"
        );
        for b in bands {
            let c = &b.counts;
            let precision = b
                .precision
                .map_or_else(|| "   –".to_string(), |p| format!("{:>3.0}%", p * 100.0));
            let _ = write!(
                body,
                "\n  {:<10} {:<8}  {:>5}  {:>3}  {:>3}  {:>3}  {:>3}  {:>4}  {precision}",
                c.band,
                truncate(&c.entry_type, 8),
                c.offered,
                c.injected,
                c.labelled,
                c.positive,
                c.negative,
                c.missed
            );
        }
    };
    if r.docs.prompts > 0 {
        let _ = write!(
            body,
            "\n  docs injected    {} of {} prompts ({})",
            r.docs.with_docs,
            r.docs.prompts,
            window_label(r.docs.since)
        );
    }
    table(&mut body, "Band", &r.bands);
    table(&mut body, "Holdout", &r.holdout);
    out.push_str(&frame("Recall", &body, WIDTH));
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::stats_report::*;
    use std::collections::HashMap;

    fn fixture_report() -> StatsReport {
        StatsReport {
            daemon: Default::default(),
            telemetry: Default::default(),
            embedding: Default::default(),
            code_embedding: Default::default(),
            header: HeaderInfo {
                repo: "my-project".to_string(),
                version: "2.0.0".to_string(),
                db_size_bytes: 512 * 1024,
                last_updated: Some(1_700_000_000),
            },
            index: IndexHealth {
                document_count: 42,
                memory_count: 7,
                free_page_ratio: 0.1,
            },
            collections: CollectionsSummary {
                collections: vec![CollectionRow {
                    name: "docs".to_string(),
                    path: "./docs".to_string(),
                    pattern: "**/*.md".to_string(),
                    doc_count: 42,
                }],
            },
            memory: MemorySummary {
                active_count: 7,
                counts_by_type: {
                    let mut m = HashMap::new();
                    m.insert("topic".to_string(), 4);
                    m.insert("decision".to_string(), 2);
                    m.insert("problem".to_string(), 1);
                    m
                },
                reminders_due: 1,
                reminders_upcoming_7d: 2,
                pending_embeddings: 0,
                files_unreadable: 0,
                entries_unprojected: 0,
            },
            code: CodeSummary {
                files: 12,
                symbols: 420,
                relations: 880,
                last_indexed: Some(1_700_000_000),
                languages: vec![
                    LanguageRow {
                        language: "rust".to_string(),
                        files: 8,
                        symbols: 300,
                    },
                    LanguageRow {
                        language: "typescript".to_string(),
                        files: 4,
                        symbols: 120,
                    },
                ],
                symbols_by_kind: vec![
                    KindCount {
                        kind: "Function".to_string(),
                        count: 210,
                    },
                    KindCount {
                        kind: "Struct".to_string(),
                        count: 80,
                    },
                ],
                relations_by_kind: vec![
                    KindCount {
                        kind: "Calls".to_string(),
                        count: 640,
                    },
                    KindCount {
                        kind: "Uses".to_string(),
                        count: 240,
                    },
                ],
                top_files: vec![FileSymbolRow {
                    path: "src/main.rs".to_string(),
                    symbols: 120,
                }],
            },
            sessions: SessionsSummary {
                total_sessions: 5,
                total_calls: 200,
                top_tools: vec![
                    ToolRow {
                        tool_name: "search".to_string(),
                        call_count: 80,
                    },
                    ToolRow {
                        tool_name: "memory_write".to_string(),
                        call_count: 30,
                    },
                ],
            },
            hooks: HooksSummary {
                telemetry_enabled: true,
                slow_events_7d: 3,
                events_since: None,
                events: vec![],
                drift: crate::cli::setup::HookDrift::default(),
                mining: crate::cli::stats_report::MiningStatus {
                    enabled: false,
                    reason: "mining_enabled = false".to_string(),
                    candidate_count: 0,
                    outcomes_7d: Vec::new(),
                },
            },
            quarantine: vec![],
            recall: RecallReport::default(),
            doctor: Vec::new(),
        }
    }

    #[test]
    fn render_surfaces_quarantine_warning_with_salvage_counts() {
        let mut report = fixture_report();
        report.quarantine = vec![crate::store::heal::QuarantineReport {
            corrupt_file: "index.sqlite.corrupt-1700000000".to_string(),
            quarantined_at: 1_700_000_000,
            memory_entries_salvaged: 673,
            memory_edges_salvaged: 12,
            ..Default::default()
        }];
        // fixture_report()'s document_count (42) is > 0, meaning the docs table
        // is already repopulated (auto-rebuild already ran) — the banner must
        // not tell the operator to redo it.
        let out = render(&report, false);
        assert!(
            out.contains("QUARANTINED"),
            "quarantine banner present: {out}"
        );
        assert!(out.contains("673"), "salvaged entry count surfaced");
        assert!(
            out.contains("already re-indexed"),
            "must not ask for a redundant `mdkb update` once docs are back: {out}"
        );
        assert!(
            !out.contains("run `mdkb update`"),
            "stale instruction survives an already-completed rebuild: {out}"
        );
    }

    #[test]
    fn render_quarantine_tells_operator_to_update_when_docs_still_empty() {
        let mut report = fixture_report();
        report.index.document_count = 0;
        report.quarantine = vec![crate::store::heal::QuarantineReport {
            corrupt_file: "index.sqlite.corrupt-1700000000".to_string(),
            quarantined_at: 1_700_000_000,
            memory_entries_salvaged: 673,
            memory_edges_salvaged: 12,
            ..Default::default()
        }];
        let out = render(&report, false);
        assert!(
            out.contains("run `mdkb update`"),
            "docs still empty must surface the actionable next step: {out}"
        );
    }

    #[test]
    fn render_recall_says_when_there_is_too_little_to_judge() {
        let mut report = fixture_report();
        report.recall = build_recall_report(
            vec![crate::store::recall_ledger::BandCounts {
                band: "0.45-0.50".into(),
                entry_type: "decision".into(),
                offered: 12,
                labelled: 3,
                missed: 3,
                ..Default::default()
            }],
            [("shadow".to_string(), 9)].into_iter().collect(),
        );
        let out = render(&report, false);
        assert!(out.contains("shadow 9"), "{out}");
        assert!(out.contains("insufficient data (need 30)"), "{out}");
        assert!(out.contains("0.45-0.50"), "{out}");
        let recall = &out[out.find("Recall").expect("recall section")..];
        assert!(!recall.contains('%'), "no ratio on 3 labels: {recall}");
    }

    #[test]
    fn render_recall_reports_docs_admissions_on_their_own_line() {
        let mut report = fixture_report();
        report.recall =
            build_recall_report(vec![], [("automatic".to_string(), 9)].into_iter().collect());
        report.recall.docs = DocsAdmissions {
            prompts: 9,
            with_docs: 2,
            since: None,
        };
        let out = render(&report, false);
        assert!(
            out.contains("docs injected    2 of 9 prompts (7d)"),
            "{out}"
        );

        // 2026-10-05 13:52:03 UTC
        report.recall.docs.since = Some(1_791_208_323);
        let out = render(&report, false);
        assert!(out.contains("(since 2026-10-05 13:52 UTC)"), "{out}");
    }

    #[test]
    fn render_omits_recall_when_nothing_was_recorded() {
        assert!(!render(&fixture_report(), false).contains("Recall"));
    }

    #[test]
    fn render_omits_quarantine_when_healthy() {
        let out = render(&fixture_report(), false);
        assert!(!out.contains("QUARANTINED"), "no banner on a healthy store");
    }

    fn quarantine_fixture(ts: i64) -> crate::store::heal::QuarantineReport {
        crate::store::heal::QuarantineReport {
            corrupt_file: format!("index.sqlite.corrupt-{ts}"),
            quarantined_at: ts,
            memory_entries_salvaged: 673,
            memory_edges_salvaged: 12,
            salvage_succeeded: true,
            ..Default::default()
        }
    }

    /// A 3.8/3.9 report has no `salvage_succeeded`; the sweep keeps its copy
    /// forever, so the banner must not promise automatic removal.
    #[test]
    fn render_quarantine_does_not_promise_removal_of_a_kept_copy() {
        let mut r = fixture_report();
        let mut legacy = quarantine_fixture(1_700_000_000);
        legacy.salvage_succeeded = false;
        r.quarantine = vec![legacy];
        let out = render(&r, false);
        assert!(!out.contains("removed automatically"), "{out}");
        assert!(
            out.contains("kept: report cannot prove the salvage; delete by hand"),
            "{out}"
        );
        for line in out.lines() {
            assert!(line.chars().count() <= WIDTH, "line too wide: {line:?}");
        }
    }

    /// The banner exists to tell the operator when it will clear. `frame`
    /// ellipsizes overlong lines, so a too-wide layout silently eats that
    /// sentence and the warning reads as permanent — exactly the state found
    /// in the wild (a healthy store nagging about a 3-week-old file).
    #[test]
    fn render_quarantine_keeps_cleanup_command_intact() {
        let mut r = fixture_report();
        r.quarantine = vec![quarantine_fixture(1_700_000_000)];
        let out = render(&r, false);
        assert!(
            out.contains("copy removed automatically 15 days after quarantine"),
            "retention sentence truncated or missing: {out}"
        );
        assert!(
            out.contains("index.sqlite.corrupt-1700000000 (2023-11-14)"),
            "filename and date must survive in full: {out}"
        );
        assert!(
            out.contains("salvaged 673 memory entries, 12 edges"),
            "salvage counts must survive in full: {out}"
        );
    }

    #[test]
    fn render_quarantine_lines_fit_width() {
        let mut r = fixture_report();
        r.quarantine = vec![quarantine_fixture(1_700_000_000)];
        let out = render(&r, false);
        let banner: Vec<&str> = out.lines().take_while(|l| !l.contains("mdkb")).collect();
        assert!(banner.len() > 3, "banner rendered: {out}");
        for line in &banner {
            assert!(
                !line.contains('…'),
                "quarantine line ellipsized: {line:?}\nfull: {out}"
            );
            let len = line.chars().count();
            assert!(len <= WIDTH, "line too wide ({len} > {WIDTH}): {line:?}");
        }
    }

    /// Several outstanding quarantines are common (corruption tends to recur).
    /// Status and remediation are properties of the store, not of each file,
    /// so they must not be repeated once per report.
    #[test]
    fn render_quarantine_lists_every_file_but_states_remedy_once() {
        let mut r = fixture_report();
        r.quarantine = vec![
            quarantine_fixture(1_700_000_000),
            quarantine_fixture(1_700_086_400),
        ];
        let out = render(&r, false);
        assert!(out.contains("index.sqlite.corrupt-1700000000"));
        assert!(out.contains("index.sqlite.corrupt-1700086400"));
        assert_eq!(
            out.matches("removed automatically").count(),
            1,
            "remediation repeated per file: {out}"
        );
        assert_eq!(
            out.matches("already re-indexed").count(),
            1,
            "docs status repeated per file: {out}"
        );
        for line in out.lines() {
            let len = line.chars().count();
            assert!(len <= WIDTH, "line too wide ({len} > {WIDTH}): {line:?}");
        }
    }

    /// A pathological filename must still not break the frame: `frame` may
    /// ellipsize it, but the box must stay square and nothing may panic.
    #[test]
    fn render_quarantine_survives_overlong_filename() {
        let mut r = fixture_report();
        r.quarantine = vec![crate::store::heal::QuarantineReport {
            corrupt_file: format!("index.sqlite.corrupt-{}", "9".repeat(120)),
            quarantined_at: 1_700_000_000,
            memory_entries_salvaged: 0,
            memory_edges_salvaged: 0,
            ..Default::default()
        }];
        let out = render(&r, false);
        assert!(out.contains("QUARANTINED"));
        for line in out.lines() {
            let len = line.chars().count();
            assert!(len <= WIDTH, "line too wide ({len} > {WIDTH}): {line:?}");
        }
    }

    #[test]
    fn render_contains_all_section_titles() {
        let out = render(&fixture_report(), false);
        for title in &[
            "mdkb",
            "Index Health",
            "Collections",
            "Memory",
            "Code Index",
            "Sessions",
            "Hooks",
        ] {
            assert!(out.contains(title), "missing section '{title}'");
        }
    }

    #[test]
    fn render_header_shows_repo_and_version() {
        let out = render(&fixture_report(), false);
        assert!(out.contains("my-project"));
        assert!(out.contains("2.0.0"));
    }

    #[test]
    fn render_memory_shows_entry_types() {
        let out = render(&fixture_report(), false);
        assert!(out.contains("topic"));
        assert!(out.contains("decision"));
        assert!(out.contains("reminders DUE"));
    }

    #[test]
    fn render_code_shows_languages() {
        let out = render(&fixture_report(), false);
        assert!(out.contains("rust"));
        assert!(out.contains("typescript"));
    }

    #[test]
    fn render_sessions_shows_totals() {
        let out = render(&fixture_report(), false);
        assert!(out.contains('5')); // sessions
        assert!(out.contains("200")); // calls
        assert!(out.contains("search"));
    }

    #[test]
    fn render_hooks_shows_slow_count() {
        let out = render(&fixture_report(), false);
        assert!(out.contains('3')); // slow_events_7d
    }

    /// Catches: zero counts read as "no hook activity" when the logs are simply off.
    #[test]
    fn render_hooks_says_telemetry_is_off_instead_of_showing_zeros() {
        let mut report = fixture_report();
        report.hooks.telemetry_enabled = false;
        let out = render(&report, false);
        assert!(out.contains("telemetry off"), "{out}");
        assert!(!out.contains("slow events"), "{out}");
    }

    #[test]
    fn render_hooks_shows_deadline_hits_only_when_present() {
        let mut report = fixture_report();
        let stats = |event: &str, deadline_hits| crate::cli::stats_report::HookEventStats {
            event: event.to_string(),
            invocations: 3,
            fired: 1,
            converted: 0,
            avg_ms: 3,
            p95_ms: 5,
            deadline_hits,
            payload_bytes: 0,
            payload_blocks: Default::default(),
        };
        report.hooks.events.push(stats("user_prompt_submit", 2));
        report.hooks.events.push(stats("pre_tool_use", 0));
        let out = render(&report, false);
        assert_eq!(
            out.matches("deadline").count(),
            1,
            "one deadline line, for the event that hit it: {out}"
        );
        assert!(out.contains("deadline hits"), "{out}");
    }

    #[test]
    fn render_hooks_shows_payload_bytes_per_hook_and_block() {
        let mut report = fixture_report();
        report
            .hooks
            .events
            .push(crate::cli::stats_report::HookEventStats {
                event: "pre_tool_use".to_string(),
                invocations: 2,
                fired: 1,
                converted: 0,
                avg_ms: 3,
                p95_ms: 5,
                deadline_hits: 0,
                payload_bytes: 32,
                payload_blocks: [
                    ("search_redirect".to_string(), 20),
                    ("prior".to_string(), 12),
                ]
                .into(),
            });
        let out = render(&report, false);
        assert!(out.contains("32 B"), "hook payload total missing: {out}");
        assert!(
            out.contains("search_redirect"),
            "redirect block missing: {out}"
        );
        assert!(out.contains("20 B"), "redirect bytes missing: {out}");
        assert!(out.contains("prior"), "prior block missing: {out}");
        assert!(out.contains("12 B"), "prior bytes missing: {out}");
    }

    #[test]
    fn render_hooks_shows_drift_warning_when_present() {
        let mut r = fixture_report();
        r.hooks.drift = crate::cli::setup::HookDrift {
            duplicated: vec!["SessionStart".to_string()],
            missing: vec!["Stop".to_string()],
        };
        let out = render(&r, false);
        assert!(
            out.contains("stale hook registrations"),
            "warning header missing"
        );
        assert!(out.contains("mdkb setup hooks"), "remediation hint missing");
        assert!(out.contains("SessionStart"), "duplicated event listed");
        assert!(out.contains("Stop"), "missing event listed");
    }

    #[test]
    fn render_hooks_clean_drift_shows_no_warning() {
        let out = render(&fixture_report(), false);
        assert!(!out.contains("stale hook registrations"));
    }

    #[test]
    fn render_hooks_shows_mining_status_and_reason() {
        let out = render(&fixture_report(), false);
        assert!(out.contains("mining"), "mining status line present");
        assert!(out.contains("disabled"), "fixture mining is disabled");
        assert!(
            out.contains("mining_enabled = false"),
            "the reason must be shown: {out}"
        );
    }

    #[test]
    fn render_hooks_shows_mining_enabled() {
        let mut r = fixture_report();
        r.hooks.mining = crate::cli::stats_report::MiningStatus {
            enabled: true,
            reason: "active (distiller: codex)".to_string(),
            candidate_count: 3,
            outcomes_7d: Vec::new(),
        };
        let out = render(&r, false);
        assert!(out.contains("enabled"));
        assert!(out.contains("codex"));
        assert!(
            out.contains("candidates"),
            "candidate count surfaced when > 0"
        );
    }

    /// "enabled" is not an answer to "is mining working?".
    ///
    /// A distiller rejected on every call and a distiller that was never invoked
    /// both render as `enabled` with zero candidates. The per-outcome counts, and
    /// the reason behind a failure, are what tell them apart — so both have to
    /// reach the rendered report, not just the JSON.
    #[test]
    fn render_hooks_shows_why_mining_produced_nothing() {
        use crate::cli::stats_report::MiningOutcomeCount;

        let mut r = fixture_report();
        r.hooks.mining = crate::cli::stats_report::MiningStatus {
            enabled: true,
            reason: "active (distiller: codex)".to_string(),
            candidate_count: 0,
            outcomes_7d: vec![
                MiningOutcomeCount {
                    outcome: "gated".to_string(),
                    count: 97,
                    last_reason: None,
                },
                MiningOutcomeCount {
                    outcome: "failed".to_string(),
                    count: 8,
                    last_reason: Some("codex exited 1: stream error: 400\nBad Request".to_string()),
                },
            ],
        };
        let out = render(&r, false);
        assert!(out.contains("gated"), "outcome counts must render: {out}");
        assert!(out.contains("97"), "the count itself must render: {out}");
        assert!(
            out.contains("stream error: 400"),
            "the reason a run failed is the actionable part: {out}"
        );
        assert!(
            !out.contains("400\nBad Request"),
            "a multi-line reason must be folded onto one line: {out}"
        );
    }

    #[test]
    fn render_empty_collections_shows_none() {
        let mut r = fixture_report();
        r.collections.collections.clear();
        let out = render(&r, false);
        assert!(out.contains("(none)"));
    }

    #[test]
    fn render_no_code_shows_not_indexed() {
        let mut r = fixture_report();
        r.code.files = 0;
        r.code.symbols = 0;
        r.code.relations = 0;
        r.code.languages.clear();
        r.code.symbols_by_kind.clear();
        r.code.relations_by_kind.clear();
        r.code.top_files.clear();
        let out = render(&r, false);
        assert!(out.contains("(not indexed)"));
    }

    #[test]
    fn render_code_shows_totals_and_sections() {
        let out = render(&fixture_report(), false);
        assert!(out.contains("files"));
        assert!(out.contains("symbols"));
        assert!(out.contains("relations"));
        assert!(out.contains("Languages:"));
        assert!(out.contains("Symbol kinds:"));
        assert!(out.contains("Relations:"));
        assert!(out.contains("Top files by symbols:"));
        assert!(out.contains("Function"));
        assert!(out.contains("Calls"));
        assert!(out.contains("src/main.rs"));
    }

    #[test]
    fn render_lines_all_fit_width() {
        let out = render(&fixture_report(), false);
        for line in out.lines() {
            let len = line.chars().count();
            assert!(len <= WIDTH, "line too wide ({len} > {WIDTH}): {line:?}");
        }
    }
}
