use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use super::tests::searchable_page;
use super::*;
use crate::models::RatingOptions;

#[test]
fn torrent_search_hydrates_from_the_same_snapshot_as_selection() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::new(root.path().join("library.sqlite3"));
    db.initialize().unwrap();
    let id = searchable_page(&db, 1, &[("content_title", "Snapshot fixture")]);
    let query = TorrentQuery {
        text: "Snapshot fixture".into(),
        rating: RatingOptions {
            minimum: Some(4),
            sort: RatingSort::Highest,
        },
        ..Default::default()
    };

    for summaries in [false, true] {
        db.set_page_rating(id, Some(5)).unwrap();
        db.set_torrent_downloaded(id, false).unwrap();
        let visible = std::thread::scope(|scope| {
            let (selected, wait_for_selection) = mpsc::sync_channel(0);
            let (committed, wait_for_commit) = mpsc::sync_channel(0);
            let db = &db;
            scope.spawn(move || {
                wait_for_selection
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                db.set_page_rating(id, Some(1)).unwrap();
                db.set_torrent_downloaded(id, true).unwrap();
                committed.send(()).unwrap();
            });
            db.read_torrent_page(&query, None, None, |connection, ids, total| {
                assert_eq!(total, 1);
                assert_eq!(ids, [id]);
                selected.send(()).unwrap();
                wait_for_commit
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                if summaries {
                    let card = search::read_summaries(connection, ids, total)?
                        .cards
                        .remove(0);
                    Ok((card.page_id, card.rating, card.is_downloaded))
                } else {
                    let card = read_cards(connection, &ids)?.remove(0);
                    Ok((card.page_id, card.rating, card.is_downloaded))
                }
            })
            .unwrap()
        });
        assert_eq!(visible, (id, Some(5), false));
        let new_view = db.search_torrent_summaries(&query).unwrap();
        assert_eq!(new_view.total, 0);
        assert!(new_view.cards.is_empty());
        assert!(db.torrent_card(id).unwrap().is_downloaded);
    }
}

#[test]
fn materialized_torrent_selection_evaluates_its_filter_once_per_card() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::new(root.path().join("library.sqlite3"));
    db.initialize().unwrap();
    for index in 0..83 {
        searchable_page(&db, index, &[]);
    }
    let evaluations = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&evaluations);
    let connection = db.connect().unwrap();
    connection
        .create_scalar_function(
            "count_torrent_filter",
            1,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                counter.fetch_add(1, Ordering::Relaxed);
                Ok(ctx.get::<i64>(0)? % 2 == 0)
            },
        )
        .unwrap();
    let filters = "FROM torrent_cards tc JOIN source_pages sp ON sp.id = tc.page_id
                   WHERE count_torrent_filter(sp.id)";
    let query = TorrentQuery {
        text: "materialized".into(),
        ..Default::default()
    };
    let selection = TorrentSelection::new(&query, filters).unwrap();
    let (page, total) = selection.execute(&connection, &[], None).unwrap();
    assert_eq!((page.len(), total), (40, 41));
    assert_eq!(evaluations.swap(0, Ordering::Relaxed), 83);

    let empty = TorrentSelection::new(
        &TorrentQuery {
            offset: 120,
            ..query
        },
        filters,
    )
    .unwrap();
    assert_eq!(empty.execute(&connection, &[], None).unwrap(), (vec![], 41));
    assert_eq!(evaluations.load(Ordering::Relaxed), 83);
}

#[test]
fn torrent_search_cancellation_interrupts_selection_and_hydration() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::new(root.path().join("library.sqlite3"));
    db.initialize().unwrap();
    let id = searchable_page(
        &db,
        1,
        &[
            ("actor", "Example Actor"),
            ("content_title", "Example title"),
        ],
    );
    let assert_interrupted = |error: Box<dyn std::error::Error + Send + Sync>| {
        assert!(
            matches!(
                error.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error {
                        code: rusqlite::ErrorCode::OperationInterrupted,
                        ..
                    },
                    _
                ))
            ),
            "{error:?}"
        );
    };

    let cancel_selection = QueryCancellation::default();
    let query = TorrentQuery {
        actors: vec!["Actor".into()],
        ..Default::default()
    };
    let error = db
        .with_torrent_search(
            &query,
            None,
            Some(&cancel_selection),
            |connection, filters, values| {
                let token = cancel_selection.clone();
                connection.create_scalar_function(
                    "torrent_fold",
                    1,
                    FunctionFlags::SQLITE_UTF8,
                    move |ctx| {
                        token.cancel();
                        Ok(fold(ctx.get_raw(0).as_str()?))
                    },
                )?;
                TorrentSelection::new(&query, filters)?.execute(
                    connection,
                    values,
                    Some(&cancel_selection),
                )
            },
        )
        .unwrap_err();
    assert_interrupted(error);
    assert_eq!(
        db.search_torrent_summaries(&query).unwrap().cards[0].page_id,
        id
    );

    let cancel_hydration = QueryCancellation::default();
    let query = TorrentQuery {
        text: "Example".into(),
        ..Default::default()
    };
    let error = db
        .read_torrent_page(
            &query,
            None,
            Some(&cancel_hydration),
            |connection, ids, total| {
                assert_eq!(ids, [id]);
                let token = cancel_hydration.clone();
                connection.create_scalar_function(
                    "trim",
                    1,
                    FunctionFlags::SQLITE_UTF8,
                    move |ctx| {
                        token.cancel();
                        Ok(ctx.get_raw(0).as_str()?.trim_matches(' ').to_owned())
                    },
                )?;
                let result = search::read_summaries(connection, ids, total);
                // SQLite keeps a deleted override registered ahead of the builtin.
                // Restore one-argument trim behavior on this disposable reader.
                connection.create_scalar_function(
                    "trim",
                    1,
                    FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
                    |ctx| {
                        Ok(ctx
                            .get::<Option<String>>(0)?
                            .map(|value| value.trim_matches(' ').to_owned()))
                    },
                )?;
                result
            },
        )
        .unwrap_err();
    assert_interrupted(error);
    let page = db.search_torrent_summaries(&query).unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.cards[0].content_title, "Example title");
}
