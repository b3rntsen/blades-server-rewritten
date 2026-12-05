//! Every migration must have a unique diesel version.
//!
//! diesel CLI keys a migration on the part of its directory name before the
//! first `_`. Two directories with the same prefix are one migration to it, so
//! `diesel migration run` on a fresh database silently skips one of them and the
//! server then fails on a missing table. Production's own runner (arena-migrate
//! in docker-compose.arena.yml) keys on the whole name, so it never noticed.

use std::collections::BTreeMap;
use std::path::Path;

#[test]
fn migration_versions_are_unique() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../migrations");
    let mut by_version: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).expect("read migrations/") {
        let entry = entry.expect("dir entry");
        if !entry.file_type().expect("file type").is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let version: String = name
            .split('_')
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect();
        by_version.entry(version).or_default().push(name);
    }
    assert!(by_version.len() > 10, "found too few migrations in {dir:?}");
    let dups: Vec<_> = by_version
        .values()
        .filter(|names| names.len() > 1)
        .collect();
    assert!(
        dups.is_empty(),
        "migrations sharing a diesel version (rename one; see docker-compose.arena.yml RENAMES): {dups:?}"
    );
}
