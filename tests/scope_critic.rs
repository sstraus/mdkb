//! Adversarial source-search coverage for story 014-58cf.
use mdkb::core::source_search::{SourceRequest, search};
use std::fs;

#[test]
fn scoped_search_does_not_inherit_binary_failure_from_prefix_sibling() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/current.rs"), "needle\n").unwrap();
    fs::write(root.join(".gitignore"), "# mdkb:index\nsrc-old/*\n").unwrap();
    let patterns = ["needle".to_string()];
    let request = |path| SourceRequest {
        patterns: &patterns,
        path,
        regex: false,
        ignore_case: false,
        limit: 10,
    };
    let before = search(root, request(Some("src"))).unwrap();
    fs::create_dir(root.join("src-old")).unwrap();
    fs::write(root.join("src-old/binary"), b"\0needle").unwrap();
    let all = search(root, request(None)).unwrap();
    assert_eq!(all.status, "partial");
    let scoped = search(root, request(Some("src"))).unwrap();
    assert_eq!(scoped.status, "complete");
    assert_eq!(scoped.coverage.entries_seen, before.coverage.entries_seen);
    assert_eq!(scoped.coverage.failed_files_total, 0);
    assert_eq!(scoped.coverage.files_scanned, 1);
    assert_eq!(scoped.hits.len(), 1);
    assert_eq!(scoped.hits[0].file, "src/current.rs");
}

#[cfg(unix)]
#[test]
fn missing_hint_ignores_outside_and_dangling_candidates_before_selecting_local_file() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(outside.path().join("secret"), "needle").unwrap();
    symlink(outside.path().join("secret"), root.join("name.a")).unwrap();
    symlink(root.join("nonexistent"), root.join("name.b")).unwrap();
    fs::write(root.join("name.c"), "needle").unwrap();
    let patterns = ["needle".to_string()];
    let err = search(
        root,
        SourceRequest {
            patterns: &patterns,
            path: Some("name"),
            regex: false,
            ignore_case: false,
            limit: 10,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("Did you mean `name.c`?"), "{err}");
    assert!(!err.contains("secret"), "{err}");
    assert!(!err.contains("name.a"), "{err}");
    assert!(!err.contains("name.b"), "{err}");
}

#[cfg(unix)]
#[test]
fn inaccessible_ignored_scope_cannot_be_reported_as_a_complete_negative() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let hidden = root.join("excluded");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("secret.rs"), "needle\n").unwrap();
    fs::write(root.join(".gitignore"), "/excluded/\n").unwrap();
    let original = fs::metadata(&hidden).unwrap().permissions();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    let inaccessible = fs::read_dir(&hidden).is_err();
    let patterns = ["needle".to_string()];
    let result = search(
        root,
        SourceRequest {
            patterns: &patterns,
            path: Some("excluded"),
            regex: false,
            ignore_case: false,
            limit: 10,
        },
    );
    fs::set_permissions(&hidden, original).unwrap();
    // Privileged runs can read the directory despite its mode.
    if inaccessible {
        let result = result.unwrap();
        assert_eq!(result.status, "partial");
        assert!(result.coverage.failed_files_total > 0);
    }
}
