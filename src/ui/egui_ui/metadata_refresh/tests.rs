use super::*;
use crate::models::{MetadataAttribute, ScrapedItem};
use crate::scraper::{extensions::manifest::PluginManifest, ScraperRegistry};
use std::sync::{atomic::AtomicUsize, Mutex};
use std::time::{Duration, Instant};

struct Demo {
    _root: tempfile::TempDir,
    config: AppConfig,
    db: Database,
    provider: RegistryProvider,
}

impl Demo {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("plugins/demo.wasm");
        std::fs::create_dir_all(&directory).unwrap();
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-plugins/demo-wasm");
        let mut manifest: PluginManifest = serde_json::from_slice(
            &std::fs::read(fixture.join("plugin.json"))
                .expect("run python scripts/test_extensions.py --prepare-only"),
        )
        .unwrap();
        manifest.enabled = true;
        std::fs::write(
            directory.join("plugin.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        for file in [manifest.entry.as_str(), "settings.schema.json"] {
            std::fs::copy(fixture.join(file), directory.join(file)).unwrap();
        }
        let config = AppConfig {
            database_path: root.path().join("library.sqlite3").to_string_lossy().into(),
            download_folder: root.path().to_string_lossy().into(),
            ..Default::default()
        };
        let db = Database::new(&config.database_path);
        db.initialize().unwrap();
        let provider = RegistryProvider::new(ScraperRegistry::with_extensions_from(
            &root.path().join("plugins"),
        ));
        assert!(provider.snapshot().extension_statuses()[0].loaded);
        Self {
            _root: root,
            config,
            db,
            provider,
        }
    }

    fn card(&self, n: usize, filled: bool) -> i64 {
        let attribute = |kind: &str, value: &str| MetadataAttribute {
            kind: kind.into(),
            label: kind.into(),
            value: value.into(),
            source_url: None,
            is_female: None,
        };
        let mut attributes = vec![attribute(
            "magnet",
            "magnet:?xt=urn:btih:0123456789012345678901234567890123456789",
        )];
        if filled {
            attributes.push(attribute("actor", "Existing performer"));
        }
        self.db
            .upsert_scraped_item(&ScrapedItem {
                site_key: "demo-wasm".into(),
                page_url: format!("https://example.test/galleries/fixture-{n}/"),
                title: format!("Fixture {n:03}"),
                raw_html: format!(
                    "<main data-demo-title='Example'>
                <span data-demo-actor='Actor{n:03}' data-demo-tag='Tag{n:03}'></span></main>"
                ),
                images: vec![],
                attributes,
            })
            .unwrap()
            .page_id
    }

    fn refresh(&self) -> MetadataRefresh {
        MetadataRefresh::new(self.db.clone(), &self.provider, &self.config)
    }

    fn open(&self, ui: &mut MetadataRefreshUi, ctx: &egui::Context, scope: Scope) {
        ui.open(ctx, &self.config, &self.provider, scope);
        self.finish(ui, ctx);
    }

    fn finish(&self, ui: &mut MetadataRefreshUi, ctx: &egui::Context) {
        until(|| {
            ui.poll(ctx, &self.config, &self.provider);
            ui.pending.is_none()
        });
        assert!(ui.error.is_none(), "{:?}", ui.error);
    }

    fn render(
        &self,
        ui: &mut MetadataRefreshUi,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 1150.0),
                )),
                ..Default::default()
            },
            |ctx| {
                ui.poll(ctx, &self.config, &self.provider);
                ui.render(ctx, &self.config, &self.provider);
            },
        )
    }

    fn click(&self, ui: &mut MetadataRefreshUi, ctx: &egui::Context, label: &str) {
        fn locate(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.job.text == label => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| locate(shape, label)),
                _ => None,
            }
        }
        self.render(ui, ctx, vec![]);
        let position = self
            .render(ui, ctx, vec![])
            .shapes
            .iter()
            .find_map(|shape| locate(&shape.shape, label))
            .unwrap_or_else(|| panic!("missing {label}"));
        for pressed in [true, false] {
            self.render(
                ui,
                ctx,
                vec![
                    egui::Event::PointerMoved(position),
                    egui::Event::PointerButton {
                        pos: position,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
    }
}

fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for metadata UI"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn gate(
    ui: &mut MetadataRefreshUi,
    expected: RefreshPhase,
    index: usize,
) -> (Receiver<()>, mpsc::Sender<()>) {
    let (visited, arrived) = mpsc::channel();
    let (release, latch) = mpsc::channel();
    let latch = Mutex::new(latch);
    let visits = AtomicUsize::new(0);
    ui.hook = Some(Arc::new(move |phase| {
        if phase == expected && visits.fetch_add(1, Ordering::Relaxed) == index {
            let _ = visited.send(());
            let _ = latch.lock().unwrap().recv_timeout(Duration::from_secs(30));
        }
    }));
    (arrived, release)
}

fn all_matches(offset: usize) -> Scope {
    Scope::AllMatches(Box::new(TorrentQuery {
        offset,
        site_key: "demo-wasm".into(),
        ..Default::default()
    }))
}

#[test]
fn metadata_refresh_reviews_all_matches_stops_after_one_card_and_resumes_after_reopen() {
    let demo = Demo::new();
    let ids: Vec<_> = (0..83).map(|i| demo.card(i, false)).collect();
    demo.card(83, true);
    let mut ui = MetadataRefreshUi::default();
    let ctx = egui::Context::default();
    demo.open(&mut ui, &ctx, all_matches(40));
    demo.click(&mut ui, &ctx, "Tags");
    demo.click(&mut ui, &ctx, "Preview saved pages");
    // The workspace polls while another tab is showing.
    demo.finish(&mut ui, &ctx);
    let page = ui.current.as_ref().unwrap();
    let id = page.job.id;
    assert_eq!(
        (page.job.total, page.job.eligible, page.items.len()),
        (83, 83, PAGE_SIZE)
    );
    assert_eq!(page.job.scope, MetadataJobScope::FiltersMissingActors);
    assert_eq!(
        page.items[0].parser.as_ref().unwrap().extension_id,
        "demo.wasm"
    );
    demo.click(&mut ui, &ctx, "Clear selection");
    demo.finish(&mut ui, &ctx);
    assert_eq!(ui.current.as_ref().unwrap().job.eligible, 0);
    demo.click(&mut ui, &ctx, "Apply (0)");
    assert!(ui.pending.is_none());
    demo.click(&mut ui, &ctx, "Select all");
    demo.finish(&mut ui, &ctx);

    // Exercise durable per-row and per-field decisions, including an item on another page.
    ui.submit(&ctx, &demo.config, &demo.provider, Action::Open(id, 10));
    demo.finish(&mut ui, &ctx);
    assert_eq!(ui.current.as_ref().unwrap().items[0].page_id, ids[10]);
    ui.submit(
        &ctx,
        &demo.config,
        &demo.provider,
        Action::Review(id, ids[10], false, FIELDS[..1].to_vec()),
    );
    demo.finish(&mut ui, &ctx);
    ui.submit(
        &ctx,
        &demo.config,
        &demo.provider,
        Action::Review(id, ids[11], true, FIELDS[..1].to_vec()),
    );
    demo.finish(&mut ui, &ctx);

    let (arrived, release) = gate(&mut ui, RefreshPhase::Applying, 1);
    demo.click(&mut ui, &ctx, "Apply (82)");
    until(|| {
        ui.poll(&ctx, &demo.config, &demo.provider);
        arrived.try_recv().is_ok()
    });
    demo.click(&mut ui, &ctx, "Stop");
    release.send(()).unwrap();
    demo.finish(&mut ui, &ctx);
    let stopped = &ui.current.as_ref().unwrap().job;
    assert!(stopped.paused);
    assert_eq!(stopped.changed, 1);
    assert_eq!(
        demo.db.torrent_card(ids[0]).unwrap().values("actor"),
        ["Actor000"]
    );
    drop(ui);

    let mut ui = MetadataRefreshUi::default();
    demo.open(&mut ui, &ctx, all_matches(40));
    demo.click(&mut ui, &ctx, "Open");
    demo.finish(&mut ui, &ctx);
    demo.click(&mut ui, &ctx, "Resume");
    demo.finish(&mut ui, &ctx);
    let job = &ui.current.as_ref().unwrap().job;
    assert_eq!(job.phase, RefreshPhase::Complete);
    assert_eq!(
        (job.changed, job.skipped, job.added.actor, job.added.tag),
        (82, 1, 82, 81)
    );
    assert!(demo
        .db
        .torrent_card(ids[10])
        .unwrap()
        .values("actor")
        .is_empty());
    assert!(demo
        .db
        .torrent_card(ids[11])
        .unwrap()
        .values("tag")
        .is_empty());
    let remaining = demo
        .refresh()
        .create_selected_job(
            MetadataSelection::AppliedFilters {
                query: &TorrentQuery::default(),
                storage_root: None,
            },
            &[MetadataField::Actor],
            true,
        )
        .unwrap();
    assert_eq!(remaining.total, 1);
}

#[test]
fn metadata_refresh_storage_switch_drops_old_delivery_and_recovers_original_job() {
    let demo = Demo::new();
    let page = demo.card(0, false);
    let other = Demo::new();
    let mut ui = MetadataRefreshUi::default();
    let ctx = egui::Context::default();
    demo.open(&mut ui, &ctx, Scope::Card(page, "Fixture 000".into()));
    let (arrived, release) = gate(&mut ui, RefreshPhase::Previewing, 0);
    demo.click(&mut ui, &ctx, "Preview saved pages");
    until(|| {
        ui.poll(&ctx, &demo.config, &demo.provider);
        arrived.try_recv().is_ok()
    });
    let original = ui.current.as_ref().unwrap().job.id;
    let generation = ui.generation;
    assert!(!ui.poll(&ctx, &other.config, &other.provider));
    assert!(ui.generation > generation);
    assert!(ui.current.is_none());
    release.send(()).unwrap();
    until(|| demo.refresh().job(original).unwrap().paused);

    other.open(&mut ui, &ctx, all_matches(0));
    assert!(ui.saved.is_empty());
    other.click(&mut ui, &ctx, "Preview saved pages");
    other.finish(&mut ui, &ctx);
    let empty = &ui.current.as_ref().unwrap().job;
    assert_eq!(
        (empty.phase, empty.total, empty.eligible),
        (RefreshPhase::Complete, 0, 0)
    );
    assert!(demo
        .db
        .torrent_card(page)
        .unwrap()
        .values("actor")
        .is_empty());

    demo.open(&mut ui, &ctx, all_matches(0));
    demo.click(&mut ui, &ctx, "Open");
    demo.finish(&mut ui, &ctx);
    assert!(ui.current.as_ref().unwrap().job.paused);
    demo.click(&mut ui, &ctx, "Resume");
    demo.finish(&mut ui, &ctx);
    assert_eq!(ui.current.as_ref().unwrap().job.eligible, 1);
}

#[test]
fn metadata_refresh_retries_stale_card_and_discard_explains_retained_changes() {
    let demo = Demo::new();
    let page = demo.card(0, false);
    let mut ui = MetadataRefreshUi::default();
    let ctx = egui::Context::default();
    demo.open(&mut ui, &ctx, Scope::Card(page, "Fixture 000".into()));
    demo.click(&mut ui, &ctx, "Preview saved pages");
    demo.finish(&mut ui, &ctx);
    let connection = rusqlite::Connection::open(&demo.config.database_path).unwrap();
    connection
        .execute(
            "UPDATE torrent_cards SET revision=revision+1 WHERE page_id=?1",
            [page],
        )
        .unwrap();
    demo.click(&mut ui, &ctx, "Apply (1)");
    demo.finish(&mut ui, &ctx);
    assert_eq!(
        ui.current.as_ref().unwrap().items[0].reason,
        Some(RefreshReason::Stale)
    );
    demo.click(&mut ui, &ctx, "Retry failed");
    demo.finish(&mut ui, &ctx);
    assert_eq!(ui.current.as_ref().unwrap().job.phase, RefreshPhase::Review);
    demo.click(&mut ui, &ctx, "Apply (1)");
    demo.finish(&mut ui, &ctx);
    let id = ui.current.as_ref().unwrap().job.id;
    assert_eq!(ui.current.as_ref().unwrap().job.changed, 1);
    demo.click(&mut ui, &ctx, "Discard job");
    assert!(ui.confirm_discard);
    demo.click(&mut ui, &ctx, "Discard");
    demo.finish(&mut ui, &ctx);
    assert!(demo.refresh().job(id).is_err());
    assert_eq!(
        demo.db.torrent_card(page).unwrap().values("actor"),
        ["Actor000"]
    );
}
