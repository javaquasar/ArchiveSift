use archive_sift::{
    db::{Database, QueryCancellation},
    models::{
        MetadataAttribute, RatingOptions, RatingSort, ScrapedImage, ScrapedItem, SearchQuery,
        TorrentQuery,
    },
    services::SearchService,
};
use rusqlite::{params, Connection};

#[path = "support/search_fixture.rs"]
mod search_fixture;

fn attribute(kind: &str, value: &str) -> MetadataAttribute {
    MetadataAttribute {
        kind: kind.into(),
        label: kind.into(),
        value: value.into(),
        source_url: None,
        is_female: None,
    }
}

fn page(number: usize, images: usize, title: &str) -> ScrapedItem {
    ScrapedItem {
        site_key: format!("example-{}", number % 2),
        page_url: format!("https://example.test/topic?id={number}"),
        title: title.into(),
        raw_html: String::new(),
        images: (0..images)
            .map(|index| ScrapedImage {
                source_url: format!("https://example.test/{number}/{index}.jpg"),
                preview_url: None,
                alt_text: None,
                width: None,
                height: None,
                sort_order: index as i64,
                local_file_path: None,
            })
            .collect(),
        attributes: vec![
            attribute("tag", "Selected"),
            attribute("director", "Example Creator"),
            attribute("content_title", &format!("Movie {number}")),
            attribute("description", &"Full description ".repeat(2000)),
            attribute(
                "magnet",
                "magnet:?xt=urn:btih:0123456789012345678901234567890123456789",
            ),
        ],
    }
}

fn ids(db: &Database, query: &SearchQuery, size: usize) -> Vec<(i64, i64)> {
    let mut cursor = None;
    let mut all = Vec::new();
    loop {
        let page = db
            .search_images_page_lightweight(
                query,
                cursor.as_ref(),
                size,
                &QueryCancellation::default(),
            )
            .unwrap();
        all.extend(
            page.items
                .iter()
                .map(|image| (image.page_id(), image.image_id)),
        );
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    all
}

#[test]
fn adaptive_fts_matches_the_previous_query_for_empty_rare_and_common_terms() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("library.sqlite3");
    let db = Database::new(&path);
    db.initialize().unwrap();
    let first = page(1, 3, "Common needle 50% \"quote\" кино");
    let saved = db.upsert_scraped_item(&first).unwrap();
    db.upsert_scraped_item(&page(2, 160, "Common title"))
        .unwrap();
    let mut shared = page(3, 1, "Other heading");
    shared.images[0].source_url = first.images[0].source_url.clone();
    db.upsert_scraped_item(&shared).unwrap();
    SearchService::new(db.clone())
        .add_tags_to_images(
            &[saved.image_ids_by_url[&first.images[0].source_url]],
            &["Needle".into()],
        )
        .unwrap();
    let connection = Connection::open(&path).unwrap();
    for text in [
        "absent-token",
        "needle",
        "common",
        "50%",
        "\"quote\"",
        "кино",
    ] {
        let literal = format!("\"{}\"", text.replace('"', "\"\""));
        let mut statement = connection.prepare("SELECT sp.id,i.id FROM images i JOIN page_images pi ON pi.image_id=i.id JOIN source_pages sp ON sp.id=pi.page_id
            WHERE (sp.id IN (SELECT rowid FROM page_search_fts WHERE page_search_fts MATCH ?1)
               OR i.id IN (SELECT rowid FROM image_search_fts WHERE image_search_fts MATCH ?1))
            ORDER BY sp.scraped_at DESC,sp.id DESC,pi.sort_order ASC,i.id ASC").unwrap();
        let expected = statement
            .query_map([literal], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<(i64, i64)>>>()
            .unwrap();
        for size in [1, 17, 120] {
            assert_eq!(
                ids(
                    &db,
                    &SearchQuery {
                        text: text.into(),
                        ..Default::default()
                    },
                    size
                ),
                expected,
                "{text}, page size {size}"
            );
        }
    }
    let all = ids(
        &db,
        &SearchQuery {
            text: "needle".into(),
            ..Default::default()
        },
        17,
    );
    let filtered = ids(
        &db,
        &SearchQuery {
            text: "needle".into(),
            site_key: Some("example-1".into()),
            tags: vec!["Selected".into()],
            creators: vec!["Example Creator".into()],
            page_id: Some(saved.page_id),
            ..Default::default()
        },
        1,
    );
    assert_eq!(
        filtered,
        all.into_iter()
            .filter(|(page, _)| *page == saved.page_id)
            .collect::<Vec<_>>()
    );
    assert!(ids(
        &db,
        &SearchQuery {
            text: "needle".into(),
            favorites_only: true,
            ..Default::default()
        },
        17
    )
    .is_empty());
    assert!(!ids(
        &db,
        &SearchQuery {
            text: "co".into(),
            ..Default::default()
        },
        17
    )
    .is_empty());
    let cancellation = QueryCancellation::default();
    cancellation.cancel();
    assert!(db
        .search_images_page_lightweight(
            &SearchQuery {
                text: "absent-token".into(),
                ..Default::default()
            },
            None,
            120,
            &cancellation
        )
        .is_err());
    assert!(db
        .search_images_by_ids_cancellable(
            &[saved.image_ids_by_url[&first.images[0].source_url]],
            &cancellation
        )
        .is_err());
}

#[test]
fn image_search_and_suggestions_treat_short_terms_as_literals() {
    for (term, literal, near) in [
        ("%", "%", "x"),
        ("_", "_", "x"),
        ("A_", "a_", "ab"),
        ("!_", "!_", "!b"),
        ("\\", "\\", "/"),
        ("\"", "\"", "'"),
        ("夜景", "夜景", "夜明"),
        ("AbC", "abc", "abx"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("library.sqlite3"));
        db.initialize().unwrap();
        let search = SearchService::new(db.clone());
        let mut expected = Vec::new();
        let prefix = format!("{literal} prefix");
        let page_tag = format!("00 {literal} page");
        let image_tag = format!("10 {literal} image");
        let near_tag = format!("00 {near} page");
        for (number, title, tag, image_tag, matches) in [
            (1, format!("Title {literal}"), Some(&prefix), None, true),
            (2, format!("Title {near}"), None, None, false),
            (3, "Page metadata".into(), Some(&page_tag), None, true),
            (4, "Page metadata".into(), Some(&near_tag), None, false),
            (
                5,
                "Image metadata".into(),
                None,
                Some(image_tag.clone()),
                true,
            ),
            (
                6,
                "Image metadata".into(),
                None,
                Some(format!("10 {near} image")),
                false,
            ),
        ] {
            let mut item = page(number, 1, &title);
            item.attributes.clear();
            if let Some(tag) = tag {
                item.attributes.push(attribute("tag", tag));
            }
            let saved = db.upsert_scraped_item(&item).unwrap();
            let image_id = saved.image_ids_by_url[&item.images[0].source_url];
            if let Some(tag) = image_tag {
                search
                    .add_tags_to_images(&[image_id], &[tag.clone(), tag])
                    .unwrap();
            }
            if matches {
                expected.push((saved.page_id, image_id));
            }
        }

        // The title case deliberately has both kinds of match. Check the
        // title alone so an attribute match cannot hide a title regression.
        let mut title_only = page(7, 1, &format!("Title {literal} only"));
        title_only.attributes.clear();
        let saved = db.upsert_scraped_item(&title_only).unwrap();
        expected.push((
            saved.page_id,
            saved.image_ids_by_url[&title_only.images[0].source_url],
        ));
        expected.reverse();

        let query = SearchQuery {
            text: term.into(),
            ..Default::default()
        };
        assert_eq!(ids(&db, &query, 1), expected, "image query {term:?}");
        assert_eq!(
            db.suggest_attribute_values("tag", term, 10).unwrap(),
            [prefix.clone(), page_tag.clone(), image_tag],
            "suggestion query {term:?}"
        );
        assert_eq!(
            db.suggest_attribute_values("tag", term, 2).unwrap(),
            [prefix, page_tag]
        );
    }
}

#[test]
fn torrent_selection_matches_generated_records_across_filters_and_page_boundaries() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("library.sqlite3");
    let storage = root.path().join("files");
    let db = Database::new(&path);
    let records = search_fixture::seed_library(&db, &path, &storage, 42, 83, 2).unwrap();
    let first = db.torrent_card(records[0].id).unwrap();
    let second = db.torrent_card(records[1].id).unwrap();
    assert_eq!(first.images[0].image_id, second.images[0].image_id);
    assert!(db.torrent_card(records[2].id).unwrap().images.is_empty());
    let plain = search_fixture::reference_ids(&records, &TorrentQuery::default(), false);
    let next = search_fixture::reference_ids(
        &records,
        &TorrentQuery {
            offset: 40,
            ..Default::default()
        },
        false,
    );
    let scrape_minute = |id| records.iter().find(|row| row.id == id).unwrap().minute;
    assert_eq!(scrape_minute(plain.0[39]), scrape_minute(next.0[0]));
    assert!(plain.0[39] > next.0[0]);

    let assert_pages = |base: &TorrentQuery| {
        for offset in [0, 40, 80, 83, 120] {
            let query = TorrentQuery {
                offset,
                ..base.clone()
            };
            let (expected_ids, expected_total) =
                search_fixture::reference_ids(&records, &query, false);
            let summaries = db.search_torrent_summaries(&query).unwrap();
            let cards = db.search_torrents(&query).unwrap();
            assert_eq!(summaries.total, expected_total, "{query:?}");
            assert_eq!(cards.total, expected_total, "{query:?}");
            assert_eq!(
                summaries
                    .cards
                    .iter()
                    .map(|card| card.page_id)
                    .collect::<Vec<_>>(),
                expected_ids,
                "{query:?}"
            );
            assert_eq!(
                cards
                    .cards
                    .iter()
                    .map(|card| card.page_id)
                    .collect::<Vec<_>>(),
                expected_ids,
                "{query:?}"
            );
        }
    };
    for sort in [RatingSort::Newest, RatingSort::Highest, RatingSort::Lowest] {
        for minimum in [None, Some(1), Some(4), Some(5)] {
            assert_pages(&TorrentQuery {
                rating: RatingOptions { sort, minimum },
                ..Default::default()
            });
            assert_pages(&TorrentQuery {
                text: "common-catalog".into(),
                rating: RatingOptions { sort, minimum },
                ..Default::default()
            });
        }
    }

    let queries = [
        TorrentQuery {
            text: "selective-nebula".into(),
            ..Default::default()
        },
        TorrentQuery {
            text: "COMMON-CATALOG".into(),
            ..Default::default()
        },
        TorrentQuery {
            text: "\"quoted phrase\"".into(),
            ..Default::default()
        },
        TorrentQuery {
            text: "夜景".into(),
            ..Default::default()
        },
        TorrentQuery {
            text: "split across".into(),
            ..Default::default()
        },
        TorrentQuery {
            text: "absent-token".into(),
            ..Default::default()
        },
        TorrentQuery {
            title: "Catalog title".into(),
            ..Default::default()
        },
        TorrentQuery {
            title: "common-catalog".into(),
            ..Default::default()
        },
        TorrentQuery {
            actors: vec!["ÉLODIE".into(), " VALE ".into(), "vale".into()],
            ..Default::default()
        },
        TorrentQuery {
            actors: vec!["ada".into(), "élodie".into()],
            ..Default::default()
        },
        TorrentQuery {
            year: "2020–2024".into(),
            ..Default::default()
        },
        TorrentQuery {
            studio: " second STUDIO ".into(),
            ..Default::default()
        },
        TorrentQuery {
            genres: vec!["DOCUMENTARY".into()],
            ..Default::default()
        },
        TorrentQuery {
            genres: vec!["TRAVEL".into()],
            ..Default::default()
        },
        TorrentQuery {
            text: "common-catalog".into(),
            site_key: "example-0".into(),
            studio: "Example Studio".into(),
            actors: vec!["mira".into()],
            tags: vec!["Documentary".into()],
            categories: vec!["Short".into()],
            year: "2010-2025".into(),
            missing_torrent: true,
            not_downloaded_only: true,
            rating: RatingOptions {
                sort: RatingSort::Highest,
                minimum: Some(1),
            },
            ..Default::default()
        },
    ];
    for query in &queries {
        assert_pages(query);
    }
    // Keep the focused cases meaningful if someone changes the seed data.
    for query in [3, 4, 8, 10, 11, 12, 13, 14].map(|index| &queries[index]) {
        let (_, total) = search_fixture::reference_ids(&records, query, false);
        assert!((1..83).contains(&total), "{query:?} matched {total}");
    }
}

#[test]
fn torrent_search_uses_effective_metadata_when_fts_rows_are_missing() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("library.sqlite3");
    let db = Database::new(&path);
    db.initialize().unwrap();
    let mut matching = page(1, 0, "Example heading");
    matching.attributes.extend([
        attribute("actor", "Élodie Gram"),
        attribute(
            "description",
            "A literal \"quoted phrase\" followed by 夜景.",
        ),
    ]);
    let id = db.upsert_scraped_item(&matching).unwrap().page_id;
    let mut near_match = page(2, 0, "Different heading");
    near_match.attributes.extend([
        attribute("actor", "Élodie Gram"),
        attribute("tag", "\"quoted"),
        attribute("category", "phrase\""),
    ]);
    db.upsert_scraped_item(&near_match).unwrap();
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("DELETE FROM page_search_fts; DELETE FROM attribute_search_fts;")
        .unwrap();

    for text in ["\"quoted phrase\"", "夜景"] {
        let query = TorrentQuery {
            text: text.into(),
            actors: vec!["ÉLODIE".into(), "gram".into()],
            ..Default::default()
        };
        let result = db.search_torrent_summaries(&query).unwrap();
        assert_eq!(result.total, 1, "{query:?}");
        assert_eq!(result.cards[0].page_id, id);
    }
}

#[test]
fn lightweight_torrent_pages_and_batched_cards_preserve_filters_order_and_details() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::new(root.path().join("library.sqlite3"));
    db.initialize().unwrap();
    for number in 0..43 {
        db.upsert_scraped_item(&page(number, number % 3, "Complete heading"))
            .unwrap();
    }
    for query in [
        TorrentQuery::default(),
        TorrentQuery {
            offset: 40,
            ..Default::default()
        },
        TorrentQuery {
            site_key: "example-1".into(),
            creators: vec!["Example Creator".into()],
            tags: vec!["Selected".into()],
            ..Default::default()
        },
        TorrentQuery {
            text: "absent-token".into(),
            ..Default::default()
        },
    ] {
        let summaries = db.search_torrent_summaries(&query).unwrap();
        let full = db.search_torrents(&query).unwrap();
        assert_eq!(summaries.total, full.total);
        assert_eq!(summaries.cards.len(), full.cards.len());
        for (summary, card) in summaries.cards.iter().zip(&full.cards) {
            let individual = db.torrent_card(card.page_id).unwrap();
            assert_eq!(summary.page_id, card.page_id);
            assert_eq!(summary.content_title, individual.content_title());
            assert_eq!(summary.image_count, individual.images.len());
            assert_eq!(summary.attachment_count, individual.attachments.len());
            assert_eq!(card.values("description"), individual.values("description"));
            assert_eq!(
                card.images.iter().map(|i| i.image_id).collect::<Vec<_>>(),
                individual
                    .images
                    .iter()
                    .map(|i| i.image_id)
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                card.attachments
                    .iter()
                    .map(|a| &a.filename)
                    .collect::<Vec<_>>(),
                individual
                    .attachments
                    .iter()
                    .map(|a| &a.filename)
                    .collect::<Vec<_>>()
            );
        }
    }
    let connection = Connection::open(root.path().join("library.sqlite3")).unwrap();
    let id = db
        .search_torrent_summaries(&TorrentQuery::default())
        .unwrap()
        .cards[0]
        .page_id;
    connection.execute("INSERT INTO page_attachments(page_id,source_url,filename,local_file_path) VALUES(?1,'https://example.test/file','Example.torrent','files/Example.torrent')",params![id]).unwrap();
    assert_eq!(
        db.search_torrent_summaries(&TorrentQuery::default())
            .unwrap()
            .cards[0]
            .attachment_count,
        1
    );
    assert_eq!(
        db.search_torrents(&TorrentQuery::default()).unwrap().cards[0].attachments[0].filename,
        "Example.torrent"
    );
}
