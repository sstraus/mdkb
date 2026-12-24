//! Live source scope must preserve the whole-tree admission policy.
use mdkb::core::source_search::{SourceRequest, SourceResult, search};
use std::{fs, path::Path};

fn write(root: &Path, path: &str, content: impl AsRef<[u8]>) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
}

fn query(root: &Path, path: Option<&str>) -> SourceResult {
    search(
        root,
        SourceRequest {
            patterns: &["needle".into()],
            path,
            regex: false,
            ignore_case: false,
            limit: 1000,
        },
    )
    .unwrap()
}

#[test]
fn scoped_visits_do_not_grow_with_siblings_in_either_pass() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, ".gitignore", "# mdkb:index\n*.generated\n");
    write(root, "src/selected.rs", "needle original\n");
    write(root, "src/forced.generated", "needle forced\n");
    let file = query(root, Some("src/selected.rs"));
    let subtree = query(root, Some("src"));
    let forced = query(root, Some("src/forced.generated"));
    assert_eq!(subtree.hits.len(), 2);
    assert_eq!(file.hits.len(), 1);
    assert_eq!(forced.hits.len(), 1);
    for i in 0..128 {
        write(
            root,
            &format!("sibling-{i}/deep/file.generated"),
            "needle sibling\n",
        );
        write(root, &format!("src/sibling-{i}.rs"), "unrelated\n");
    }
    let same_file = query(root, Some("src/selected.rs"));
    assert_eq!(same_file.coverage.entries_seen, file.coverage.entries_seen);
    assert_eq!(same_file.hits, file.hits);
    let same_forced = query(root, Some("src/forced.generated"));
    assert_eq!(
        same_forced.coverage.entries_seen,
        forced.coverage.entries_seen
    );
    assert_eq!(same_forced.hits, forced.hits);
    // Remove only the new files inside the selected subtree. External sibling
    // growth remains, and a live edit must be observed without indexing.
    for i in 0..128 {
        fs::remove_file(root.join(format!("src/sibling-{i}.rs"))).unwrap();
    }
    write(root, "src/selected.rs", "needle changed\n");
    let changed = query(root, Some("src"));
    assert_eq!(changed.coverage.entries_seen, subtree.coverage.entries_seen);
    assert_eq!(changed.status, "complete");
    assert!(changed.hits.iter().any(|h| h.content == "needle changed"));
}

#[test]
fn scoped_admission_matches_unscoped_policy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        ".gitignore",
        "/src/ignored/\n# mdkb:index\n*.generated\n",
    );
    write(root, "src/.gitignore", "local.rs\n");
    for file in [
        "src/keep.rs",
        "src/local.rs",
        "src/ignored/hidden.rs",
        "src/ignored/forced.generated",
        "src/.hidden/forced.generated",
        "src/nested/plain.rs",
        "src/nested/forced.generated",
        "src/stray/plain.rs",
        "src/.hidden/plain.rs",
        "other.rs",
    ] {
        write(root, file, "needle\n");
    }
    write(root, "src/nested/.mdkb/index.sqlite", "");
    fs::create_dir_all(root.join("src/stray/.mdkb")).unwrap();
    let all = query(root, None);
    let named: Vec<_> = all.hits.iter().map(|h| h.file.as_str()).collect();
    for admitted in [
        "src/keep.rs",
        "src/ignored/forced.generated",
        "src/.hidden/forced.generated",
        "src/nested/forced.generated",
        "src/stray/plain.rs",
    ] {
        assert!(named.contains(&admitted), "{admitted}: {named:?}");
    }
    for denied in [
        "src/local.rs",
        "src/ignored/hidden.rs",
        "src/nested/plain.rs",
        "src/.hidden/plain.rs",
    ] {
        assert!(!named.contains(&denied), "{denied}: {named:?}");
    }
    for scope in [
        "src",
        "src/ignored",
        "src/ignored/hidden.rs",
        "src/nested",
        "src/nested/plain.rs",
        "src/.hidden",
        "src/stray",
        "src/local.rs",
    ] {
        let expected: Vec<_> = all
            .hits
            .iter()
            .filter(|h| Path::new(&h.file).starts_with(scope))
            .cloned()
            .collect();
        let actual = query(root, Some(scope));
        assert_eq!(actual.hits, expected, "{scope}");
        if expected.is_empty() {
            assert_eq!(actual.status, "partial", "{scope}");
        }
    }
}

#[test]
fn scoped_mdkbignore_and_custom_exclusions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        ".mdkb/config.toml",
        "[code.indexing]\nrespect_gitignore = false\nignore_patterns = ['**/custom.rs']\n",
    );
    write(root, ".gitignore", "src/keep.rs\n");
    write(root, "src/.mdkbignore", "local.rs\n");
    for file in ["src/keep.rs", "src/local.rs", "src/custom.rs"] {
        write(root, file, "needle\n");
    }
    let all = query(root, None);
    assert_eq!(all.hits.len(), 1);
    assert_eq!(all.hits[0].file, "src/keep.rs");
    assert_eq!(query(root, Some("src")).hits, all.hits);
    for excluded in ["src/local.rs", "src/custom.rs"] {
        let result = query(root, Some(excluded));
        assert!(result.hits.is_empty());
        assert_eq!(result.status, "partial");
    }
}

#[test]
fn diagnostics_prioritize_real_failures_over_binary_skips() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for i in 0..30 {
        write(root, &format!("a-{i}.bin"), [0, 1]);
    }
    write(root, "z.rs", [0xff]);
    let result = query(root, None);
    assert_eq!(result.status, "partial");
    assert_eq!(result.coverage.failed_files_total, 31);
    assert_eq!(result.coverage.failed_files.len(), 20);
    assert!(
        result
            .coverage
            .failed_files
            .iter()
            .any(|message| message == "z.rs: invalid UTF-8")
    );
    assert!(
        result
            .coverage
            .failed_files
            .iter()
            .any(|message| message.contains("binary file"))
    );
}

#[cfg(unix)]
#[test]
fn missing_hints_and_symlinks_stay_inside_resolved_root() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let outside = dir.path().join("outside");
    write(&root, "src/local.rs", "needle\n");
    write(&outside, "secret.rs", "needle\n");
    symlink(&outside, root.join("escape")).unwrap();
    symlink(outside.join("secret.rs"), root.join("leak.rs")).unwrap();
    symlink(root.join("src/local.rs"), root.join("alias.rs")).unwrap();
    let error = |path| {
        search(
            &root,
            SourceRequest {
                patterns: &["needle".into()],
                path: Some(path),
                regex: false,
                ignore_case: false,
                limit: 10,
            },
        )
        .unwrap_err()
        .to_string()
    };
    let missing = error("src/local");
    assert!(missing.contains(&root.canonicalize().unwrap().display().to_string()));
    assert!(missing.contains("src/local.rs"));
    for path in ["escape/secret", "../outside/secret", "leak"] {
        assert!(!error(path).contains("Did you mean"));
    }
    for path in ["escape/secret.rs", "../outside/secret.rs", "leak.rs"] {
        assert!(error(path).contains("escapes repository root"));
    }
    assert_eq!(
        query(&root, Some("alias.rs")).hits,
        query(&root, Some("src/local.rs")).hits
    );
    assert_eq!(query(&root, None).hits.len(), 1);
}

#[test]
fn scoped_worktree_common_excludes_match_unscoped_policy() {
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join("linked");
    let git_dir = dir.path().join("main/.git");
    let canonical_git_dir = dir.path().canonicalize().unwrap().join("main/.git");
    write(&git_dir, "info/exclude", "excluded.rs\n");
    write(&git_dir, "worktrees/linked/commondir", "../..\n");
    write(
        &worktree,
        ".git",
        format!(
            "gitdir: {}\n",
            canonical_git_dir.join("worktrees/linked").display()
        ),
    );
    write(&worktree, "src/excluded.rs", "needle\n");
    write(&worktree, "src/keep.rs", "needle\n");
    let all = query(&worktree, None);
    assert_eq!(all.hits.len(), 1);
    assert_eq!(all.hits[0].file, "src/keep.rs");
    assert_eq!(query(&worktree, Some("src")).hits, all.hits);
    let excluded = query(&worktree, Some("src/excluded.rs"));
    assert_eq!(excluded.status, "partial");
    assert!(excluded.hits.is_empty());
}
