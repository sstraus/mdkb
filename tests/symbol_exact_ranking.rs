//! Ranking at the code-storage query boundary, before truncation.
use mdkb::code::storage::{CodeDb, FileMatch, NameMatch};
use mdkb::code::symbol::Symbol;

fn insert(db: &CodeDb, path: &str, name: &str, kind: &str, line: u32) {
    let file = db
        .insert_file(path, path, "hash", None, None, None)
        .unwrap();
    db.insert_symbol(
        name, kind, file, path, line, None, None, None, 0, None, None, None, None,
    )
    .unwrap();
}

fn locations(symbols: &[Symbol]) -> Vec<(&str, u32)> {
    symbols
        .iter()
        .map(|symbol| (symbol.file_path.as_ref(), symbol.range.start_line))
        .collect()
}

// Catches: sorting only after LIMIT, ranking all paths by depth, changing
// explicit or fuzzy search order, losing counts, or changing name resolution.
#[test]
fn unscoped_exact_prefers_shallow_matching_stems_before_limit() {
    let temp = tempfile::tempdir().unwrap();
    let db = CodeDb::create(temp.path().join("code.sqlite")).unwrap();
    for (path, kind, line) in [
        ("src/main.rs", "Function", 20),
        ("fixtures/alpha/main.rs", "Function", 9),
        ("assets/a.py", "Function", 2),
        ("src/main.rs", "Module", 1),
        ("fixtures/b.py", "Function", 8),
        ("fixtures/z/main.rs", "Function", 5),
        ("fixtures/main.helper.rs", "Function", 3),
        ("fixtures/main.rs/helper.py", "Function", 4),
        ("src/main.go", "Function", 7),
    ] {
        insert(&db, path, "main", kind, line);
    }

    let (hits, total) = db
        .query_symbols(NameMatch::Exact("main"), None, None, 3)
        .unwrap();
    assert_eq!(total, 9);
    assert_eq!(
        locations(&hits),
        [("src/main.go", 7), ("src/main.rs", 1), ("src/main.rs", 20)]
    );

    let (hits, total) = db
        .query_symbols(NameMatch::Exact("main"), Some("Function"), None, 5)
        .unwrap();
    assert_eq!(total, 8);
    assert_eq!(
        locations(&hits),
        [
            ("src/main.go", 7),
            ("src/main.rs", 20),
            ("fixtures/alpha/main.rs", 9),
            ("fixtures/z/main.rs", 5),
            ("assets/a.py", 2)
        ]
    );

    let (hits, total) = db
        .query_symbols(
            NameMatch::Exact("main"),
            None,
            Some(FileMatch::Prefix("fixtures/")),
            5,
        )
        .unwrap();
    assert_eq!(total, 5);
    assert_eq!(
        locations(&hits),
        [
            ("fixtures/alpha/main.rs", 9),
            ("fixtures/b.py", 8),
            ("fixtures/main.helper.rs", 3),
            ("fixtures/main.rs/helper.py", 4),
            ("fixtures/z/main.rs", 5)
        ]
    );
    let (hits, total) = db
        .query_symbols(
            NameMatch::Exact("main"),
            None,
            Some(FileMatch::Contains("fixtures/b.py")),
            1,
        )
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(locations(&hits), [("fixtures/b.py", 8)]);

    for name in [NameMatch::Fuzzy("main"), NameMatch::Any] {
        let (hits, total) = db.query_symbols(name, None, None, 1).unwrap();
        assert_eq!(total, 9);
        assert_eq!(locations(&hits), [("assets/a.py", 2)]);
    }
    let hits = db.find_symbols_by_name("main").unwrap();
    assert_eq!(locations(&hits)[0], ("assets/a.py", 2));
}

// Catches: treating '_' as a wildcard, case-folding stem equality, or
// overlooking an extensionless matching file at the project root.
#[test]
fn exact_stem_match_is_literal_and_works_at_root() {
    let temp = tempfile::tempdir().unwrap();
    let db = CodeDb::create(temp.path().join("code.sqlite")).unwrap();
    for path in [
        "1/parseXdata.py",
        "2/Parse_data.py",
        "3/parse_data.py",
        "parse_data",
    ] {
        insert(&db, path, "parse_data", "Function", 1);
    }
    let (hits, total) = db
        .query_symbols(NameMatch::Exact("parse_data"), None, None, 4)
        .unwrap();
    assert_eq!(total, 4);
    assert_eq!(
        locations(&hits),
        [
            ("parse_data", 1),
            ("3/parse_data.py", 1),
            ("1/parseXdata.py", 1),
            ("2/Parse_data.py", 1)
        ]
    );
}
