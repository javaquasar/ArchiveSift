use super::*;
use archive_sift::{
    models::{ScrapedImage, TorrentQuery},
    services::metadata_refresh::{
        FieldStatus, MetadataJob, MetadataSelection, RefreshItemState, RefreshPhase, RefreshReason,
        METADATA_BATCH_SIZE,
    },
};
use rusqlite::params;

const ACTORS: &[MetadataField] = &[MetadataField::Actor];
const ACTORS_AND_TAGS: &[MetadataField] = &[MetadataField::Actor, MetadataField::Tag];

struct TestLibrary {
    _directory: tempfile::TempDir,
    db: Database,
    connection: Connection,
}

impl TestLibrary {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("batch.sqlite3");
        let db = Database::new(&path);
        db.initialize().unwrap();
        let connection = Connection::open(path).unwrap();
        connection
            .pragma_update(None, "foreign_keys", true)
            .unwrap();
        Self {
            _directory: directory,
            db,
            connection,
        }
    }

    fn reopen(&self) -> Database {
        Database::new(self._directory.path().join("batch.sqlite3"))
    }

    fn search(&self, actor: &str) -> Vec<i64> {
        actor_search(&self.db, actor)
    }

    fn indexed(&self, token: &str) -> Vec<i64> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT rowid FROM page_search_fts WHERE page_search_fts MATCH ?1 ORDER BY rowid",
            )
            .unwrap();
        let rows = statement.query_map([token], |row| row.get(0)).unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    }

    fn snapshot(&self, queries: &[&str]) -> Vec<Vec<rusqlite::types::Value>> {
        let mut snapshot = Vec::new();
        for sql in queries {
            let mut statement = self.connection.prepare(sql).unwrap();
            let columns = statement.column_count();
            let rows = statement
                .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
                .unwrap();
            snapshot.extend(rows.collect::<rusqlite::Result<Vec<_>>>().unwrap());
        }
        snapshot
    }
}

fn actor_search(db: &Database, actor: &str) -> Vec<i64> {
    db.search_torrents(&TorrentQuery {
        actors: vec![actor.into()],
        ..Default::default()
    })
    .unwrap()
    .cards
    .into_iter()
    .map(|card| card.page_id)
    .collect()
}

fn fixture(db: &Database, site: &DemoSite, slug: &str, actors: &[&str], tag: &str) -> i64 {
    let url = site.url(&format!("/galleries/{slug}/"));
    let mut html = "<main data-demo-title='Example archive'>".to_string();
    for actor in actors {
        html.push_str(&format!("<span data-demo-actor='{actor}'></span>"));
    }
    html.push_str(&format!("<span data-demo-tag='{tag}'></span></main>"));
    save_card(db, &url, SITE, &html)
}

async fn review_all(refresh: &MetadataRefresh, id: i64) -> MetadataJob {
    let mut job = refresh.job(id).unwrap();
    while job.phase == RefreshPhase::Previewing {
        let progress = refresh.preview_batch(id, usize::MAX).await.unwrap();
        assert!(job.pending_preview - progress.pending_preview <= METADATA_BATCH_SIZE);
        assert!(
            job.pending_preview > progress.pending_preview
                || progress.phase == RefreshPhase::Review
        );
        job = progress;
    }
    assert_eq!(job.phase, RefreshPhase::Review);
    job
}

fn apply_all(refresh: &MetadataRefresh, id: i64) -> MetadataJob {
    let mut job = refresh.job(id).unwrap();
    while job.phase == RefreshPhase::Applying {
        let progress = refresh.apply_batch(id, usize::MAX).unwrap();
        assert!(job.pending_apply - progress.pending_apply <= METADATA_BATCH_SIZE);
        assert!(
            job.pending_apply > progress.pending_apply || progress.phase == RefreshPhase::Complete
        );
        job = progress;
    }
    assert_eq!(job.phase, RefreshPhase::Complete);
    assert_eq!(
        job.total,
        job.changed + job.unchanged + job.skipped + job.failed
    );
    job
}

#[tokio::test]
async fn reviewed_batch_adds_48_names_once_preserving_card_and_files() {
    let site = DemoSite::start("/archive").await;
    let installed = InstalledDemo::new(&site);
    let library = TestLibrary::new();
    let db = &library.db;
    let cards: Vec<_> = [3, 14, 10, 2, 2, 2, 4, 1, 3, 4, 3]
        .into_iter()
        .enumerate()
        .map(|(index, count)| {
            let names: Vec<_> = (0..count)
                .map(|n| format!("Performer{index:02}n{n:02}"))
                .collect();
            let refs: Vec<_> = names.iter().map(String::as_str).collect();
            let id = fixture(db, &site, &format!("eleven-{index}"), &refs, "UnusedTag");
            (id, names)
        })
        .collect();
    let first = cards[0].0;
    let card = db.torrent_card(first).unwrap();
    let image = ScrapedImage {
        source_url: site.url("/images/unrequested.png"),
        preview_url: None,
        alt_text: None,
        width: None,
        height: None,
        sort_order: 0,
        local_file_path: None,
    };
    let persisted = db
        .upsert_scraped_item(&ScrapedItem {
            site_key: SITE.into(),
            page_url: card.page_url,
            title: card.title,
            raw_html: db.archived_page_html(first).unwrap().unwrap(),
            images: vec![image.clone()],
            attributes: card.attributes,
        })
        .unwrap();
    let image_id = persisted.image_ids_by_url[&image.source_url];
    db.set_favorite(image_id, true).unwrap();
    db.set_page_rating(first, Some(4)).unwrap();
    library
        .connection
        .execute(
            "UPDATE torrent_cards SET directory='user/release',folder_name='release',
         is_downloaded=1,primary_image_id=?2 WHERE page_id=?1",
            params![first, image_id],
        )
        .unwrap();
    let path = library._directory.path().join("description.txt");
    std::fs::write(&path, "User-owned export").unwrap();
    db.save_page_attachment(
        first,
        "fixture export",
        "description.txt",
        "description.txt",
    )
    .unwrap();

    let preserve = [
        "SELECT * FROM source_pages ORDER BY id",
        "SELECT * FROM page_html_archive ORDER BY page_id",
        "SELECT * FROM page_attachments ORDER BY page_id, source_url",
        "SELECT * FROM images ORDER BY id",
        "SELECT * FROM page_images ORDER BY page_id,image_id",
        "SELECT * FROM image_attributes ORDER BY image_id,attribute_id",
        "SELECT page_id,primary_studio,directory,folder_name,primary_image_id,is_downloaded
         FROM torrent_cards ORDER BY page_id",
    ];
    let metadata = [
        "SELECT * FROM attributes ORDER BY id",
        "SELECT * FROM page_attributes ORDER BY page_id,attribute_id",
        "SELECT rowid,title,metadata FROM page_search_fts ORDER BY rowid",
    ];
    let before = library.snapshot(&preserve);
    let before_metadata = library.snapshot(&metadata);
    let revisions: Vec<_> = cards
        .iter()
        .map(|(id, _)| db.torrent_card(*id).unwrap().revision)
        .collect();
    let mut ids: Vec<_> = cards.iter().map(|(id, _)| *id).collect();
    ids.push(first);
    let worker = refresh(db, &installed);
    let job = worker
        .create_job(MetadataSelection::PageIds(&ids), ACTORS)
        .unwrap();
    assert_eq!(job.total, 11);
    assert_eq!(review_all(&worker, job.id).await.ready, 11);
    assert_eq!(library.snapshot(&preserve), before);
    assert_eq!(library.snapshot(&metadata), before_metadata);
    assert!(library.search(&cards[0].1[0]).is_empty());

    worker.begin_apply(job.id).unwrap();
    let final_job = apply_all(&worker, job.id);
    assert_eq!((final_job.changed, final_job.added.actor), (11, 48));
    let reopened = library.reopen();
    for ((id, names), revision) in cards.iter().zip(revisions) {
        assert_eq!(db.torrent_card(*id).unwrap().revision, revision + 1);
        for name in names {
            assert_eq!(library.search(name), [*id]);
            assert_eq!(library.indexed(name), [*id]);
            assert_eq!(actor_search(&reopened, name), [*id]);
        }
    }
    assert_eq!(library.snapshot(&preserve), before);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "User-owned export");
    let after = library.snapshot(&metadata);
    let second = worker
        .create_job(MetadataSelection::PageIds(&ids), ACTORS)
        .unwrap();
    assert_eq!(review_all(&worker, second.id).await.unchanged, 11);
    assert_eq!(worker.begin_apply(second.id).unwrap().changed, 0);
    assert_eq!(library.snapshot(&metadata), after);
    assert!(site.requested_paths().is_empty());
}

#[tokio::test]
async fn merge_protects_manual_fields_shared_attributes_and_review_choices() {
    let site = DemoSite::start("/archive").await;
    let installed = InstalledDemo::new(&site);
    let library = TestLibrary::new();
    let db = &library.db;
    let filled = fixture(db, &site, "filled", &["ProposedName"], "");
    let suppressed = fixture(db, &site, "suppressed", &["ProposedName"], "");
    let shared = fixture(
        db,
        &site,
        "shared",
        &["Mixed NAME", "NeverRestore"],
        "UnapprovedTag",
    );
    let excluded = fixture(db, &site, "excluded", &["ExcludedName"], "ExcludedTag");
    let all_removed = fixture(db, &site, "all-removed", &["NeverRestore"], "");
    let late_removal = fixture(db, &site, "late-removal", &["LateName"], "");
    let con = &library.connection;
    con.execute(
        "INSERT INTO attributes(kind,label,value,normalized_value,source_url,is_female)
         VALUES ('actor','User label','mixed Name','mixed name','https://fixture.invalid/profile',1)",
        [],
    ).unwrap();
    let shared_id = con.last_insert_rowid();
    con.execute(
        "INSERT INTO page_attributes(page_id,attribute_id) VALUES (?1,?2)",
        params![filled, shared_id],
    )
    .unwrap();
    for (id, value) in [
        (suppressed, ""),
        (shared, "neverrestore"),
        (all_removed, "neverrestore"),
    ] {
        con.execute(
            "INSERT INTO page_attribute_overrides(page_id,kind,normalized_value,value,removed)
             VALUES (?1,'actor',?2,?2,1)",
            params![id, value],
        )
        .unwrap();
    }

    let worker = refresh(db, &installed);
    let ids = [
        filled,
        suppressed,
        shared,
        excluded,
        all_removed,
        late_removal,
    ];
    let job = worker
        .create_job(MetadataSelection::PageIds(&ids), ACTORS_AND_TAGS)
        .unwrap();
    review_all(&worker, job.id).await;
    let items = worker.items(job.id, 0, 32).unwrap();
    let item = |id| items.iter().find(|item| item.page_id == id).unwrap();
    assert_eq!(item(shared).state, RefreshItemState::Ready);
    assert_eq!(
        item(shared).parser.as_ref().unwrap().version,
        installed.manifest.version
    );
    assert_eq!(item(filled).fields[0].status, FieldStatus::Filled);
    assert_eq!(item(suppressed).fields[0].status, FieldStatus::Suppressed);
    assert_eq!(item(shared).fields[0].excluded_values, 1);
    assert_eq!(
        item(all_removed).fields[0].status,
        FieldStatus::RemovedValues
    );
    assert_eq!(
        item(shared).fields[0].values[0].normalized_value,
        "mixed name"
    );
    worker
        .set_review(job.id, excluded, false, ACTORS_AND_TAGS)
        .unwrap();
    worker.set_review(job.id, shared, true, ACTORS).unwrap();
    worker.begin_apply(job.id).unwrap();
    worker.pause_job(job.id).unwrap();

    // Deliberately leave the revision unchanged to exercise the write-time merge.
    con.execute(
        "INSERT INTO page_attribute_overrides(page_id,kind,normalized_value,value,removed)
         VALUES (?1,'actor','latename','LateName',1)",
        [late_removal],
    )
    .unwrap();
    let reopened = refresh(&library.reopen(), &installed);
    assert_eq!(reopened.jobs(0, 1).unwrap()[0].id, job.id);
    assert!(reopened.apply_batch(job.id, 32).unwrap().paused);
    reopened.resume_job(job.id).unwrap();
    let result = apply_all(&reopened, job.id);
    assert_eq!(
        (result.changed, result.unchanged, result.skipped),
        (1, 4, 1)
    );
    assert_eq!(result.added.total(), 1);
    assert_eq!(
        db.torrent_card(shared).unwrap().values("actor"),
        ["mixed Name"]
    );
    assert_eq!(
        db.torrent_card(filled).unwrap().values("actor"),
        ["mixed Name"]
    );
    assert!(db.torrent_card(shared).unwrap().values("tag").is_empty());
    assert!(db
        .torrent_card(excluded)
        .unwrap()
        .values("actor")
        .is_empty());
    assert!(library.search("NeverRestore").is_empty());
    for id in [filled, shared] {
        let link: (i64, String, String, bool) = con
            .query_row(
                "SELECT a.id,a.label,a.source_url,a.is_female FROM page_attributes pa
             JOIN attributes a ON a.id=pa.attribute_id WHERE pa.page_id=?1 AND a.kind='actor'",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            link,
            (
                shared_id,
                "User label".into(),
                "https://fixture.invalid/profile".into(),
                true
            )
        );
    }
    let items = reopened.items(job.id, 0, 32).unwrap();
    let late = items
        .iter()
        .find(|item| item.page_id == late_removal)
        .unwrap();
    assert_eq!(late.fields[0].status, FieldStatus::RemovedValues);
    assert_eq!(late.fields[0].excluded_values, 1);
    for (page, reason) in [
        (filled, RefreshReason::Filled),
        (suppressed, RefreshReason::Protected),
        (all_removed, RefreshReason::Protected),
        (late_removal, RefreshReason::Protected),
        (excluded, RefreshReason::Deselected),
    ] {
        assert_eq!(
            items
                .iter()
                .find(|item| item.page_id == page)
                .unwrap()
                .reason,
            Some(reason)
        );
    }
}

#[tokio::test]
async fn apply_detects_changed_captures_cards_parser_settings_and_busy_cards() {
    use sha2::{Digest, Sha256};

    let site = DemoSite::start("/archive").await;
    let mut installed = InstalledDemo::new(&site);
    let library = TestLibrary::new();
    let db = &library.db;
    let names = [
        "EditedName",
        "ChangedHtmlName",
        "DeletedName",
        "MovingName",
        "LeasedName",
        "VersionName",
        "SettingsName",
    ];
    let ids: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, name)| fixture(db, &site, &format!("stale-{i}"), &[*name], ""))
        .collect();
    let provider = RegistryProvider::new(installed.registry());
    let worker = MetadataRefresh::new(db.clone(), &provider, &AppConfig::default());
    let job = worker
        .create_job(MetadataSelection::PageIds(&ids[..5]), ACTORS)
        .unwrap();
    let version = worker
        .create_job(MetadataSelection::PageIds(&ids[5..6]), ACTORS)
        .unwrap();
    for id in [job.id, version.id] {
        review_all(&worker, id).await;
        worker.begin_apply(id).unwrap();
    }
    let con = &library.connection;
    con.execute(
        "UPDATE torrent_cards SET revision=revision+1 WHERE page_id=?1",
        [ids[0]],
    )
    .unwrap();
    // A same-length replacement requires digest comparison.
    con.execute(
        "UPDATE page_html_archive SET raw_html=replace(raw_html,'ChangedHtmlName','UpdatedHtmlName')
         WHERE page_id=?1", [ids[1]],
    ).unwrap();
    con.execute("DELETE FROM source_pages WHERE id=?1", [ids[2]])
        .unwrap();
    con.execute(
        "INSERT INTO torrent_moves(page_id,payload) VALUES (?1,'{}')",
        [ids[3]],
    )
    .unwrap();

    // Discover the library's real lock namespace created by the preview worker.
    let locks = library._directory.path().join(".archive-sift-locks");
    let namespace = std::fs::read_dir(locks)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let url = db.torrent_card(ids[4]).unwrap().page_url;
    let hash = format!("{:x}", Sha256::digest(url));
    let bucket = namespace.join(&hash[..2]);
    std::fs::create_dir_all(&bucket).unwrap();
    let lease = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(bucket.join(format!("{hash}.lock")))
        .unwrap();
    lease.try_lock().unwrap();

    let result = apply_all(&worker, job.id);
    assert_eq!((result.changed, result.failed, result.skipped), (0, 4, 1));
    let reasons: Vec<_> = worker
        .items(job.id, 0, 32)
        .unwrap()
        .into_iter()
        .map(|item| item.reason.unwrap())
        .collect();
    assert_eq!(
        reasons,
        [
            RefreshReason::Stale,
            RefreshReason::Stale,
            RefreshReason::Missing,
            RefreshReason::Busy,
            RefreshReason::Busy
        ]
    );
    assert!(library.search(names[1]).is_empty());
    con.execute("DELETE FROM torrent_moves WHERE page_id=?1", [ids[3]])
        .unwrap();
    drop(lease);
    for &id in &ids[3..5] {
        worker.retry_item(job.id, id).unwrap();
    }
    assert_eq!(apply_all(&worker, job.id).changed, 2);
    for &id in &ids[..2] {
        assert_eq!(
            worker.retry_item(job.id, id).unwrap().phase,
            RefreshPhase::Previewing
        );
    }
    assert_eq!(review_all(&worker, job.id).await.ready, 2);
    assert!(library.search("UpdatedHtmlName").is_empty());
    worker.begin_apply(job.id).unwrap();
    assert_eq!(apply_all(&worker, job.id).changed, 4);
    assert_eq!(library.search("UpdatedHtmlName"), [ids[1]]);

    installed.manifest.version = "99.0.0".into();
    installed.save();
    ExtensionManager::new(installed.plugin_root.clone(), provider.clone())
        .reload()
        .unwrap();
    assert_eq!(
        provider.snapshot().extension_statuses()[0].version,
        "99.0.0"
    );
    assert_eq!(apply_all(&worker, version.id).failed, 1);
    assert_eq!(
        worker.items(version.id, 0, 1).unwrap()[0].reason,
        Some(RefreshReason::Stale)
    );
    let settings = worker
        .create_job(MetadataSelection::PageIds(&ids[6..]), ACTORS)
        .unwrap();
    review_all(&worker, settings.id).await;
    worker.begin_apply(settings.id).unwrap();
    provider.configure_settings(
        [(
            installed.manifest.id.clone(),
            json!({"include_description": false, "max_images": 1}),
        )]
        .into(),
    );
    assert_eq!(apply_all(&worker, settings.id).failed, 1);
    assert_eq!(
        worker.items(settings.id, 0, 1).unwrap()[0].reason,
        Some(RefreshReason::Stale)
    );
    assert!(site.requested_paths().is_empty());
}

#[tokio::test]
async fn fixed_filter_snapshot_resumes_and_rolls_back_one_card_at_the_commit_boundary() {
    let site = DemoSite::start("/archive").await;
    let installed = InstalledDemo::new(&site);
    let library = TestLibrary::new();
    let control = TestLibrary::new();
    let db = &library.db;
    let con = &library.connection;
    let names: Vec<_> = (0..83)
        .map(|i| (format!("BatchName{i:02}"), format!("BatchTag{i:02}")))
        .collect();
    let populate = |db| {
        names
            .iter()
            .enumerate()
            .map(|(i, (actor, tag))| fixture(db, &site, &format!("result-{i}"), &[actor], tag))
            .collect::<Vec<_>>()
    };
    let ids = populate(db);
    let controls = populate(&control.db);
    let outside = fixture(
        db,
        &site,
        "excluded-by-filter",
        &["PreviouslyDownloaded"],
        "ExtraTag",
    );
    con.execute(
        "UPDATE torrent_cards SET is_downloaded=1 WHERE page_id=?1",
        [outside],
    )
    .unwrap();
    let mut query = TorrentQuery {
        offset: 40,
        site_key: SITE.into(),
        not_downloaded_only: true,
        ..Default::default()
    };
    let page = db.search_torrents(&query).unwrap();
    assert_eq!(page.total, 83);
    assert!(!page.cards.iter().any(|card| card.page_id == ids[82]));
    let worker = refresh(db, &installed);
    let job = worker
        .create_job(
            MetadataSelection::AppliedFilters {
                query: &query,
                storage_root: None,
            },
            ACTORS_AND_TAGS,
        )
        .unwrap();
    assert_eq!(job.total, 83);
    query.not_downloaded_only = false;
    let extra = fixture(db, &site, "new-match", &["NewMatch"], "NewTag");
    con.execute(
        "UPDATE torrent_cards SET is_downloaded=1 WHERE page_id=?1",
        [ids[0]],
    )
    .unwrap();
    assert_eq!(db.search_torrents(&query).unwrap().total, 85);
    assert_eq!(worker.preview_batch(job.id, 1000).await.unwrap().ready, 32);
    assert_eq!(worker.preview_batch(job.id, 1).await.unwrap().ready, 33);
    worker.pause_job(job.id).unwrap();
    drop(worker);

    let worker = refresh(&library.reopen(), &installed);
    assert_eq!(worker.preview_batch(job.id, 32).await.unwrap().ready, 33);
    assert_eq!(worker.jobs(0, 1).unwrap()[0].pending_preview, 50);
    worker.resume_job(job.id).unwrap();
    worker.resume_job(job.id).unwrap();
    assert_eq!(review_all(&worker, job.id).await.ready, 83);
    let snapshot: Vec<_> = [0, 32, 64]
        .into_iter()
        .flat_map(|offset| worker.items(job.id, offset, 32).unwrap())
        .map(|item| item.page_id)
        .collect();
    assert_eq!(snapshot, ids);
    worker.begin_apply(job.id).unwrap();

    let failed = ids[1];
    con.execute_batch(&format!(
        "CREATE TRIGGER fail_one_metadata_commit BEFORE UPDATE OF state ON metadata_refresh_items
         WHEN NEW.page_id={failed} AND NEW.state='changed'
         BEGIN SELECT RAISE(ABORT,'controlled metadata journal failure'); END;"
    ))
    .unwrap();
    // The trigger fires after page/attribute indexing but before the card commits.
    let first = worker.apply_batch(job.id, 2).unwrap();
    assert_eq!(
        (first.changed, first.failed, first.pending_apply),
        (1, 1, 81)
    );
    worker.pause_job(job.id).unwrap();
    drop(worker);

    let reader = Connection::open(library._directory.path().join("batch.sqlite3")).unwrap();
    let receipt: (String, String) = reader
        .query_row(
            "SELECT state,reason FROM metadata_refresh_items WHERE job_id=?1 AND page_id=?2",
            params![job.id, failed],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(receipt, ("failed".into(), "storage_error".into()));
    assert_eq!(library.indexed(&names[0].0), [ids[0]]);
    assert!(library.indexed(&names[1].0).is_empty());
    assert!(db.torrent_card(failed).unwrap().values("actor").is_empty());
    assert_eq!(
        reader
            .query_row(
                "SELECT COUNT(*) FROM attributes WHERE value IN (?1,?2)",
                params![names[1].0, names[1].1],
                |row| row.get::<_, usize>(0),
            )
            .unwrap(),
        0
    );
    assert_eq!(
        reader
            .query_row(
                "SELECT COUNT(*) FROM attribute_search_fts WHERE attribute_search_fts MATCH ?1",
                [&names[1].0],
                |row| row.get::<_, usize>(0),
            )
            .unwrap(),
        0
    );
    con.execute_batch("DROP TRIGGER fail_one_metadata_commit")
        .unwrap();

    let worker = refresh(&library.reopen(), &installed);
    assert!(worker.apply_batch(job.id, 32).unwrap().paused);
    worker.resume_job(job.id).unwrap();
    worker.resume_job(job.id).unwrap();
    assert_eq!(apply_all(&worker, job.id).changed, 82);
    worker.retry_item(job.id, failed).unwrap();
    let recovered = apply_all(&worker, job.id);
    assert_eq!(
        (
            recovered.changed,
            recovered.failed,
            recovered.added.actor,
            recovered.added.tag
        ),
        (83, 0, 83, 83)
    );
    assert_eq!(worker.apply_batch(job.id, 32).unwrap(), recovered);

    let reference = refresh(&control.db, &installed);
    let baseline = reference
        .create_job(MetadataSelection::PageIds(&controls), ACTORS_AND_TAGS)
        .unwrap();
    review_all(&reference, baseline.id).await;
    reference.begin_apply(baseline.id).unwrap();
    let baseline = apply_all(&reference, baseline.id);
    assert_eq!(baseline.added, recovered.added);
    for (id, control_id) in ids.into_iter().zip(controls) {
        let actual = db.torrent_card(id).unwrap();
        let expected = control.db.torrent_card(control_id).unwrap();
        assert_eq!(actual.revision, expected.revision);
        assert_eq!(actual.values("actor"), expected.values("actor"));
        assert_eq!(actual.values("tag"), expected.values("tag"));
    }

    let partial = worker
        .create_job(MetadataSelection::PageIds(&[outside, extra]), ACTORS)
        .unwrap();
    review_all(&worker, partial.id).await;
    worker.begin_apply(partial.id).unwrap();
    assert_eq!(worker.apply_batch(partial.id, 1).unwrap().changed, 1);
    worker.pause_job(partial.id).unwrap();
    worker.discard_job(partial.id).unwrap();
    assert!(worker.job(partial.id).is_err());
    assert_eq!(
        reader
            .query_row(
                "SELECT COUNT(*) FROM metadata_refresh_items WHERE job_id=?1",
                [partial.id],
                |row| row.get::<_, usize>(0),
            )
            .unwrap(),
        0
    );
    assert_eq!(library.search("PreviouslyDownloaded"), [outside]);
    assert!(library.search("NewMatch").is_empty());
    assert!(site.requested_paths().is_empty());
}

#[test]
fn filename_filter_matches_a_saved_legacy_torrent_without_indexing_the_attachment() {
    let library = TestLibrary::new();
    let db = &library.db;
    let root = library._directory.path();
    let page = save_card(db, "https://example.test/galleries/legacy", SITE, "<main/>");
    save_card(
        db,
        "https://example.test/galleries/unrelated",
        SITE,
        "<main/>",
    );
    std::fs::write(
        root.join("legacy.torrent"),
        b"d4:infod6:lengthi1e4:name11:example.mp4ee",
    )
    .unwrap();
    db.save_page_attachment(
        page,
        "https://example.test/torrent",
        "legacy.torrent",
        "legacy.torrent",
    )
    .unwrap();
    let worker = MetadataRefresh::new(
        db.clone(),
        &RegistryProvider::new(ScraperRegistry::with_public_scrapers()),
        &AppConfig::default(),
    );
    let indexed_names = || {
        library
            .connection
            .query_row(
                "SELECT torrent_file_names FROM page_attachments WHERE page_id=?1",
                [page],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap()
    };
    assert_eq!(indexed_names(), None);
    let query = TorrentQuery {
        filename: "example.mp4".into(),
        ..Default::default()
    };
    let job = worker
        .create_job(
            MetadataSelection::AppliedFilters {
                query: &query,
                storage_root: Some(root),
            },
            ACTORS,
        )
        .unwrap();
    assert_eq!(job.total, 1);
    assert_eq!(worker.items(job.id, 0, 32).unwrap()[0].page_id, page);
    assert_eq!(indexed_names(), None);
    assert_eq!(
        std::fs::read(root.join("legacy.torrent")).unwrap(),
        b"d4:infod6:lengthi1e4:name11:example.mp4ee"
    );
}
