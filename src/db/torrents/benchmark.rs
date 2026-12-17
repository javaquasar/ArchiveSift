//! Hooks for the opt-in search example.
use std::collections::BTreeMap;

use super::*;

/// Open the same database with a fresh application runtime and read pool.
pub fn fresh_database(path: &Path) -> Database {
    let path = database_identity(path);
    let runtime = Arc::new(DatabaseRuntime::new(path.clone()));
    Database { path, runtime }
}

pub fn select(db: &Database, query: &TorrentQuery, root: &Path) -> AppResult<(Vec<i64>, usize)> {
    db.read_torrent_page(query, Some(root), None, |_, ids, total| Ok((ids, total)))
}

pub fn summaries(
    db: &Database,
    query: &TorrentQuery,
    root: &Path,
) -> AppResult<TorrentSummaryPage> {
    db.search_torrent_summaries_with_storage(query, Some(root), None)
}

/// Use the actual selection statements and bound arguments used by search.
pub fn explain(
    db: &Database,
    query: &TorrentQuery,
    root: &Path,
) -> AppResult<BTreeMap<&'static str, Vec<String>>> {
    db.with_torrent_search(query, Some(root), None, |connection, filters, values| {
        TorrentSelection::new(query, filters)?.explain(connection, values)
    })
}
