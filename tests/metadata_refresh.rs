use std::path::Path;

use archive_sift::{
    app::AppConfig,
    db::Database,
    models::{MetadataAttribute, ScrapedItem},
    scraper::{
        extensions::{
            archived_page::{ArchiveReplayError, ArchiveReplayLimit},
            manager::ExtensionManager,
            manifest::{PluginManifest, RuntimeKind},
        },
        RegistryProvider, ScraperRegistry,
    },
    services::metadata_refresh::{
        MetadataField, MetadataPreviewError, MetadataRefresh, DEFAULT_METADATA_FIELDS,
    },
};
use rusqlite::Connection;
use serde_json::json;

#[path = "metadata_refresh/batch.rs"]
mod batch;

#[path = "support/demo_wasm.rs"]
mod demo_wasm;
use demo_wasm::{DemoSite, InstalledDemo};

const SITE: &str = "demo-wasm";
const MAGNET: &str = "magnet:?xt=urn:btih:0123456789012345678901234567890123456789";

fn save_card(db: &Database, url: &str, site: &str, raw_html: &str) -> i64 {
    db.upsert_scraped_item(&ScrapedItem {
        site_key: site.into(),
        page_url: url.into(),
        title: "Saved fixture title".into(),
        raw_html: raw_html.into(),
        images: vec![],
        attributes: vec![MetadataAttribute {
            kind: "magnet".into(),
            label: "Magnet".into(),
            value: MAGNET.into(),
            source_url: None,
            is_female: None,
        }],
    })
    .unwrap()
    .page_id
}

fn save_fixture(db: &Database, site: &DemoSite, mode: &str) -> i64 {
    save_card(
        db,
        &site.url(&format!("/galleries/__fixture__/{mode}")),
        SITE,
        "<main>fixture archived HTML</main>",
    )
}

fn replace_with_test_runtime(installed: &mut InstalledDemo, runtime: RuntimeKind) {
    let fixture = match runtime {
        RuntimeKind::Wasm => "wasm",
        RuntimeKind::Process => "process",
    };
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-plugins")
        .join(fixture);
    let fixture: PluginManifest = serde_json::from_slice(
        &std::fs::read(directory.join("plugin.json"))
            .expect("run python scripts/test_extensions.py --prepare-only"),
    )
    .unwrap();
    std::fs::copy(
        directory.join(&fixture.entry),
        installed.package.join(&fixture.entry),
    )
    .unwrap();
    installed.manifest.entry = fixture.entry;
    installed.manifest.sha256 = fixture.sha256;
    installed.manifest.runtime = runtime;
    installed.manifest.trusted = runtime == RuntimeKind::Process;
    installed.save();
}

fn refresh(db: &Database, installed: &InstalledDemo) -> MetadataRefresh {
    let provider = RegistryProvider::new(ScraperRegistry::with_extensions_from(
        &installed.plugin_root,
    ));
    MetadataRefresh::new(db.clone(), &provider, &AppConfig::default())
}

#[tokio::test]
async fn installed_demo_previews_all_eleven_cards_without_network_or_library_writes() {
    let site = DemoSite::start("/archive").await;
    let installed = InstalledDemo::new(&site);
    let library = tempfile::tempdir().unwrap();
    let path = library.path().join("library.sqlite3");
    let db = Database::new(&path);
    db.initialize().unwrap();
    let media = library.path().join("media");
    std::fs::create_dir(&media).unwrap();
    std::fs::write(media.join("description.txt"), b"User-owned export").unwrap();

    let mut fixtures = Vec::new();
    for (number, count) in [3, 14, 10, 2, 2, 2, 4, 1, 3, 4, 3].into_iter().enumerate() {
        let names: Vec<_> = (1..=count)
            .map(|index| format!("Example Performer {:02}-{index:02}", number + 1))
            .collect();
        let mut html = "<main data-demo-title='Example archive'>".to_string();
        for name in &names {
            html.push_str(&format!("<span data-demo-actor='  {name}  '></span>"));
        }
        html.push_str(&format!(
            "<span data-demo-actor='{}'></span>",
            names[0].to_ascii_lowercase()
        ));
        html.push_str("<span data-demo-actor=' ' data-demo-tag='Example Tag' data-demo-category='Example Category' data-demo-director='Example Director'></span>");
        html.push_str("<span data-demo-studio='Ignored Studio'></span><img data-demo-full='/images/never-requested.png'></main>");
        let url = site.url(&format!("/galleries/example-{number:02}/"));
        fixtures.push((save_card(&db, &url, SITE, &html), names, html));
    }

    let first = fixtures[0].0;
    db.set_page_rating(first, Some(4)).unwrap();
    db.save_page_attachment(
        first,
        "fixture export",
        "description.txt",
        "media/description.txt",
    )
    .unwrap();
    let observer = Connection::open(&path).unwrap();
    let data_version = || {
        observer
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let before = data_version();
    let config = AppConfig {
        download_folder: String::new(),
        ..Default::default()
    };
    assert!(!config.has_download_folder());
    let refresh = MetadataRefresh::new(
        db.clone(),
        &RegistryProvider::new(installed.registry()),
        &config,
    );
    let fields = [
        MetadataField::Actor,
        MetadataField::Director,
        MetadataField::Tag,
        MetadataField::Category,
    ];
    let mut found = 0;
    for (id, names, original_html) in &fixtures {
        assert!(db.torrent_card(*id).unwrap().values("actor").is_empty());
        let preview = refresh
            .preview_page(*id, DEFAULT_METADATA_FIELDS)
            .await
            .unwrap();
        assert_eq!(preview.page_id, *id);
        assert_eq!(preview.parser.extension_id, installed.manifest.id);
        assert_eq!(preview.parser.version, installed.manifest.version);
        assert_eq!(preview.parser.module_sha256, installed.manifest.sha256);
        assert_eq!(preview.values.len(), names.len());
        for (value, name) in preview.values.iter().zip(names) {
            assert_eq!(value.field, MetadataField::Actor);
            assert_eq!(&value.value, name);
            assert_eq!(value.normalized_value, name.to_ascii_lowercase());
        }
        found += preview.values.len();
        let all = refresh.preview_page(*id, &fields).await.unwrap();
        assert_eq!(all.values.len(), names.len() + 3);
        for (field, expected) in [
            (MetadataField::Director, "Example Director"),
            (MetadataField::Tag, "Example Tag"),
            (MetadataField::Category, "Example Category"),
        ] {
            assert_eq!(
                all.values
                    .iter()
                    .filter(|item| item.field == field)
                    .map(|item| item.value.as_str())
                    .collect::<Vec<_>>(),
                [expected]
            );
        }
        assert_eq!(
            db.archived_page_html(*id).unwrap().as_ref(),
            Some(original_html)
        );
        assert!(db.torrent_card(*id).unwrap().values("actor").is_empty());
    }
    assert_eq!(found, 48);
    assert_eq!(
        data_version(),
        before,
        "preview committed a database change"
    );
    assert_eq!(db.torrent_card(first).unwrap().rating, Some(4));
    assert_eq!(
        std::fs::read(media.join("description.txt")).unwrap(),
        b"User-owned export"
    );
    assert_eq!(std::fs::read_dir(media).unwrap().count(), 1);
    assert!(
        site.requested_paths().is_empty(),
        "{:?}",
        site.requested_paths()
    );
}

#[tokio::test]
async fn archive_preview_reports_fetch_limits_and_unavailable_parsers() {
    use ArchiveReplayError as Replay;
    use MetadataPreviewError as Error;
    let site = DemoSite::start("/control").await;
    let mut installed = InstalledDemo::new(&site);
    replace_with_test_runtime(&mut installed, RuntimeKind::Wasm);
    installed.manifest.limits.max_response_bytes = 1024;
    installed.manifest.limits.max_output_bytes = 4096;
    installed.save();
    let library = tempfile::tempdir().unwrap();
    let path = library.path().join("library.sqlite3");
    let db = Database::new(&path);
    db.initialize().unwrap();
    let service = refresh(&db, &installed);
    for (mode, expected) in [
        ("fetch-repeat", Replay::NeedsLiveFetch),
        ("fetch-denied", Replay::InitialRequestMismatch),
        ("post", Replay::InitialRequestMismatch),
        ("wrong-kind", Replay::WrongOperation),
        ("image-denied", Replay::CaptureNotUsed),
        (
            "large-output",
            Replay::Limit(ArchiveReplayLimit::OutputBytes),
        ),
        ("error", Replay::ParseFailed),
    ] {
        let id = save_fixture(&db, &site, mode);
        let error = service
            .preview_page(id, DEFAULT_METADATA_FIELDS)
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::Replay(actual) if actual == expected),
            "{mode}: {error:?}"
        );
    }
    let id = save_fixture(&db, &site, "archive-continuation");
    let parsed = service
        .preview_page(id, DEFAULT_METADATA_FIELDS)
        .await
        .unwrap();
    assert_eq!(parsed.values[0].value, "Example Continuation");

    let missing = save_card(&db, &site.url("/galleries/missing/"), SITE, "");
    let large = save_card(&db, &site.url("/galleries/large/"), SITE, &"é".repeat(513));
    let wrong_site = save_card(
        &db,
        &site.url("/galleries/other-source/"),
        "other-source",
        "<main/>",
    );
    let listing = save_card(&db, &site.url("/channels/list/"), SITE, "<main/>");
    let preview_error = |page_id| {
        let service = &service;
        async move {
            service
                .preview_page(page_id, DEFAULT_METADATA_FIELDS)
                .await
                .unwrap_err()
        }
    };
    assert!(matches!(preview_error(missing).await, Error::MissingHtml));
    assert!(matches!(
        preview_error(large).await,
        Error::CaptureTooLarge {
            bytes: 1026,
            limit: 1024
        }
    ));
    assert!(matches!(
        preview_error(wrong_site).await,
        Error::SiteMismatch
    ));
    assert!(matches!(
        preview_error(listing).await,
        Error::Replay(Replay::WrongOperation)
    ));
    assert!(matches!(
        preview_error(i64::MAX).await,
        Error::CardUnavailable
    ));

    installed.manifest.limits.max_steps = 1;
    installed.save();
    assert!(matches!(
        refresh(&db, &installed)
            .preview_page(id, DEFAULT_METADATA_FIELDS)
            .await,
        Err(Error::Replay(Replay::Limit(ArchiveReplayLimit::Steps)))
    ));
    installed.manifest.limits.max_steps = 2;
    installed.manifest.limits.fuel = 1;
    installed.save();
    assert!(matches!(
        refresh(&db, &installed)
            .preview_page(id, DEFAULT_METADATA_FIELDS)
            .await,
        Err(Error::Replay(Replay::Limit(ArchiveReplayLimit::WasmFuel)))
    ));

    installed.manifest.enabled = false;
    installed.save();
    assert!(matches!(
        refresh(&db, &installed)
            .preview_page(id, DEFAULT_METADATA_FIELDS)
            .await,
        Err(Error::ParserUnavailable)
    ));
    installed.manifest.enabled = true;
    replace_with_test_runtime(&mut installed, RuntimeKind::Process);
    assert!(matches!(
        refresh(&db, &installed)
            .preview_page(id, DEFAULT_METADATA_FIELDS)
            .await,
        Err(Error::UnsupportedParser)
    ));
    assert!(
        site.requested_paths().is_empty(),
        "{:?}",
        site.requested_paths()
    );
}

#[tokio::test]
async fn archive_preview_pins_version_and_effective_settings_until_the_next_preview() {
    let site = DemoSite::start("/archive").await;
    let mut installed = InstalledDemo::new(&site);
    let library = tempfile::tempdir().unwrap();
    let db = Database::new(library.path().join("library.sqlite3"));
    db.initialize().unwrap();
    let html = "<main><span data-demo-actor='Example Actor'></span></main>";
    let first = save_card(&db, &site.url("/galleries/one/"), SITE, html);
    let second = save_card(&db, &site.url("/galleries/two/"), SITE, html);
    let provider = RegistryProvider::new(installed.registry());
    let mut config = AppConfig::default();
    config
        .extension_settings
        .insert(installed.manifest.id.clone(), json!({"max_images":0}));
    provider.configure_settings(Default::default());
    let job = MetadataRefresh::new(db.clone(), &provider, &config);
    let original = job
        .preview_page(first, DEFAULT_METADATA_FIELDS)
        .await
        .unwrap();
    installed.manifest.version = "99.1.0".into();
    installed.save();
    let manager = ExtensionManager::new(installed.plugin_root.clone(), provider.clone());
    manager.reload().unwrap();
    provider.configure_settings([(installed.manifest.id.clone(), json!({"max_images":1}))].into());

    let pinned = job
        .preview_page(second, DEFAULT_METADATA_FIELDS)
        .await
        .unwrap();
    let fresh = MetadataRefresh::new(db, &provider, &config)
        .preview_page(second, DEFAULT_METADATA_FIELDS)
        .await
        .unwrap();
    assert_eq!(pinned.parser, original.parser);
    assert_eq!(fresh.parser.version, installed.manifest.version);
    assert_eq!(fresh.parser.module_sha256, original.parser.module_sha256);
    assert_ne!(
        fresh.parser.settings_sha256,
        original.parser.settings_sha256
    );
    assert_eq!(original.values, fresh.values);
    assert!(site.requested_paths().is_empty());
}

#[tokio::test]
async fn preview_of_an_absent_library_does_not_create_it() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing.sqlite3");
    let job = MetadataRefresh::new(
        Database::new(&missing),
        &RegistryProvider::new(ScraperRegistry::new()),
        &AppConfig::default(),
    );
    assert!(matches!(
        job.preview_page(1, DEFAULT_METADATA_FIELDS).await,
        Err(MetadataPreviewError::Library(_))
    ));
    assert!(!missing.exists());
}
