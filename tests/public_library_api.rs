use std::collections::HashSet;
use std::error::Error;

use archive_sift::{
    db::{Database, QueryCancellation},
    error::LibraryError,
    models::{
        MetadataAttribute, RatingOptions, RatingSort, ScrapedImage, ScrapedItem, SearchQuery,
        TorrentQuery,
    },
    services::SearchService,
};
use rusqlite::Connection;

#[path = "support/search_fixture.rs"]
mod search_fixture;

fn save_page(db: &Database, name: &str, images: usize, torrent: bool) -> i64 {
    let attributes = if torrent {
        vec![MetadataAttribute {
            kind: "magnet".into(),
            label: "Magnet".into(),
            value: "magnet:?xt=urn:btih:0123456789012345678901234567890123456789".into(),
            source_url: None,
            is_female: None,
        }]
    } else {
        Vec::new()
    };
    db.upsert_scraped_item(&ScrapedItem {
        site_key: "example".into(),
        page_url: format!("https://example.test/library/{name}/"),
        title: name.into(),
        raw_html: String::new(),
        images: (0..images)
            .map(|index| ScrapedImage {
                source_url: format!("https://example.test/library/{name}/{index}.jpg"),
                preview_url: None,
                alt_text: None,
                width: None,
                height: None,
                sort_order: index as i64,
                local_file_path: None,
            })
            .collect(),
        attributes,
    })
    .unwrap()
    .page_id
}

#[test]
fn legacy_image_search_caps_results_and_public_cursor_reaches_every_image() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::new(root.path().join("library.sqlite3"));
    db.initialize().unwrap();
    let service = SearchService::new(db.clone());
    let original = save_page(&db, "Rated gallery", 250, false);
    let tied = save_page(&db, "Other rated gallery", 249, false);
    let unrated = save_page(&db, "Unrated gallery", 2, false);
    service.set_page_rating(original, Some(5)).unwrap();
    service.set_page_rating(tied, Some(5)).unwrap();

    for sort in [RatingSort::Newest, RatingSort::Highest, RatingSort::Lowest] {
        let query = SearchQuery {
            rating: RatingOptions {
                sort,
                minimum: None,
            },
            ..Default::default()
        };
        let first = service.search_images_page(&query, None, 1000).unwrap();
        let cursor = first.next_cursor.as_ref().unwrap();
        let rest = service
            .search_images_page(&query, Some(cursor), 1000)
            .unwrap();
        let legacy = service.search_images(&query).unwrap();
        let legacy_db = db.search_images(&query).unwrap();
        assert_eq!((first.items.len(), rest.items.len()), (500, 1));
        assert!(rest.next_cursor.is_none());
        assert_eq!(
            legacy
                .into_iter()
                .map(|image| image.image_id)
                .collect::<Vec<_>>(),
            first
                .items
                .iter()
                .map(|image| image.image_id)
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            legacy_db
                .into_iter()
                .map(|image| image.image_id)
                .collect::<Vec<_>>(),
            first
                .items
                .iter()
                .map(|image| image.image_id)
                .collect::<Vec<_>>(),
        );
        if sort != RatingSort::Newest {
            assert_eq!(cursor.page_rating, None);
            assert_eq!(cursor.page_id, unrated);
            assert_eq!(rest.items[0].page_id(), unrated);
        }
        let stable_ids = first
            .items
            .iter()
            .chain(&rest.items)
            .map(|image| image.image_id)
            .collect::<Vec<_>>();
        assert_eq!(
            stable_ids.iter().copied().collect::<HashSet<_>>().len(),
            501
        );

        let first_tie = service.search_images_page(&query, None, 200).unwrap();
        let after_tie = service
            .search_images_page(&query, first_tie.next_cursor.as_ref(), 500)
            .unwrap();
        let ids = first_tie
            .items
            .into_iter()
            .chain(after_tie.items)
            .map(|image| image.image_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, stable_ids);
        let minimum = service.search_images_page(&query, None, 0).unwrap();
        assert_eq!(minimum.items.len(), 1);
        assert_eq!(minimum.items[0].image_id, stable_ids[0]);
    }
}

#[test]
fn public_torrent_search_matches_the_catalog_and_checks_files_only_with_storage() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("library.sqlite3");
    let media = root.path().join("media");
    let db = Database::new(&path);
    let records = search_fixture::seed_library(&db, &path, &media, 42, 83, 2).unwrap();
    let search = SearchService::new(db.clone());
    for (offset, page_size) in [(0, 40), (40, 40), (80, 3)] {
        let query = TorrentQuery {
            offset,
            rating: RatingOptions {
                sort: RatingSort::Highest,
                minimum: None,
            },
            ..Default::default()
        };
        let (expected_ids, total) = search_fixture::reference_ids(&records, &query, true);
        let page = search
            .search_torrent_summaries(&query, Some(&media), None)
            .unwrap();
        let catalog = db.search_torrents(&query).unwrap();
        assert_eq!((page.total, page.cards.len()), (83, page_size));
        assert_eq!(page.total, total);
        assert_eq!(page.total, catalog.total);
        assert_eq!(
            page.cards
                .iter()
                .map(|card| card.page_id)
                .collect::<Vec<_>>(),
            expected_ids
        );
        for (summary, card) in page.cards.iter().zip(catalog.cards) {
            assert_eq!(
                (summary.page_id, summary.rating, summary.is_downloaded),
                (card.page_id, card.rating, card.is_downloaded)
            );
        }
    }
    let filtered = TorrentQuery {
        actors: vec!["Mira Vale".into()],
        not_downloaded_only: true,
        rating: RatingOptions {
            sort: RatingSort::Lowest,
            minimum: Some(3),
        },
        ..Default::default()
    };
    let (expected_ids, total) = search_fixture::reference_ids(&records, &filtered, false);
    let page = search
        .search_torrent_summaries(&filtered, None, None)
        .unwrap();
    assert_eq!(page.total, total);
    assert_eq!(
        page.cards
            .into_iter()
            .map(|card| card.page_id)
            .collect::<Vec<_>>(),
        expected_ids
    );

    let missing = TorrentQuery {
        missing_torrent: true,
        ..Default::default()
    };
    // Both an absent file and a zero-byte local file are unusable.
    assert!(!media.join("11.torrent").exists());
    std::fs::write(media.join("22.torrent"), b"").unwrap();
    for (storage, check_files) in [(None, false), (Some(media.as_path()), true)] {
        let (expected_ids, total) = search_fixture::reference_ids(&records, &missing, check_files);
        let page = search
            .search_torrent_summaries(&missing, storage, None)
            .unwrap();
        let ids = page
            .cards
            .into_iter()
            .map(|card| card.page_id)
            .collect::<Vec<_>>();
        assert_eq!(page.total, total);
        assert_eq!(ids, expected_ids);
        assert_eq!(ids.contains(&records[11].id), check_files);
        assert_eq!(ids.contains(&records[22].id), check_files);
    }
    assert!(matches!(
        search.search_torrent_summaries(&missing, Some(&media.join("absent")), None),
        Err(LibraryError::StorageUnavailable),
    ));

    let cancellation = QueryCancellation::default();
    cancellation.cancel();
    assert!(matches!(
        search.search_torrent_summaries(&missing, Some(&media), Some(&cancellation)),
        Err(LibraryError::Cancelled),
    ));
    let retry = QueryCancellation::default();
    let page = search
        .search_torrent_summaries(&missing, Some(&media), Some(&retry))
        .unwrap();
    assert_eq!(
        page.total,
        search_fixture::reference_ids(&records, &missing, true).1
    );
}

#[test]
fn explicit_edits_are_idempotent_and_invalid_targets_and_queries_have_types() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("library.sqlite3");
    let db = Database::new(&path);
    db.initialize().unwrap();
    let search = SearchService::new(db.clone());
    let page = save_page(&db, "Torrent", 1, true);
    let gallery = save_page(&db, "Gallery", 1, false);
    for value in [Some(1), Some(5), None] {
        for _ in 0..2 {
            search.set_page_rating(page, value).unwrap();
            assert_eq!(db.torrent_card(page).unwrap().rating, value);
        }
    }
    for value in [true, false] {
        for _ in 0..2 {
            search.set_torrent_downloaded(page, value).unwrap();
            assert_eq!(db.torrent_card(page).unwrap().is_downloaded, value);
        }
    }
    search.set_torrent_downloaded(page, true).unwrap();
    search.set_page_rating(gallery, Some(5)).unwrap();
    let reopened = Database::new(path);
    assert!(reopened.torrent_card(page).unwrap().is_downloaded);
    assert_eq!(reopened.torrent_card(page).unwrap().rating, None);
    let image = reopened
        .search_images(&SearchQuery::default())
        .unwrap()
        .into_iter()
        .find(|image| image.page_id() == gallery)
        .unwrap();
    assert_eq!(image.page.rating, Some(5));

    for invalid in [0, 6] {
        assert!(matches!(
            search.set_page_rating(page, Some(invalid)),
            Err(LibraryError::InvalidRating)
        ));
        let query = TorrentQuery {
            rating: RatingOptions {
                minimum: Some(invalid),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            search.search_torrent_summaries(&query, None, None),
            Err(LibraryError::InvalidMinimumRating)
        ));
    }
    assert!(matches!(
        search.set_page_rating(i64::MAX, None),
        Err(LibraryError::PageNotFound)
    ));
    for id in [gallery, i64::MAX] {
        assert!(matches!(
            search.set_torrent_downloaded(id, true),
            Err(LibraryError::TorrentNotFound)
        ));
    }
    let query = TorrentQuery {
        year: "2025–2013".into(),
        ..Default::default()
    };
    assert!(matches!(
        search.search_torrent_summaries(&query, None, None),
        Err(LibraryError::InvalidYear(_))
    ));
    if let Ok(offset) = usize::try_from(i64::MAX as u64 + 1) {
        let query = TorrentQuery {
            offset,
            ..Default::default()
        };
        assert!(matches!(
            search.search_torrent_summaries(&query, None, None),
            Err(LibraryError::InvalidOffset)
        ));
    }
}

#[test]
fn busy_and_persistence_errors_preserve_causes_and_leave_explicit_values_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("library.sqlite3");
    let db = Database::new(&path);
    db.initialize().unwrap();
    let page = save_page(&db, "Torrent", 0, true);
    let search = SearchService::new(db.clone());
    search.set_page_rating(page, Some(1)).unwrap();
    let connection = Connection::open(path).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    let busy = search.set_page_rating(page, Some(5)).unwrap_err();
    connection.execute_batch("ROLLBACK").unwrap();
    assert!(matches!(busy, LibraryError::Busy { .. }));
    assert!(busy.source().is_some());
    assert_eq!(db.torrent_card(page).unwrap().rating, Some(1));

    connection
        .execute_batch(
            "CREATE TRIGGER reject_test_rating BEFORE UPDATE OF user_rating ON source_pages
         BEGIN SELECT RAISE(ABORT, 'fixture diagnostic'); END;
         CREATE TRIGGER reject_test_mark BEFORE UPDATE OF is_downloaded ON torrent_cards
         BEGIN SELECT RAISE(ABORT, 'fixture diagnostic'); END;",
        )
        .unwrap();
    for error in [
        search.set_page_rating(page, Some(5)).unwrap_err(),
        search.set_torrent_downloaded(page, true).unwrap_err(),
    ] {
        assert!(matches!(error, LibraryError::Persistence { .. }));
        assert!(error
            .source()
            .unwrap()
            .to_string()
            .contains("fixture diagnostic"));
        assert!(!error.to_string().contains("fixture diagnostic"));
    }
    let card = db.torrent_card(page).unwrap();
    assert_eq!((card.rating, card.is_downloaded), (Some(1), false));
    connection
        .execute_batch("DROP TRIGGER reject_test_rating; DROP TRIGGER reject_test_mark;")
        .unwrap();
    search.set_page_rating(page, Some(5)).unwrap();
    search.set_torrent_downloaded(page, true).unwrap();
    let card = db.torrent_card(page).unwrap();
    assert_eq!((card.rating, card.is_downloaded), (Some(5), true));
}
