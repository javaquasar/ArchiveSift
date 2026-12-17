use std::process::{Child, Command, Stdio};

use super::*;

const DISCOVERY_LIBRARY: &str = "ARCHIVESIFT_TEST_TORRENT_DISCOVERY_LIBRARY";
const PROCESS_TEST: &str = "torrent_discovery_migration_skips_reopen_and_repairs_a_missing_table";

fn migration_recorded(connection: &Connection) -> bool {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM app_schema_migrations WHERE migration_key=?1)",
            [TORRENT_DISCOVERY_MIGRATION],
            |row| row.get(0),
        )
        .unwrap()
}

fn discovery_runs(connection: &Connection) -> usize {
    connection
        .query_row("SELECT COUNT(*) FROM test_discovery_runs", [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn card_ids(db: &Database) -> Vec<i64> {
    let mut ids: Vec<_> = db
        .search_torrent_summaries(&TorrentQuery::default())
        .unwrap()
        .cards
        .into_iter()
        .map(|card| card.page_id)
        .collect();
    ids.sort_unstable();
    ids
}

fn legacy_library() -> (tempfile::TempDir, Database, Connection) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("library.sqlite3");
    let db = Database::new(&path);
    db.initialize().unwrap();
    let connection = Connection::open(&path).unwrap();
    assert!(migration_recorded(&connection));
    assert!(card_ids(&db).is_empty());
    connection
        .execute(
            "DELETE FROM app_schema_migrations WHERE migration_key=?1",
            [TORRENT_DISCOVERY_MIGRATION],
        )
        .unwrap();
    connection
        .execute_batch(
            r#"
            INSERT INTO source_pages(id,site_key,page_url,title,raw_html,user_rating) VALUES
                (1,'example','https://example.test/1','Saved attachment','',NULL),
                (2,'example','https://example.test/2','Magnet page','',NULL),
                (3,'example','https://example.test/3','Unavailable release','',NULL),
                (4,'example','https://example.test/4','Edited release','',5),
                (5,'example','https://example.test/5','Ordinary gallery','',NULL),
                (6,'example','https://example.test/6','Attachment metadata','',NULL);
            INSERT INTO page_attachments(page_id,source_url,filename,local_file_path) VALUES
                (1,'https://example.test/a','first.torrent','old/first.torrent'),
                (4,'https://example.test/b','edited.torrent','kept/edited.torrent');
            INSERT INTO attributes(id,kind,label,value,normalized_value) VALUES
                (1,'studio','Studio','Legacy studio','legacy studio'),
                (2,'magnet','Magnet','magnet:?xt=urn:btih:example','magnet:?xt=urn:btih:example'),
                (3,'notice','Torrent unavailable','unavailable','unavailable'),
                (4,'attachment','release.torrent','https://example.test/c','https://example.test/c');
            INSERT INTO page_attributes(page_id,attribute_id) VALUES
                (1,1),(2,2),(3,1),(3,3),(4,1),(6,4);
            INSERT INTO images(id,source_url) VALUES(1,'https://example.test/cover.jpg');
            INSERT INTO page_images(page_id,image_id,local_file_path) VALUES(4,1,'kept/cover.jpg');
            INSERT INTO torrent_cards(page_id,primary_studio,directory,folder_name,primary_image_id,is_downloaded,revision)
                VALUES(4,'Selected studio','selected/release','Selected folder',1,1,7);
            INSERT INTO page_attribute_overrides(page_id,kind,normalized_value,value)
                VALUES(3,'tag','manual discovery tag','Manual discovery tag');
            CREATE TABLE test_discovery_runs (id INTEGER PRIMARY KEY);
            CREATE TRIGGER count_discovery_completion BEFORE INSERT ON app_schema_migrations
                WHEN NEW.migration_key='torrent-discovery-v2'
                BEGIN INSERT INTO test_discovery_runs(id) VALUES(NULL); END;
            "#,
        )
        .unwrap();
    (root, db, connection)
}

fn spawn_initializer(path: &Path) -> Child {
    let module = module_path!().split_once("::").unwrap().1;
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{PROCESS_TEST}")])
        .env(DISCOVERY_LIBRARY, path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn assert_initialized(child: Child) {
    let result = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&result.stderr),
    );
}

#[test]
fn torrent_discovery_migration_skips_reopen_and_repairs_a_missing_table() {
    if let Some(path) = std::env::var_os(DISCOVERY_LIBRARY) {
        Database::new(PathBuf::from(path)).initialize().unwrap();
        return;
    }

    let (root, db, connection) = legacy_library();
    let path = root.path().join("library.sqlite3");
    assert_eq!(card_ids(&db), [4]);
    assert_initialized(spawn_initializer(&path));
    assert!(migration_recorded(&connection));
    assert_eq!(discovery_runs(&connection), 1);
    assert_eq!(card_ids(&db), [1, 2, 3, 4, 6]);
    let attachment = db.torrent_card(1).unwrap();
    assert_eq!(attachment.primary_studio, "Legacy studio");
    assert_eq!(attachment.directory, None);
    assert_eq!(
        attachment.attachments[0].local_file_path,
        "old/first.torrent"
    );
    let unavailable = db.torrent_card(3).unwrap();
    assert!(unavailable.directory.is_some());
    assert_eq!(unavailable.values("tag"), ["Manual discovery tag"]);
    let edited = db.torrent_card(4).unwrap();
    assert_eq!(edited.primary_studio, "Selected studio");
    assert_eq!(edited.directory.as_deref(), Some("selected/release"));
    assert_eq!(edited.folder_name.as_deref(), Some("Selected folder"));
    assert_eq!(edited.revision, 7);
    assert_eq!(edited.rating, Some(5));
    assert!(edited.is_downloaded);
    assert_eq!(edited.primary_image_id, Some(1));
    assert_eq!(edited.attachments[0].local_file_path, "kept/edited.torrent");
    assert_eq!(
        edited.images[0].local_file_path.as_deref(),
        Some("kept/cover.jpg")
    );

    // Direct fixture writes deliberately bypass the application save paths.
    // A repeat historical scan would try to insert this page and fail.
    connection.execute_batch(
        "INSERT INTO source_pages(id,site_key,page_url,title,raw_html) VALUES(7,'example','https://example.test/7','Scan probe','');
         INSERT INTO page_attributes(page_id,attribute_id) VALUES(7,3);
         CREATE TRIGGER reject_repeat_discovery BEFORE INSERT ON torrent_cards
             WHEN NEW.page_id=7 BEGIN SELECT RAISE(ABORT,'unexpected legacy scan'); END;",
    ).unwrap();
    assert_initialized(spawn_initializer(&path));
    assert_eq!(discovery_runs(&connection), 1);
    assert_eq!(card_ids(&db), [1, 2, 3, 4, 6]);

    connection.execute("DROP TABLE torrent_cards", []).unwrap();
    assert!(migration_recorded(&connection));
    assert_initialized(spawn_initializer(&path));
    assert_eq!(discovery_runs(&connection), 2);
    assert_eq!(card_ids(&db), [1, 2, 3, 4, 6, 7]);
    let rebuilt = db.torrent_card(4).unwrap();
    assert_eq!(rebuilt.rating, Some(5));
    assert_eq!(
        rebuilt.attachments[0].local_file_path,
        "kept/edited.torrent"
    );
    assert_eq!(
        db.torrent_card(3).unwrap().values("tag"),
        ["Manual discovery tag"]
    );
    assert_initialized(spawn_initializer(&path));
    assert_eq!(discovery_runs(&connection), 2);
}

#[test]
fn torrent_discovery_migration_rolls_back_before_the_completion_marker() {
    let (_root, db, mut connection) = legacy_library();
    let fail_completion =
        "CREATE TRIGGER fail_discovery_completion BEFORE INSERT ON app_schema_migrations
                WHEN NEW.migration_key='torrent-discovery-v2'
                BEGIN
                    SELECT CASE WHEN (SELECT COUNT(*) FROM torrent_cards)<>5
                        THEN RAISE(ABORT,'backfill did not reach the marker') END;
                    SELECT RAISE(ABORT,'injected failure after backfill');
                END;";
    connection
        .execute_batch("ALTER TABLE page_attachments DROP COLUMN torrent_file_names")
        .unwrap();
    connection.execute_batch(fail_completion).unwrap();
    let has_file_names_column = |connection: &Connection| {
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('page_attachments') WHERE name='torrent_file_names')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    };
    let tag_count = |connection: &Connection| {
        connection
            .query_row(
                "SELECT COUNT(*) FROM attributes WHERE normalized_value='manual discovery tag'",
                [],
                |row| row.get::<_, usize>(0),
            )
            .unwrap()
    };
    let error = initialize(&mut connection).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected failure after backfill"),
        "{error}"
    );
    assert!(!migration_recorded(&connection));
    assert_eq!(discovery_runs(&connection), 0);
    assert_eq!(card_ids(&db), [4]);
    assert_eq!(tag_count(&connection), 0);
    assert!(!has_file_names_column(&connection));

    connection
        .execute("DROP TRIGGER fail_discovery_completion", [])
        .unwrap();
    initialize(&mut connection).unwrap();
    assert!(migration_recorded(&connection));
    assert_eq!(discovery_runs(&connection), 1);
    assert_eq!(card_ids(&db), [1, 2, 3, 4, 6]);
    assert!(has_file_names_column(&connection));
    assert_eq!(tag_count(&connection), 1);

    connection.execute("DROP TABLE torrent_cards", []).unwrap();
    connection.execute_batch(fail_completion).unwrap();
    let error = initialize(&mut connection).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected failure after backfill"),
        "{error}"
    );
    assert!(migration_recorded(&connection));
    assert_eq!(discovery_runs(&connection), 1);
    let cards_exist: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='torrent_cards' AND type='table')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!cards_exist);

    connection
        .execute("DROP TRIGGER fail_discovery_completion", [])
        .unwrap();
    initialize(&mut connection).unwrap();
    assert_eq!(discovery_runs(&connection), 2);
    assert_eq!(card_ids(&db), [1, 2, 3, 4, 6]);
}

#[test]
fn torrent_discovery_concurrent_initialization_records_one_scan() {
    let (root, db, connection) = legacy_library();
    let path = root.path().join("library.sqlite3");
    let first = spawn_initializer(&path);
    let second = spawn_initializer(&path);
    assert_initialized(first);
    assert_initialized(second);
    assert!(migration_recorded(&connection));
    assert_eq!(discovery_runs(&connection), 1);
    assert_eq!(card_ids(&db), [1, 2, 3, 4, 6]);
}

#[test]
fn torrent_discovery_registers_new_cards_on_each_save_path() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("library.sqlite3");
    let db = Database::new(&path);
    db.initialize().unwrap();
    let connection = Connection::open(&path).unwrap();
    assert!(migration_recorded(&connection));
    let page = |number, kind: Option<&str>| ScrapedItem {
        site_key: "example".into(),
        page_url: format!("https://example.test/new/{number}"),
        title: format!("New release {number}"),
        raw_html: String::new(),
        images: vec![],
        attributes: kind
            .into_iter()
            .map(|kind| MetadataAttribute {
                kind: kind.into(),
                label: if kind == "notice" {
                    TORRENT_UNAVAILABLE_NOTICE
                } else {
                    kind
                }
                .into(),
                value: format!("fixture-{number}"),
                source_url: None,
                is_female: None,
            })
            .collect(),
    };
    for (number, kind) in ["attachment", "magnet", "notice"].into_iter().enumerate() {
        let id = db
            .upsert_scraped_item(&page(number, Some(kind)))
            .unwrap()
            .page_id;
        assert!(db.is_torrent_page(id).unwrap());
    }

    let attachment = db.upsert_scraped_item(&page(3, None)).unwrap().page_id;
    assert!(!db.is_torrent_page(attachment).unwrap());
    // A failed card insertion also rolls back the attachment row.
    connection
        .execute_batch(
            "CREATE TRIGGER reject_attachment_card BEFORE INSERT ON torrent_cards
             BEGIN SELECT RAISE(ABORT,'injected attachment failure'); END;",
        )
        .unwrap();
    assert!(db
        .save_page_attachment(attachment, "fixture", "legacy.torrent", "legacy.torrent")
        .is_err());
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM page_attachments", [], |row| row
                .get::<_, usize>(0))
            .unwrap(),
        0
    );
    connection
        .execute("DROP TRIGGER reject_attachment_card", [])
        .unwrap();
    db.save_page_attachment(attachment, "fixture", "legacy.torrent", "legacy.torrent")
        .unwrap();
    assert!(db.is_torrent_page(attachment).unwrap());

    for (number, targeted) in [(4, false), (5, true)] {
        let id = db.upsert_scraped_item(&page(number, None)).unwrap().page_id;
        assert!(!db.is_torrent_page(id).unwrap());
        db.save_torrent_file(
            id,
            "fixture",
            "new.torrent",
            "new.torrent",
            &["movie.mkv".into()],
            targeted,
        )
        .unwrap();
        assert_eq!(
            db.torrent_card(id).unwrap().attachments[0].contents,
            ["movie.mkv"]
        );
    }

    assert_eq!(card_ids(&db).len(), 6);
}
