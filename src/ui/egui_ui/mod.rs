mod account_settings;
mod agent_access;
mod app_window;
mod appearance;
mod background_executor;
mod coalescing_worker;
mod creator_filter;
mod download_status;
mod extension_filters;
mod extensions_manager;
mod icon;
mod image_access;
mod knife_filters;
mod knife_import;
mod metadata_refresh;
mod peerlume;
mod preview_loader;
mod queue_snapshots;
mod rating;
mod raw_settings;
mod storage_settings;
mod texture_cache;
mod torrent_library;

pub use app_window::AppWindow;

use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, RwLock};
use std::thread;

use eframe::egui;
use futures::StreamExt;

use crate::agent_control::{wire::ErrorCode as AgentError, AgentSession, LibraryChanges};
use crate::app::AppConfig;
use crate::clipboard_listener::{spawn_clipboard_watcher, ClipboardEvent};
use crate::db::{
    Database, FileDownloadStore, ImageLocalPathUpdate, NumberField, QueryCancellation,
};
use crate::fs::StructuredDirectoryStrategy;
use crate::models::{
    DateBrowseDirection, DateGroupCursor, DateGroupPage, DeleteMode, SearchCursor,
    SearchImageResult, SearchQuery, SearchResultPage, TorrentFacet, TorrentQuery, UrlQueueReport,
};
use crate::scraper::extensions::{manager::ExtensionManager, settings::SettingsCatalog};
use crate::services::url_queue::{self, QueueJob};
use crate::services::{
    ContentDownloadService, SearchService, SettingsService, StorageSettings, UrlQueueService,
};
use crate::ui::{
    ConsoleUi, ImageAccessAction, QueueProgress, SearchRefresh, UiBackend, UiCommand, UiLog,
};
use crate::AppResult;
use background_executor::{shared_async_runtime, spawn_background};
use coalescing_worker::CoalescingWorker;
use queue_snapshots::{QueueSnapshots, SnapshotRequest};

const SQL_QUERY_ROW_LIMIT: usize = 2_000;
const SQL_QUERY_COLUMN_LIMIT: usize = 256;
const SQL_QUERY_CELL_BYTE_LIMIT: usize = 64 * 1024;
const SQL_QUERY_TOTAL_BYTE_LIMIT: usize = 8 * 1024 * 1024;
const SQL_CELL_TRUNCATED_SUFFIX: &str = "... [truncated]";
const UI_RESULT_CHANNEL_CAPACITY: usize = 16;

// ── EguiBackend ───────────────────────────────────────────────────────────────

/// The native desktop UI backend, implemented with egui/eframe.
pub struct EguiBackend;

impl UiBackend for EguiBackend {
    fn run(&self, config: AppConfig) -> AppResult<()> {
        let options = icon::native_options();
        eframe::run_native(
            "ArchiveSift",
            options,
            Box::new(move |cc| {
                Ok(Box::new(DesktopSession::start(
                    config.clone(),
                    cc.egui_ctx.clone(),
                )))
            }),
        )
        .map_err(|error| error.to_string().into())
    }
}

struct StartupData {
    queue: Arc<UrlQueueService>,
    extensions: ExtensionManager,
    database_exists: bool,
    warning: Option<String>,
}

impl StartupData {
    fn prepare(config: &AppConfig, queue: UrlQueueService, extensions: ExtensionManager) -> Self {
        extensions
            .provider()
            .configure_settings(config.extension_settings.clone());
        let database_exists = std::path::Path::new(&config.database_path).is_file();
        let database = Database::new(&config.database_path);
        let warning = queue
            .prune_processed(&database)
            .err()
            .map(|error| error.to_string());
        Self {
            queue: Arc::new(queue),
            extensions,
            database_exists,
            warning,
        }
    }
}

#[cfg(test)]
fn test_extensions(
    root: &std::path::Path,
    registry: crate::scraper::ScraperRegistry,
) -> ExtensionManager {
    ExtensionManager::new(
        root.join("plugins"),
        crate::scraper::RegistryProvider::new(registry),
    )
}

enum DesktopSession {
    Starting {
        config: Box<AppConfig>,
        result: mpsc::Receiver<Result<StartupData, String>>,
    },
    Ready(Box<DesktopApp>),
    Failed(String),
}

impl DesktopSession {
    fn start(config: AppConfig, ctx: egui::Context) -> Self {
        appearance::apply(&ctx, config.appearance);
        let (sender, result) = repainting_channel(&ctx, 1);
        let worker_config = config.clone();
        match spawn_background(move || {
            let result = UrlQueueService::try_new().map(|queue| {
                let extensions = crate::scraper::extensions::manager::global_manager().clone();
                StartupData::prepare(&worker_config, queue, extensions)
            });
            let _ = sender.send(result.map_err(|error| error.to_string()));
        }) {
            Ok(()) => Self::Starting {
                config: Box::new(config),
                result,
            },
            Err(error) => Self::Failed(error),
        }
    }
    fn render(&mut self, ctx: &egui::Context) {
        if let Self::Starting { config, result } = self {
            match result.try_recv() {
                Ok(Ok(startup)) => {
                    *self = Self::Ready(Box::new(DesktopApp::from_startup(
                        config.as_ref().clone(),
                        ctx.clone(),
                        startup,
                    )));
                }
                Ok(Err(error)) => *self = Self::Failed(error),
                Err(mpsc::TryRecvError::Disconnected) => {
                    *self = Self::Failed("The startup worker stopped.".into());
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        match self {
            Self::Ready(app) => app.update_ui(ctx),
            Self::Starting { .. } => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Opening ArchiveSift…");
                    });
                });
            }
            Self::Failed(error) => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.heading("Could not open ArchiveSift");
                    ui.label(error.as_str());
                });
            }
        }
    }
}

impl eframe::App for DesktopSession {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render(ctx);
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum SuggestionKind {
    Tag,
    Actor,
    Category,
    Studio,
    Creator,
    Torrent(TorrentFacet),
}

impl SuggestionKind {
    fn database_kind(self) -> &'static str {
        match self {
            Self::Tag => "tag",
            Self::Actor => "actor",
            Self::Category => "category",
            Self::Studio => "studio",
            Self::Creator => "creator",
            Self::Torrent(facet) => facet.kind(),
        }
    }
}

struct SuggestionJob {
    database_path: String,
    query: String,
    kind: SuggestionKind,
    credit_generation: u64,
}

struct SearchMutationResult {
    results: Vec<SearchImageResult>,
    next_cursor: Option<SearchCursor>,
    replace: bool,
}

const METADATA_PENDING_LIMIT: usize = 512;

struct MetadataJob {
    database_path: String,
    seq: u64,
    image_ids: Vec<i64>,
    cancellation: QueryCancellation,
}

fn coalesce_metadata(
    previous: Option<MetadataJob>,
    mut job: MetadataJob,
) -> (MetadataJob, Vec<i64>) {
    if let Some(previous) = previous {
        if previous.seq == job.seq && previous.database_path == job.database_path {
            job.image_ids.extend(previous.image_ids);
        }
    }
    let mut unique = std::collections::HashSet::new();
    job.image_ids.retain(|id| unique.insert(*id));
    let rejected = if job.image_ids.len() > METADATA_PENDING_LIMIT {
        job.image_ids.split_off(METADATA_PENDING_LIMIT)
    } else {
        Vec::new()
    };
    (job, rejected)
}

fn metadata_worker(tx: &RepaintingSender<WorkerState>) -> CoalescingWorker<(), MetadataJob> {
    let tx = tx.clone();
    CoalescingWorker::new(move |job: MetadataJob| {
        if job.cancellation.is_cancelled() {
            return;
        }
        let result = Database::new(&job.database_path)
            .search_images_by_ids_cancellable(&job.image_ids, &job.cancellation)
            .map_err(|error| error.to_string());
        if job.cancellation.is_cancelled() {
            return;
        }
        let _ = tx.send(WorkerState::SearchMetadataLoaded {
            cancellation: job.cancellation,
            database_path: job.database_path,
            seq: job.seq,
            requested_ids: job.image_ids,
            result,
        });
    })
}

// ── DesktopApp (eframe::App implementation) ───────────────────────────────────

struct DesktopApp {
    window: AppWindow,
    queue_service: Arc<UrlQueueService>,
    queue_snapshots: Option<QueueSnapshots>,
    worker_running: bool,
    queue_restart_requested: bool,
    state_rx: mpsc::Receiver<WorkerState>,
    state_tx: RepaintingSender<WorkerState>,
    suggestion_worker: CoalescingWorker<SuggestionKind, SuggestionJob>,
    search_cancellation: Option<(u64, QueryCancellation)>,
    metadata_worker: CoalescingWorker<(), MetadataJob>,
    metadata_generation: Option<(String, u64, QueryCancellation)>,
    repaint_context: egui::Context,
    /// Created on demand when clipboard monitoring is enabled.
    clipboard_rx: Option<mpsc::Receiver<ClipboardEvent>>,
    /// Live preset tags/categories shared with the running queue processor.
    /// Updated by the UI whenever the user changes the preset fields.
    live_presets: Arc<RwLock<LivePresets>>,
    agent_session: Option<AgentSession>,
    agent_epoch: u64,
    agent_starting: bool,
    agent_profile: PathBuf,
    agent_result_tx: RepaintingSender<AgentStartResult>,
    agent_result_rx: mpsc::Receiver<AgentStartResult>,
}

fn mcp_connection_config(profile: &std::path::Path) -> String {
    let adapter = std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.parent().map(|parent| {
                parent.join(if cfg!(windows) {
                    "archive-sift-mcp.exe"
                } else {
                    "archive-sift-mcp"
                })
            })
        })
        .unwrap_or_else(|| PathBuf::from("archive-sift-mcp"));
    let profile = if profile.is_absolute() {
        profile.to_owned()
    } else {
        std::env::current_dir().unwrap_or_default().join(profile)
    };
    serde_json::to_string_pretty(&serde_json::json!({"mcpServers":{"archivesift":{"command":adapter,"args":["--config",profile]}}})).unwrap()
}

struct AgentStartResult {
    epoch: u64,
    result: Result<(AgentSession, zeroize::Zeroizing<String>), AgentError>,
}

struct RepaintingSender<T> {
    sender: mpsc::SyncSender<T>,
    repaint_context: egui::Context,
}

fn repainting_channel<T>(
    repaint_context: &egui::Context,
    capacity: usize,
) -> (RepaintingSender<T>, mpsc::Receiver<T>) {
    let (sender, receiver) = mpsc::sync_channel(capacity.max(1));
    (
        RepaintingSender {
            sender,
            repaint_context: repaint_context.clone(),
        },
        receiver,
    )
}

impl<T> Clone for RepaintingSender<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            repaint_context: self.repaint_context.clone(),
        }
    }
}

impl<T> RepaintingSender<T> {
    fn send(&self, value: T) -> Result<(), mpsc::SendError<T>> {
        self.sender.send(value)?;
        self.repaint_context.request_repaint();
        Ok(())
    }
}

fn background_poll_delay(
    queue_worker_running: bool,
    queue_paused: bool,
) -> Option<std::time::Duration> {
    (queue_worker_running && !queue_paused).then(|| std::time::Duration::from_millis(100))
}

fn try_start_import(import_running: &mut bool) -> bool {
    if *import_running {
        return false;
    }
    *import_running = true;
    true
}

fn clipboard_event_channel(repaint_context: &egui::Context) -> mpsc::Receiver<ClipboardEvent> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let repaint_context = repaint_context.clone();
    spawn_clipboard_watcher(sender, move || repaint_context.request_repaint());
    receiver
}

/// Preset tags and categories that the queue processor reads live for each content item,
/// so changes made in the UI take effect without restarting the processor.
#[derive(Clone, Default)]
pub(crate) struct LivePresets {
    pub tags: String,
    pub categories: String,
}

fn suggestion_worker(
    state_tx: &RepaintingSender<WorkerState>,
) -> CoalescingWorker<SuggestionKind, SuggestionJob> {
    let suggestion_tx = state_tx.clone();
    CoalescingWorker::new(move |job: SuggestionJob| {
        let database_path = job.database_path.clone();
        let results =
            run_suggestions(job.database_path, job.kind, job.query.clone()).unwrap_or_default();
        let state = match job.kind {
            SuggestionKind::Tag => WorkerState::TagSuggestions {
                query: job.query,
                results,
            },
            SuggestionKind::Actor => WorkerState::ActorSuggestions {
                database_path,
                generation: job.credit_generation,
                query: job.query,
                results,
            },
            SuggestionKind::Category => WorkerState::CategorySuggestions {
                query: job.query,
                results,
            },
            SuggestionKind::Studio => WorkerState::StudioSuggestions {
                query: job.query,
                results,
            },
            SuggestionKind::Creator => WorkerState::CreatorSuggestions {
                database_path,
                generation: job.credit_generation,
                query: job.query,
                results,
            },
            SuggestionKind::Torrent(facet) => WorkerState::TorrentFacetSuggestions {
                database_path,
                facet,
                query: job.query,
                results,
            },
        };
        let _ = suggestion_tx.send(state);
    })
}

impl DesktopApp {
    #[cfg(test)]
    fn new(
        config: AppConfig,
        repaint_context: egui::Context,
        root: &std::path::Path,
        registry: crate::scraper::ScraperRegistry,
    ) -> Self {
        let extensions = test_extensions(root, registry);
        let queue = UrlQueueService::with_provider_and_queue_path(
            extensions.provider().clone(),
            root.join("queue.sqlite3"),
        );
        let startup = StartupData::prepare(&config, queue, extensions);
        let mut app = Self::from_startup(config, repaint_context, startup);
        // Most controller tests use a deterministic fixture snapshot.
        app.queue_snapshots = None;
        app
    }

    fn from_startup(
        config: AppConfig,
        repaint_context: egui::Context,
        startup: StartupData,
    ) -> Self {
        let (agent_result_tx, agent_result_rx) = repainting_channel(&repaint_context, 1);
        let (state_tx, state_rx) = repainting_channel(&repaint_context, UI_RESULT_CHANNEL_CAPACITY);
        let suggestion_worker = suggestion_worker(&state_tx);

        let live_presets = Arc::new(RwLock::new(LivePresets {
            tags: config.preset_tags.clone(),
            categories: config.preset_categories.clone(),
        }));

        // Destination setup lives in the Scrape tab. Keep Search, SQL and
        // Extensions accessible even before a download folder is configured.
        let clipboard_rx = config
            .clipboard_listener_enabled
            .then(|| clipboard_event_channel(&repaint_context));
        let recover = config.has_download_folder() && startup.database_exists;
        let mut window = AppWindow::new(
            config,
            UiLog::default(),
            Arc::clone(&live_presets),
            startup.extensions,
        );
        let startup_args = std::env::args_os().skip(1).collect::<Vec<_>>();
        if startup_args.len() == 2 && startup_args[0] == "--install-extension" {
            window.review_extension(&repaint_context, PathBuf::from(&startup_args[1]));
        }

        let metadata_worker = metadata_worker(&state_tx);
        let mut app = Self {
            window,
            queue_service: startup.queue,
            queue_snapshots: Some(QueueSnapshots::new(repaint_context.clone())),
            worker_running: false,
            queue_restart_requested: false,
            state_rx,
            state_tx,
            suggestion_worker,
            metadata_worker,
            metadata_generation: None,
            search_cancellation: None,
            repaint_context,
            clipboard_rx,
            live_presets,
            agent_session: None,
            agent_epoch: 0,
            agent_starting: false,
            agent_profile: AppConfig::config_path().to_owned(),
            agent_result_tx,
            agent_result_rx,
        };

        if let Some(error) = startup.warning {
            app.window
                .log
                .push(format!("Could not reconcile saved queue entries: {error}"));
        }
        if startup.database_exists {
            app.start_numeric_index(
                &app.window.config.database_path,
                NumberField::BLADE_FIELDS.into(),
            );
        }

        if recover {
            app.window.recover_torrent_operations(&app.repaint_context);
        }

        app
    }

    fn start_blade_index(&self) {
        let path = &self.window.config.database_path;
        if std::path::Path::new(path).is_file() {
            self.start_numeric_index(path, NumberField::BLADE_FIELDS.into());
        }
    }

    fn start_numeric_index(&self, database_path: &str, fields: Vec<NumberField>) {
        if fields.is_empty() {
            return;
        }
        let database = Database::new(database_path);
        let Some(backfill) = database.reserve_number_backfill(fields) else {
            return;
        };
        let log = self.window.log.clone();
        if let Err(error) = spawn_background(move || {
            if let Err(error) = backfill.run() {
                log.push(format!("Could not build the numeric search index: {error}"));
            }
        }) {
            self.window.log.push(error);
        }
    }

    fn set_agent_access(&mut self, enabled: bool, allow_downloads: bool, rotate: bool) {
        self.agent_epoch = self.agent_epoch.wrapping_add(1);
        if enabled && self.window.storage_settings_applying() {
            self.close_agent_session();
            self.window.agent_access.failed(
                "Wait for storage settings to finish applying before enabling agent access.",
            );
            return;
        }
        self.window.agent_access.enabled = enabled;
        self.window.agent_access.downloads = enabled && allow_downloads;
        if !enabled {
            self.close_agent_session();
            self.window.agent_access.disabled();
            return;
        }
        if rotate {
            self.close_agent_session();
        }
        if let Some(session) = &self.agent_session {
            session.service().set_download_permission(allow_downloads);
            self.window.agent_access.busy = false;
            return;
        }
        self.window.agent_access.library_edits = false;
        self.window.agent_access.busy = true;
        if self.agent_starting {
            return;
        }
        self.agent_starting = true;
        let epoch = self.agent_epoch;
        let tx = self.agent_result_tx.clone();
        let config = self.window.config.clone();
        let profile = self.agent_profile.clone();
        let queue = Arc::clone(&self.queue_service);
        let log = self.window.log.clone();
        let context = self.repaint_context.clone();
        let wake = Arc::new(move || context.request_repaint());
        if let Err(error) = spawn_background(move || {
            let result = AgentSession::start(config, queue, &profile, log, wake);
            let _ = tx.send(AgentStartResult { epoch, result });
        }) {
            self.agent_starting = false;
            self.window.agent_access.failed(&error);
        }
    }

    fn close_agent_session(&mut self) {
        if let Some(session) = self.agent_session.take() {
            let service = session.service();
            service.disable();
            if service.bound_to(&self.window.config) {
                self.apply_agent_library_changes(service.take_library_changes());
            }
        }
    }

    fn set_agent_library_edit_permission(&mut self, allowed: bool) {
        self.window.agent_access.library_edits = false;
        if let Some(session) = &self.agent_session {
            let service = session.service();
            if service.bound_to(&self.window.config) && !self.window.storage_settings_applying() {
                service.set_library_edit_permission(allowed);
                self.window.agent_access.library_edits = service.allow_library_edits();
            }
        }
    }

    fn poll_agent_access(&mut self) {
        if self
            .agent_session
            .as_ref()
            .is_some_and(|session| !session.service().enabled())
        {
            self.set_agent_access(false, false, false);
            self.window.agent_access.message =
                Some("The local agent listener stopped. Enable access again to reconnect.".into());
        }
        if self
            .agent_session
            .as_ref()
            .is_some_and(|session| !session.service().bound_to(&self.window.config))
        {
            self.set_agent_access(false, false, false);
            self.window.agent_access.message=Some("Library or destination changed. Enable agent access again to use the new storage settings.".into());
        }
        while let Ok(started) = self.agent_result_rx.try_recv() {
            self.agent_starting = false;
            if started.epoch != self.agent_epoch || !self.window.agent_access.enabled {
                drop(started);
                if self.window.agent_access.enabled {
                    self.set_agent_access(true, self.window.agent_access.downloads, false);
                }
                continue;
            }
            match started.result {
                Ok((session, secret)) if session.service().bound_to(&self.window.config) => {
                    session
                        .service()
                        .activate(self.window.agent_access.downloads);
                    self.window
                        .agent_access
                        .installed(secret, mcp_connection_config(&self.agent_profile));
                    self.window
                        .log
                        .push("Local agent access enabled for this application session.");
                    self.agent_session = Some(session);
                }
                Ok(_) => self.window.agent_access.failed(
                    "Storage settings changed while agent access was starting. Enable it again.",
                ),
                Err(error) => self.window.agent_access.failed(error.message()),
            }
        }
        let (process, changes) = if let Some(session) = &self.agent_session {
            self.window.agent_access.requests = session.service().request_count();
            (
                session.service().take_processor_request(),
                session.service().take_library_changes(),
            )
        } else {
            (false, LibraryChanges::default())
        };
        self.apply_agent_library_changes(changes);
        if process {
            self.start_processor_if_needed(self.window.config.clone());
        }
    }

    fn apply_agent_library_changes(&mut self, changes: LibraryChanges) {
        if changes.is_empty() {
            return;
        }
        let interrupted_search = if changes.overflowed || !changes.ratings.is_empty() {
            self.cancel_metadata();
            self.cancel_image_search()
        } else {
            false
        };
        self.window
            .apply_agent_library_changes(changes, interrupted_search);
    }

    fn enqueue_manual_url(&mut self, config: AppConfig) {
        if !config.has_download_folder() {
            self.window.error = Some("Select a download directory to enable scraping.".to_string());
            return;
        }
        self.window.error = None;
        let settings = SettingsService::new();
        let mut config = config;
        let active_folder = config.download_folder.clone();
        settings.set_active_download_dir(&mut config, active_folder);
        self.revoke_agent_for_storage_change(&config);
        let _ = config.save();
        self.window.config = config.clone();

        let database = Database::new(&config.database_path);
        match self
            .queue_service
            .enqueue_urls(&database, vec![config.source_url.clone()])
        {
            Ok(report) => {
                let window = &mut self.window;
                window.apply_queue_report(&report, "Manual queue");
                self.start_processor_if_needed(config);
            }
            Err(error) => {
                let window = &mut self.window;
                window.error = Some(error.to_string());
                window
                    .log
                    .push(format!("Failed to queue manual URL: {}", error));
            }
        }
    }

    fn enqueue_collection_images(&mut self, url: String) -> Result<(), String> {
        let added = self
            .queue_service
            .enqueue_image_repair(&url)
            .map_err(|error| error.to_string())?;
        self.window.download_status.queued(url);
        if added {
            self.window.log.push("Collection image download queued.");
        }
        self.start_processor_if_needed(self.window.config.clone());
        Ok(())
    }

    fn load_image_access(&mut self, change: Option<(String, String, ImageAccessAction)>) {
        let database_path = self.window.config.database_path.clone();
        let rejected_database = database_path.clone();
        let queue = self.queue_service.clone();
        let tx = self.state_tx.clone();
        let can_retry =
            self.window.config.has_download_folder() && !self.window.storage_settings_applying();
        if let Err(error) = spawn_background(move || {
            let db = Database::new(&database_path);
            let mut queued = Vec::new();
            let result = (|| -> AppResult<Option<String>> {
                db.initialize()?;
                let registry = queue.registry();
                let Some((extension_id, origin, action)) = change else {
                    db.seed_legacy_image_access(&registry)?;
                    return Ok(None);
                };
                match action {
                    ImageAccessAction::Revoke => {
                        db.set_image_origin_grant(&extension_id, &origin, false)?;
                        return Ok(Some("Image host permission revoked.".into()));
                    }
                    ImageAccessAction::ApproveAndRetry | ImageAccessAction::Retry if !can_retry => {
                        return Err("Select a download directory before retrying images.".into());
                    }
                    ImageAccessAction::ApproveAndRetry => {
                        db.set_image_origin_grant(&extension_id, &origin, true)?;
                    }
                    ImageAccessAction::Retry => {}
                }
                let pages = db.image_origin_cards(&extension_id, &origin)?;
                let mut unavailable = 0;
                let mut already_queued = 0;
                for url in pages {
                    if registry
                        .scraper_for_url(&url)
                        .and_then(|scraper| scraper.extension_id())
                        != Some(extension_id.as_str())
                    {
                        unavailable += 1;
                        continue;
                    }
                    if queue.enqueue_image_repair(&url)? {
                        queued.push(url);
                    } else {
                        already_queued += 1;
                    }
                }
                Ok(Some(format!("Queued {} cards. {already_queued} already queued. {unavailable} require the matching extension.", queued.len())))
            })();
            let (result, message) = match result {
                Ok(message) => (
                    db.image_access_groups().map_err(|error| error.to_string()),
                    message,
                ),
                Err(error) => (Err(error.to_string()), None),
            };
            let _ = tx.send(WorkerState::ImageAccessLoaded {
                database_path,
                result,
                queued,
                message,
            });
        }) {
            self.window
                .image_access
                .finish(&rejected_database, Err(error), None);
        }
    }

    fn find_saved_collection(&mut self, url: String) {
        let database_path = self.window.config.database_path.clone();
        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let result = Database::new(&database_path)
                .saved_page_location(&url)
                .map_err(|error| error.to_string())
                .and_then(|page| {
                    page.map(|(_, _, saved_url)| saved_url).ok_or_else(|| {
                        "Save this collection before downloading missing images.".into()
                    })
                });
            let _ = state_tx.send(WorkerState::SavedCollectionFound {
                database_path,
                result,
            });
        }) {
            self.window.error = Some(error);
        }
    }

    fn import_torrent_file(&mut self, url: String, file: std::path::PathBuf) {
        if self.window.storage_settings_applying() || !self.window.config.has_download_folder() {
            return;
        }
        let database_path = self.window.config.database_path.clone();
        let base_dir = self.window.config.effective_download_dir();
        let queue = Arc::clone(&self.queue_service);
        let tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let library = crate::services::torrent_library::TorrentLibrary::new(
                Database::new(&database_path),
                &base_dir,
            );
            let result = library
                .import_torrent(&queue.registry(), &url, &file)
                .and_then(|_| {
                    queue.finish_imported_torrent(&url)?;
                    Ok(())
                })
                .map_err(|error| error.to_string());
            let _ = tx.send(WorkerState::TorrentImported {
                database_path,
                result,
            });
        }) {
            self.window.torrent_import_finished(Err(error));
        }
    }

    fn queue_missing_torrent_files(&mut self, query: TorrentQuery, limit: usize) {
        if !self.window.begin_torrent_batch() {
            return;
        }
        let database = Database::new(&self.window.config.database_path);
        let root = self.window.config.effective_download_dir();
        let queue = Arc::clone(&self.queue_service);
        let tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let mut queued = 0;
            let error = database
                .visit_missing_torrent_batches(query, &root, |urls| {
                    queued += queue.enqueue_torrent_downloads(urls, limit - queued)?;
                    Ok(queued < limit)
                })
                .err()
                .map(|error| error.to_string());
            let _ = tx.send(WorkerState::TorrentBatchQueued {
                limit,
                queued,
                error,
            });
        }) {
            self.window.finish_torrent_batch(limit, Err(error));
        }
    }

    fn start_import_url_file(&mut self, file_path: String) {
        let window = &mut self.window;
        if !window.config.has_download_folder() {
            window.error = Some("Select a download directory to enable scraping.".to_string());
            return;
        }
        if !try_start_import(&mut window.import_running) {
            window.log.push("A URL-file import is already running.");
            return;
        }

        window.error = None;
        window.queue_status = Some(format!("Importing {} in the background…", file_path));
        window.log.push(format!("Import started: {}", file_path));

        let database_path = window.config.database_path.clone();
        let retain_processed_decisions = !window.config.skip_downloaded;
        let state_tx = self.state_tx.clone();
        let queue_service = Arc::clone(&self.queue_service);
        let _ = spawn_import_worker(
            queue_service,
            database_path,
            file_path,
            retain_processed_decisions,
            move |file_path, result| {
                let _ = state_tx.send(WorkerState::ImportFinished { file_path, result });
            },
        );
    }

    fn set_active_download_folder(&mut self, folder: String) {
        let settings = SettingsService::new();
        let mut config = self.window.config.clone();
        settings.set_active_download_dir(&mut config, &folder);
        self.revoke_agent_for_storage_change(&config);
        self.window.config = config;
        if let Err(error) = self.window.config.save() {
            self.window.error = Some(error.to_string());
            self.window
                .log
                .push(format!("Failed to save download folder history: {}", error));
        }
    }

    fn revoke_agent_for_storage_change(&mut self, config: &AppConfig) {
        let current = &self.window.config;
        if self.window.agent_access.enabled
            && (current.database_path != config.database_path
                || current.effective_download_dir() != config.effective_download_dir())
        {
            self.set_agent_access(false, false, false);
        }
    }

    fn start_storage_settings(&mut self, settings: StorageSettings, config_path: PathBuf) {
        if self.window.storage_settings_applying() {
            return;
        }
        if self.worker_running || self.window.storage_settings_busy() {
            self.window.storage_settings_failed(
                "Wait for active operations to finish before changing storage settings."
                    .to_string(),
            );
            return;
        }
        self.set_agent_access(false, false, false);
        self.window.begin_storage_settings();
        let config = self.window.config.clone();
        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let result = SettingsService::new()
                .apply_storage_settings(&config, &settings, &config_path)
                .map_err(|error| error.to_string());
            let _ = state_tx.send(WorkerState::StorageSettingsApplied(result));
        }) {
            self.window.storage_settings_failed(error);
        }
    }

    fn finish_storage_settings(&mut self, result: Result<AppConfig, String>) {
        match result {
            Ok(config) => {
                self.set_agent_access(false, false, false);
                if let Ok(mut presets) = self.live_presets.write() {
                    presets.tags = config.preset_tags.clone();
                    presets.categories = config.preset_categories.clone();
                }
                if config.clipboard_listener_enabled && self.clipboard_rx.is_none() {
                    self.clipboard_rx = Some(clipboard_event_channel(&self.repaint_context));
                }
                if !config.clipboard_listener_enabled {
                    self.clipboard_rx = None;
                }
                self.cancel_image_search();
                // Old metadata and suggestion jobs must never populate the new
                // library, even if their database IDs happen to match.
                let (state_tx, state_rx) =
                    repainting_channel(&self.repaint_context, UI_RESULT_CHANNEL_CAPACITY);
                self.suggestion_worker = suggestion_worker(&state_tx);
                self.cancel_metadata();
                self.metadata_worker = metadata_worker(&state_tx);
                self.state_tx = state_tx;
                self.state_rx = state_rx;
                let log = self.window.log.clone();
                log.push("Storage settings saved and applied.");
                self.window.apply_storage_config(config);
                self.start_blade_index();
                self.window
                    .extensions
                    .provider()
                    .configure_settings(self.window.config.extension_settings.clone());
            }
            Err(error) => {
                self.window
                    .log
                    .push(format!("Could not apply storage settings: {error}"));
                self.window.storage_settings_failed(error);
            }
        }
    }

    fn set_clipboard_listener_enabled(&mut self, enabled: bool) {
        let window = &mut self.window;
        window.config.clipboard_listener_enabled = enabled;
        if let Err(error) = window.config.save() {
            window.error = Some(error.to_string());
            window.log.push(format!(
                "Failed to save clipboard listener setting: {}",
                error
            ));
            return;
        }
        // Start the watcher on-demand if it was never spawned (e.g. launched in Manual mode).
        if enabled && self.clipboard_rx.is_none() {
            self.clipboard_rx = Some(clipboard_event_channel(&self.repaint_context));
        }
        window.log.push(if enabled {
            "Clipboard listener enabled."
        } else {
            "Clipboard listener disabled."
        });
    }

    fn start_full_configuration(
        &mut self,
        document: Option<(serde_json::Value, serde_json::Value)>,
        config_path: PathBuf,
    ) {
        let extension_root = self.window.extensions.root().to_owned();
        self.start_configuration_job(document, config_path, move || {
            SettingsCatalog::discover(&extension_root)
        });
    }

    fn start_configuration_job(
        &mut self,
        document: Option<(serde_json::Value, serde_json::Value)>,
        config_path: PathBuf,
        load_catalog: impl FnOnce() -> SettingsCatalog + Send + 'static,
    ) {
        if self.window.storage_settings_applying() {
            return;
        }
        if self.worker_running || self.window.storage_settings_busy() {
            self.window.storage_settings_failed(
                "Wait for active operations to finish before applying configuration.".into(),
            );
            return;
        }
        if document.as_ref().is_some_and(|(_, expected)| {
            serde_json::to_value(&self.window.config).ok().as_ref() != Some(expected)
        }) {
            self.window.storage_settings_failed(
                "Settings changed while the document was open. Reload before saving.".into(),
            );
            return;
        }
        self.set_agent_access(false, false, false);
        self.window.begin_storage_settings();
        let current = self.window.config.clone();
        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let result = (|| -> AppResult<AppConfig> {
                let catalog = load_catalog();
                let (current, value) = if let Some((value, _)) = document {
                    (current, value)
                } else {
                    let raw = std::fs::read_to_string(&config_path)?;
                    let raw = crate::services::configuration::parse_json(&raw)?;
                    crate::services::configuration::validate(&raw, &catalog).map_err(|errors| {
                        errors
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("\n")
                    })?;
                    let saved = AppConfig::load_from(&config_path)?;
                    let value = crate::services::configuration::document(&saved, &catalog)?;
                    (saved, value)
                };
                SettingsService::new().apply_configuration(&current, &value, &catalog, &config_path)
            })()
            .map_err(|e| e.to_string());
            let _ = state_tx.send(WorkerState::StorageSettingsApplied(result));
        }) {
            self.window.storage_settings_failed(error);
        }
    }

    fn handle_clipboard_events(&mut self) {
        let rx = match &self.clipboard_rx {
            Some(rx) => rx,
            None => return,
        };

        let window = &mut self.window;

        if !window.config.clipboard_listener_enabled
            || !window.config.has_download_folder()
            || window.storage_settings_applying()
        {
            while rx.try_recv().is_ok() {}
            return;
        }

        let mut to_process: Vec<ClipboardEvent> = Vec::new();
        while let Ok(event) = rx.try_recv() {
            to_process.push(event);
        }

        let config = window.config.clone();
        for event in to_process {
            match event {
                ClipboardEvent::Text(text) => {
                    // Pre-extract URL candidates; if none found, skip silently.
                    let candidates = url_queue::extract_candidate_urls(&text);
                    if candidates.is_empty() {
                        continue;
                    }

                    let database = Database::new(&config.database_path);
                    match self.queue_service.enqueue_urls(&database, candidates) {
                        Ok(report) => {
                            let window = &mut self.window;
                            window.apply_queue_report(&report, "Clipboard");
                            if report.queued_successfully > 0 {
                                let cfg = window.config.clone();
                                self.start_processor_if_needed(cfg);
                            }
                        }
                        Err(error) => {
                            let window = &mut self.window;
                            window
                                .log
                                .push(format!("Clipboard processing failed: {}", error));
                        }
                    }
                }
                ClipboardEvent::Error(error) => {
                    let window = &mut self.window;
                    window.log.push(error);
                }
            }
        }
    }

    fn start_search(
        &mut self,
        database_path: String,
        query: SearchQuery,
        seq: u64,
        cursor: Option<SearchCursor>,
        append: bool,
    ) {
        self.cancel_metadata();
        self.cancel_image_search();
        self.start_numeric_index(&database_path, NumberField::for_query(&query));
        let window = &mut self.window;
        window.running = true;
        window.error = None;

        let cancellation = QueryCancellation::default();
        self.search_cancellation = Some((seq, cancellation.clone()));
        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let result = run_search_page_job(database_path, query, cursor, &cancellation);
            let worker_state = match result {
                Ok(results) => WorkerState::SearchFinished {
                    seq,
                    append,
                    result: Ok(results),
                },
                Err(error) => WorkerState::SearchFinished {
                    seq,
                    append,
                    result: Err(error.to_string()),
                },
            };
            let _ = state_tx.send(worker_state);
        }) {
            self.search_cancellation = None;
            self.window.running = false;
            self.window.error = Some(error);
        }
    }

    fn start_search_recent_pages(
        &mut self,
        database_path: String,
        page_limit: usize,
        seq: u64,
        cursor: Option<SearchCursor>,
        append: bool,
    ) {
        self.cancel_metadata();
        self.cancel_image_search();
        let window = &mut self.window;
        window.running = true;
        window.error = None;
        let cancellation = QueryCancellation::default();
        self.search_cancellation = Some((seq, cancellation.clone()));

        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let result = run_search_recent_pages(database_path, page_limit, cursor, &cancellation);
            let worker_state = match result {
                Ok(page) => WorkerState::SearchFinished {
                    seq,
                    append,
                    result: Ok(page),
                },
                Err(error) => WorkerState::SearchFinished {
                    seq,
                    append,
                    result: Err(error.to_string()),
                },
            };
            let _ = state_tx.send(worker_state);
        }) {
            self.search_cancellation = None;
            self.window.running = false;
            self.window.error = Some(error);
        }
    }

    fn refresh_current_search(&mut self) {
        self.cancel_metadata();
        self.cancel_image_search();
        let window = &mut self.window;
        let service = SearchService::new(Database::new(&window.config.database_path));
        let seq = window.search_seq;
        let limit = window.take_search_refresh_limit();
        let refresh = window.search_refresh();
        let cancellation = QueryCancellation::default();
        self.search_cancellation = Some((seq, cancellation.clone()));
        let state_tx = self.state_tx.clone();
        window.running = true;
        if let Err(error) = spawn_background(move || {
            let result = reload_search_window(&service, &refresh, limit, &cancellation)
                .map_err(|error| error.to_string());
            let _ = state_tx.send(WorkerState::SearchRefreshed { seq, result });
        }) {
            self.search_cancellation = None;
            window.running = false;
            window.log.push(error);
        }
    }

    fn cancel_image_search(&mut self) -> bool {
        self.search_cancellation
            .take()
            .is_some_and(|(seq, cancellation)| {
                cancellation.cancel();
                seq == self.window.search_seq
            })
    }

    fn start_tag_suggestions(&mut self, database_path: String, query: String) {
        self.suggestion_worker.submit(
            SuggestionKind::Tag,
            SuggestionJob {
                database_path,
                query,
                kind: SuggestionKind::Tag,
                credit_generation: 0,
            },
        );
    }

    fn start_actor_suggestions(&mut self, database_path: String, query: String) {
        self.suggestion_worker.submit(
            SuggestionKind::Actor,
            SuggestionJob {
                database_path,
                query,
                kind: SuggestionKind::Actor,
                credit_generation: self.window.credit_suggestion_generation,
            },
        );
    }

    fn start_category_suggestions(&mut self, database_path: String, query: String) {
        self.suggestion_worker.submit(
            SuggestionKind::Category,
            SuggestionJob {
                database_path,
                query,
                kind: SuggestionKind::Category,
                credit_generation: 0,
            },
        );
    }

    fn start_studio_suggestions(&mut self, database_path: String, query: String) {
        self.suggestion_worker.submit(
            SuggestionKind::Studio,
            SuggestionJob {
                database_path,
                query,
                kind: SuggestionKind::Studio,
                credit_generation: 0,
            },
        );
    }

    fn start_creator_suggestions(&mut self, database_path: String, query: String) {
        self.suggestion_worker.submit(
            SuggestionKind::Creator,
            SuggestionJob {
                database_path,
                query,
                kind: SuggestionKind::Creator,
                credit_generation: self.window.credit_suggestion_generation,
            },
        );
    }

    fn cancel_metadata(&mut self) {
        if let Some((_, _, cancellation)) = self.metadata_generation.take() {
            cancellation.cancel();
        }
        self.window.release_metadata_requests();
    }

    fn start_search_metadata(&mut self, database_path: String, seq: u64, image_ids: Vec<i64>) {
        if seq != self.window.search_seq || database_path != self.window.config.database_path {
            return;
        }
        if !self
            .metadata_generation
            .as_ref()
            .is_some_and(|(db, generation, _)| db == &database_path && *generation == seq)
        {
            self.cancel_metadata();
            self.metadata_generation =
                Some((database_path.clone(), seq, QueryCancellation::default()));
        }
        let cancellation = self.metadata_generation.as_ref().unwrap().2.clone();
        let job = MetadataJob {
            database_path,
            seq,
            image_ids,
            cancellation,
        };
        let rejected = self
            .metadata_worker
            .submit_update((), |previous| coalesce_metadata(previous, job));
        // Dropped requests can be retried as soon as their images are visible.
        self.window.apply_hydrated_results(&rejected, Vec::new());
    }

    fn start_metadata_job(
        &mut self,
        message: impl Into<String>,
        job: impl FnOnce() -> AppResult<SearchMutationResult> + Send + 'static,
    ) {
        self.cancel_metadata();
        let window = &mut self.window;
        window.running = true;
        window.error = None;

        let message = message.into();
        let state_tx = self.state_tx.clone();
        let success_msg = message.clone();
        if let Err(error) = spawn_background(move || {
            let result = job();
            let worker_state = match result {
                Ok(results) => WorkerState::MetadataUpdated {
                    message: success_msg,
                    results: Ok(results),
                },
                Err(error) => WorkerState::MetadataUpdated {
                    message,
                    results: Err(error.to_string()),
                },
            };
            let _ = state_tx.send(worker_state);
        }) {
            self.window.running = false;
            self.window.error = Some(error);
        }
    }

    fn start_set_page_rating(&mut self, page_id: i64, rating: Option<u8>) {
        self.cancel_metadata();
        let database_path = self.window.config.database_path.clone();
        let state_tx = self.state_tx.clone();
        self.window.running = true;
        self.window.error = None;
        if let Err(error) = spawn_background(move || {
            let result = SearchService::new(Database::new(&database_path))
                .set_page_rating(page_id, rating)
                .map_err(|error| error.to_string());
            let _ = state_tx.send(WorkerState::PageRatingUpdated {
                database_path,
                page_id,
                rating,
                result,
            });
        }) {
            self.window.running = false;
            self.window.error = Some(error);
        }
    }

    fn start_set_favorite(
        &mut self,
        database_path: String,
        image_id: i64,
        is_favorite: bool,
        refresh: SearchRefresh,
    ) {
        self.cancel_metadata();
        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let result = run_set_favorite(database_path, image_id, is_favorite, refresh);
            let worker_state = match result {
                Ok(results) => WorkerState::FavoriteUpdated(Ok(results)),
                Err(error) => WorkerState::FavoriteUpdated(Err(error.to_string())),
            };
            let _ = state_tx.send(worker_state);
        }) {
            self.window.running = false;
            self.window.error = Some(error);
        }
    }

    fn start_set_actor_gender(
        &mut self,
        database_path: String,
        actor_name: String,
        is_female: Option<bool>,
        image_ids: Vec<i64>,
        refresh: SearchRefresh,
    ) {
        self.cancel_metadata();
        let window = &mut self.window;
        window.running = true;
        window.error = None;

        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let result =
                run_set_actor_gender(database_path, actor_name, is_female, image_ids, refresh);
            let worker_state = match result {
                Ok(results) => WorkerState::ActorGenderUpdated(Ok(results)),
                Err(error) => WorkerState::ActorGenderUpdated(Err(error.to_string())),
            };
            let _ = state_tx.send(worker_state);
        }) {
            self.window.running = false;
            self.window.error = Some(error);
        }
    }

    fn start_set_primary_actor(
        &mut self,
        database_path: String,
        download_folder: String,
        page_id: i64,
        actor_name: String,
        refresh: SearchRefresh,
    ) {
        self.cancel_metadata();
        let window = &mut self.window;
        window.running = true;
        window.error = None;

        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let result =
                run_set_primary_actor(database_path, download_folder, page_id, actor_name, refresh);
            let worker_state = match result {
                Ok(results) => WorkerState::PrimaryActorUpdated(Ok(results)),
                Err(error) => WorkerState::PrimaryActorUpdated(Err(error.to_string())),
            };
            let _ = state_tx.send(worker_state);
        }) {
            self.window.running = false;
            self.window.error = Some(error);
        }
    }

    fn start_delete_images(
        &mut self,
        database_path: String,
        base_dir: String,
        image_ids: Vec<i64>,
        mode: DeleteMode,
        refresh: SearchRefresh,
    ) {
        self.cancel_metadata();
        let window = &mut self.window;
        window.running = true;
        window.error = None;

        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let removed_ids = image_ids.clone();
            let result = run_delete_images(database_path, base_dir, image_ids, mode, refresh)
                .map_err(|error| error.to_string());
            let worker_state = match result {
                Ok(()) => WorkerState::DeleteFinished {
                    image_ids: removed_ids,
                    result: Ok(()),
                },
                Err(error) => WorkerState::DeleteFinished {
                    image_ids: removed_ids,
                    result: Err(error),
                },
            };
            let _ = state_tx.send(worker_state);
        }) {
            self.window.running = false;
            self.window.error = Some(error);
        }
    }

    fn start_rescrape(&mut self, url: String) {
        if !self.window.config.has_download_folder() {
            self.window.error = Some("Select a download directory to enable scraping.".into());
            return;
        }
        if self.window.storage_settings_applying() {
            return;
        }
        match self.queue_service.enqueue_rescrape(&url) {
            Ok(()) => {
                self.window.log.push(format!("Re-scrape queued: {url}"));
                self.window.download_status.queued(url);
                self.start_processor_if_needed(self.window.config.clone());
            }
            Err(error) => self.window.error = Some(error.to_string()),
        }
    }

    fn start_processor_if_needed(&mut self, config: AppConfig) {
        if !config.has_download_folder() || self.queue_service.is_paused() {
            return;
        }
        if self.worker_running {
            self.queue_restart_requested = true;
            return;
        }

        let window = &mut self.window;
        self.worker_running = true;
        window.log.push("Starting queued URL processing...");

        let state_tx = self.state_tx.clone();
        let queue_service = Arc::clone(&self.queue_service);
        let log = window.log.clone();
        window.queue_progress = QueueProgress::default();
        let progress = window.queue_progress.clone();
        let max_parallel = config.effective_parallel_downloads();
        let live_presets = Arc::clone(&self.live_presets);

        if let Err(error) = spawn_background(move || {
            let result = run_queue_processor(
                config,
                queue_service,
                log,
                max_parallel,
                live_presets,
                progress,
                &state_tx,
            );
            let worker_state = match result {
                Ok(()) => WorkerState::QueueFinished(Ok(())),
                Err(error) => WorkerState::QueueFinished(Err(error.to_string())),
            };
            let _ = state_tx.send(worker_state);
        }) {
            self.worker_running = false;
            self.window.error = Some(error);
        }
    }
}

impl DesktopApp {
    fn update_ui(&mut self, ctx: &egui::Context) {
        self.poll_agent_access();
        if self
            .metadata_generation
            .as_ref()
            .is_some_and(|(db, seq, _)| {
                db != &self.window.config.database_path || *seq != self.window.search_seq
            })
        {
            self.cancel_metadata();
        }
        self.handle_clipboard_events();

        while let Ok(state) = self.state_rx.try_recv() {
            match state {
                WorkerState::SettingSecretStored { target, result } => {
                    self.window.setting_secret_finished(&target, result)
                }
                WorkerState::AccountFinished { id, result } => {
                    self.window.account_finished(id, result)
                }
                WorkerState::StorageSettingsApplied(result) => self.finish_storage_settings(result),
                WorkerState::ExtensionVersionSwitched(result) => match result {
                    Ok(config) => {
                        self.window.config.extension_settings = config.extension_settings;
                        self.window.extension_version_switched();
                    }
                    Err(error) => self.window.storage_settings_failed(error),
                },
                WorkerState::ImportFinished { file_path, result } => {
                    let config_to_start = {
                        let window = &mut self.window;
                        window.import_running = false;
                        match result {
                            Ok(report) => {
                                let should_start = report.queued_successfully > 0;
                                window.apply_queue_report(
                                    &report,
                                    &format!("Imported {}", file_path),
                                );
                                should_start.then(|| window.config.clone())
                            }
                            Err(error) => {
                                window.error = Some(error.clone());
                                window.queue_status = Some(format!("Import failed: {}", file_path));
                                window.log.push(format!(
                                    "Failed to import URL file {}: {}",
                                    file_path, error
                                ));
                                None
                            }
                        }
                    };
                    if let Some(config) = config_to_start {
                        self.start_processor_if_needed(config);
                    }
                }
                WorkerState::QueueFinished(Ok(())) => {
                    self.worker_running = false;
                    {
                        let w = &mut self.window;
                        w.invalidate_library_sites();
                        w.log.push("Queue finished.");
                    }
                    if std::mem::take(&mut self.queue_restart_requested) {
                        self.start_processor_if_needed(self.window.config.clone());
                    }
                }
                WorkerState::QueueFinished(Err(error)) => {
                    self.worker_running = false;
                    self.queue_restart_requested = false;
                    self.queue_service.pause();
                    {
                        let w = &mut self.window;
                        w.error = Some(error.clone());
                        w.log.push(format!("Queue failed: {}", error));
                    }
                }
                WorkerState::ContentFinished {
                    url,
                    message,
                    repair,
                } => {
                    self.window.page_download_finished(&url, &message, repair);
                    self.window.image_access.invalidate();
                }
                WorkerState::TorrentImported {
                    database_path,
                    result,
                } => {
                    if self.window.config.database_path == database_path {
                        self.window.torrent_import_finished(result);
                    }
                }
                WorkerState::TorrentBatchQueued {
                    limit,
                    queued,
                    error,
                } => {
                    let result = match error {
                        Some(error) if queued > 0 => Err(format!(
                            "{queued} downloads were queued before the scan stopped: {error}",
                        )),
                        Some(error) => Err(error),
                        None => Ok(queued),
                    };
                    self.window.finish_torrent_batch(limit, result);
                    if queued > 0 {
                        self.start_processor_if_needed(self.window.config.clone());
                    }
                }
                WorkerState::ImageAccessLoaded {
                    database_path,
                    result,
                    queued,
                    message,
                } => {
                    if self.window.config.database_path == database_path {
                        let start = !queued.is_empty();
                        for url in queued {
                            self.window.download_status.queued(url);
                        }
                        self.window
                            .image_access
                            .finish(&database_path, result, message);
                        if start {
                            self.start_processor_if_needed(self.window.config.clone());
                        }
                    }
                }
                WorkerState::LibrarySitesLoaded {
                    database_path,
                    result,
                    knife_options,
                } => {
                    if self.window.config.database_path == database_path {
                        match result {
                            Ok((sites, profiles)) => {
                                self.window.set_library_sources(sites, profiles)
                            }
                            Err(error) => self
                                .window
                                .log
                                .push(format!("Could not read library sources: {error}")),
                        }
                        match knife_options {
                            Ok(options) => self.window.knife_filter_options = options,
                            Err(error) => self
                                .window
                                .log
                                .push(format!("Could not read knife filters: {error}")),
                        }
                    }
                }
                WorkerState::QueuedCardLoaded {
                    database_path,
                    url,
                    result,
                } => {
                    if self.window.config.database_path == database_path
                        && self.window.queued_card_lookup.as_ref() == Some(&url)
                    {
                        self.window.queued_card_resolved(ctx, result);
                    }
                }
                WorkerState::SavedCollectionFound {
                    database_path,
                    result,
                } => {
                    if self.window.config.database_path == database_path
                        && self.window.config.has_download_folder()
                        && !self.window.storage_settings_applying()
                    {
                        if let Err(error) =
                            result.and_then(|url| self.enqueue_collection_images(url))
                        {
                            self.window.error = Some(error);
                        }
                    }
                }
                WorkerState::SearchRefreshed { seq, result } => {
                    if seq == self.window.search_seq {
                        self.search_cancellation = None;
                        self.window.running = false;
                        match result {
                            Ok(page) => self.window.apply_search_refresh(page),
                            Err(error) => self
                                .window
                                .log
                                .push(format!("Could not refresh image results: {error}")),
                        }
                    }
                }
                WorkerState::SearchFinished {
                    seq,
                    append,
                    result,
                } => {
                    let w = &mut self.window;
                    if w.search_seq == seq {
                        self.search_cancellation = None;
                        w.running = false;
                        match result {
                            Ok(page) => {
                                w.error = None;
                                w.set_search_page(page, append);
                            }
                            Err(error) => {
                                w.error = Some(error);
                            }
                        }
                    }
                }
                WorkerState::SearchMetadataLoaded {
                    cancellation,
                    database_path,
                    seq,
                    requested_ids,
                    result,
                } => {
                    if !cancellation.is_cancelled() {
                        self.window.apply_search_metadata(
                            &database_path,
                            seq,
                            &requested_ids,
                            result,
                        );
                    }
                }
                WorkerState::TagSuggestions { query, results } => {
                    let w = &mut self.window;
                    w.set_tag_suggestions(&query, results);
                }
                WorkerState::ActorSuggestions {
                    database_path,
                    generation,
                    query,
                    results,
                } => {
                    let w = &mut self.window;
                    if database_path == w.config.database_path
                        && generation == w.credit_suggestion_generation
                    {
                        w.set_actor_suggestions(&query, results);
                    }
                }
                WorkerState::CategorySuggestions { query, results } => {
                    let w = &mut self.window;
                    w.set_category_suggestions(&query, results);
                }
                WorkerState::StudioSuggestions { query, results } => {
                    let w = &mut self.window;
                    w.set_studio_suggestions(&query, results);
                }
                WorkerState::CreatorSuggestions {
                    database_path,
                    generation,
                    query,
                    results,
                } => {
                    if generation == self.window.credit_suggestion_generation {
                        self.window
                            .set_creator_suggestions(&database_path, &query, results);
                    }
                }
                WorkerState::TorrentFacetSuggestions {
                    database_path,
                    facet,
                    query,
                    results,
                } => {
                    self.window.set_torrent_facet_suggestions(
                        &database_path,
                        facet,
                        &query,
                        results,
                    );
                }
                WorkerState::MetadataUpdated { message, results } => {
                    self.cancel_metadata();
                    let w = &mut self.window;
                    w.running = false;
                    match results {
                        Ok(results) => {
                            w.apply_metadata_update(message);
                            if results.replace {
                                w.refresh_search_page(SearchResultPage {
                                    items: results.results,
                                    next_cursor: results.next_cursor,
                                });
                            } else {
                                w.patch_search_results(results.results);
                            }
                        }
                        Err(error) => {
                            w.error = Some(format!("{}: {}", message, error));
                            w.log.push(format!("{}: {}", message, error));
                        }
                    }
                }
                WorkerState::PageRatingUpdated {
                    database_path,
                    page_id,
                    rating,
                    result,
                } => {
                    if self.window.config.database_path == database_path {
                        self.cancel_metadata();
                        self.window.running = false;
                        match result {
                            Ok(()) => self.window.apply_page_rating(page_id, rating),
                            Err(error) => {
                                self.window.error = Some(format!("Could not save rating: {error}"));
                            }
                        }
                    }
                }
                WorkerState::FavoriteUpdated(result) => {
                    self.cancel_metadata();
                    let w = &mut self.window;
                    w.running = false;
                    match result {
                        Ok(results) => {
                            if results.replace {
                                w.refresh_search_page(SearchResultPage {
                                    items: results.results,
                                    next_cursor: results.next_cursor,
                                });
                            } else {
                                w.patch_search_results(results.results);
                            }
                        }
                        Err(error) => {
                            w.error = Some(error.clone());
                            w.log.push(format!("Favorite update failed: {}", error));
                        }
                    }
                }
                WorkerState::ActorGenderUpdated(result) => {
                    self.cancel_metadata();
                    let w = &mut self.window;
                    w.running = false;
                    match result {
                        Ok(results) => {
                            w.error = None;
                            w.log.push("Actor gender updated.");
                            w.patch_search_results(results);
                        }
                        Err(error) => {
                            w.error = Some(error.clone());
                            w.log.push(format!("Actor gender update failed: {}", error));
                        }
                    }
                }
                WorkerState::PrimaryActorUpdated(result) => {
                    self.cancel_metadata();
                    let w = &mut self.window;
                    w.running = false;
                    match result {
                        Ok(results) => {
                            w.error = None;
                            w.log.push("Primary actor updated — images moved.");
                            w.patch_search_results(results);
                        }
                        Err(error) => {
                            w.error = Some(error.clone());
                            w.log
                                .push(format!("Primary actor update failed: {}", error));
                        }
                    }
                }
                WorkerState::SqlQueryFinished(result) => {
                    let w = &mut self.window;
                    w.apply_sql_result(result);
                }
                WorkerState::SqlExportFinished {
                    output_path,
                    result,
                } => {
                    let w = &mut self.window;
                    w.apply_sql_export_result(&output_path, result);
                }
                WorkerState::DateGroupsLoaded { seq, result } => {
                    let w = &mut self.window;
                    w.apply_date_groups_loaded(seq, result);
                }
                WorkerState::DeleteFinished { image_ids, result } => {
                    self.cancel_metadata();
                    let w = &mut self.window;
                    w.running = false;
                    match result {
                        Ok(()) => {
                            w.log.push("Images deleted.");
                            w.remove_search_results(&image_ids);
                        }
                        Err(error) => {
                            w.error = Some(error.clone());
                            w.log.push(format!("Delete failed: {}", error));
                        }
                    }
                }
            }
        }

        let request = SnapshotRequest {
            range: if self.window.needs_queue_rows() {
                self.window.queue_visible_range.clone()
            } else {
                0..0
            },
            failures: self.window.queue_failures(),
        };
        if let Some(snapshots) = &mut self.queue_snapshots {
            match snapshots.update(ctx, &self.queue_service, request, self.worker_running) {
                Some(Ok(snapshot)) => self.window.queue_snapshot = Arc::new(snapshot),
                Some(Err(error)) => self
                    .window
                    .log
                    .push(format!("Could not read the download queue: {error}")),
                None => {}
            }
        } else {
            #[cfg(test)]
            {
                self.window.queue_snapshot = Arc::new(
                    self.queue_service
                        .snapshot_for_ui(request.range, request.failures),
                );
            }
        }

        {
            let window = &mut self.window;
            window.queue_worker_running = self.worker_running;
            window.render(ctx);
        }

        if let Some(command) = self.window.take_command() {
            match command {
                UiCommand::SetAgentAccess {
                    enabled,
                    allow_downloads,
                    rotate,
                } => self.set_agent_access(enabled, allow_downloads, rotate),
                UiCommand::SetAgentLibraryEditPermission { allowed } => {
                    self.set_agent_library_edit_permission(allowed);
                }
                UiCommand::ApplyConfiguration { document, expected } => self
                    .start_full_configuration(
                        Some((document, expected)),
                        AppConfig::config_path().to_owned(),
                    ),
                UiCommand::SwitchExtensionVersion {
                    id,
                    version,
                    expected,
                } => {
                    if !self.window.storage_settings_applying()
                        && !self.window.extension_manager_busy()
                        && serde_json::to_value(&self.window.config).ok().as_ref()
                            == Some(&expected)
                    {
                        self.window.begin_storage_settings();
                        let current = self.window.config.clone();
                        let extensions = self.window.extensions.clone();
                        let tx = self.state_tx.clone();
                        if let Err(error) = spawn_background(move || {
                            let result = extensions
                                .switch_and_save(&id, &version, &current, AppConfig::config_path())
                                .map_err(|e| e.to_string());
                            let _ = tx.send(WorkerState::ExtensionVersionSwitched(result));
                        }) {
                            self.window.storage_settings_failed(error);
                        }
                    } else {
                        self.window.storage_settings_failed("Wait for active operations to finish and reload changed settings before switching versions.".into());
                    }
                }
                UiCommand::ReloadConfiguration => {
                    self.start_full_configuration(None, AppConfig::config_path().to_owned())
                }
                UiCommand::StoreSettingSecret { target, value } => {
                    let tx = self.state_tx.clone();
                    let rejected_target = target.clone();
                    let extension_root = self.window.extensions.root().to_owned();
                    if let Err(error) = spawn_background(move || {
                        let result = SettingsCatalog::discover(&extension_root)
                            .store_secret(&target, &value, &crate::secure_store::SystemSecretStore)
                            .map_err(|e| e.to_string());
                        let _ = tx.send(WorkerState::SettingSecretStored { target, result });
                    }) {
                        self.window
                            .setting_secret_finished(&rejected_target, Err(error));
                    }
                }
                UiCommand::Account(command) => {
                    let id = command.id().to_string();
                    let tx = self.state_tx.clone();
                    let rejected_id = id.clone();
                    if let Err(error) = spawn_background(move || {
                        let result = match shared_async_runtime() {
                            Ok(runtime) => runtime.block_on(async {
                                tokio::time::timeout(
                                    std::time::Duration::from_secs(90),
                                    command.execute(&crate::secure_store::SystemSecretStore),
                                )
                                .await
                                .unwrap_or(Err(
                                    crate::scraper::extensions::accounts::AccountError::Network,
                                ))
                            }),
                            Err(_) => {
                                Err(crate::scraper::extensions::accounts::AccountError::Network)
                            }
                        };
                        let _ = tx.send(WorkerState::AccountFinished { id, result });
                    }) {
                        self.window.error = Some(error);
                        self.window.account_finished(
                            rejected_id,
                            Err(crate::scraper::extensions::accounts::AccountError::Network),
                        );
                    }
                }
                UiCommand::QueueUrl(config) => self.enqueue_manual_url(config),
                UiCommand::ImportFile { file_path } => self.start_import_url_file(file_path),
                UiCommand::SetDownloadFolder(folder) => self.set_active_download_folder(folder),
                UiCommand::ApplyStorageSettings(settings) => {
                    self.start_storage_settings(settings, AppConfig::config_path().to_path_buf())
                }
                UiCommand::SetClipboardListener(enabled) => {
                    self.set_clipboard_listener_enabled(enabled)
                }
                UiCommand::Search {
                    database_path,
                    query,
                    seq,
                    cursor,
                    append,
                } => self.start_search(database_path, query, seq, cursor, append),
                UiCommand::HydrateSearchMetadata {
                    database_path,
                    image_ids,
                    seq,
                } => self.start_search_metadata(database_path, seq, image_ids),
                UiCommand::SearchRecentPages {
                    database_path,
                    page_limit,
                    seq,
                    cursor,
                    append,
                } => self.start_search_recent_pages(database_path, page_limit, seq, cursor, append),
                UiCommand::SuggestTags {
                    database_path,
                    query,
                } => self.start_tag_suggestions(database_path, query),
                UiCommand::SuggestActors {
                    database_path,
                    query,
                } => self.start_actor_suggestions(database_path, query),
                UiCommand::SuggestCategories {
                    database_path,
                    query,
                } => self.start_category_suggestions(database_path, query),
                UiCommand::SuggestStudios {
                    database_path,
                    query,
                } => self.start_studio_suggestions(database_path, query),
                UiCommand::SuggestCreators {
                    database_path,
                    query,
                } => self.start_creator_suggestions(database_path, query),
                UiCommand::SuggestTorrentFacet {
                    database_path,
                    facet,
                    query,
                } => {
                    let kind = SuggestionKind::Torrent(facet);
                    self.suggestion_worker.submit(
                        kind,
                        SuggestionJob {
                            database_path,
                            query,
                            kind,
                            credit_generation: 0,
                        },
                    );
                }
                UiCommand::AddTagsToImages {
                    database_path,
                    image_ids,
                    values,
                    refresh,
                } => self.start_metadata_job("Added tags.", move || {
                    run_add_attributes(database_path, image_ids, values, "tag", "Tag", refresh)
                }),
                UiCommand::RemoveTagsFromImages {
                    database_path,
                    image_ids,
                    values,
                    refresh,
                } => self.start_metadata_job("Removed tags.", move || {
                    run_remove_attributes(database_path, image_ids, values, "tag", refresh)
                }),
                UiCommand::AddCategoriesToImages {
                    database_path,
                    image_ids,
                    values,
                    refresh,
                } => self.start_metadata_job("Added categories.", move || {
                    run_add_attributes(
                        database_path,
                        image_ids,
                        values,
                        "category",
                        "Category",
                        refresh,
                    )
                }),
                UiCommand::RemoveCategoriesFromImages {
                    database_path,
                    image_ids,
                    values,
                    refresh,
                } => self.start_metadata_job("Removed categories.", move || {
                    run_remove_attributes(database_path, image_ids, values, "category", refresh)
                }),
                UiCommand::AddActorsToImages {
                    database_path,
                    image_ids,
                    values,
                    refresh,
                } => self.start_metadata_job("Added actors.", move || {
                    run_add_attributes(database_path, image_ids, values, "actor", "Actor", refresh)
                }),
                UiCommand::RemoveActorsFromImages {
                    database_path,
                    image_ids,
                    values,
                    refresh,
                } => self.start_metadata_job("Removed actors.", move || {
                    run_remove_attributes(database_path, image_ids, values, "actor", refresh)
                }),
                UiCommand::AddStudiosToImages {
                    database_path,
                    image_ids,
                    values,
                    refresh,
                } => self.start_metadata_job("Added studios.", move || {
                    run_add_attributes(
                        database_path,
                        image_ids,
                        values,
                        "studio",
                        "Studio",
                        refresh,
                    )
                }),
                UiCommand::RemoveStudiosFromImages {
                    database_path,
                    image_ids,
                    values,
                    refresh,
                } => self.start_metadata_job("Removed studios.", move || {
                    run_remove_attributes(database_path, image_ids, values, "studio", refresh)
                }),
                UiCommand::SetFavorite {
                    database_path,
                    image_id,
                    is_favorite,
                    refresh,
                } => self.start_set_favorite(database_path, image_id, is_favorite, refresh),
                UiCommand::SetPageRating { page_id, rating } => {
                    self.start_set_page_rating(page_id, rating);
                }
                UiCommand::SetActorGender {
                    database_path,
                    actor_name,
                    is_female,
                    image_ids,
                    refresh,
                } => self.start_set_actor_gender(
                    database_path,
                    actor_name,
                    is_female,
                    image_ids,
                    refresh,
                ),
                UiCommand::SetPrimaryActor {
                    database_path,
                    download_folder,
                    page_id,
                    actor_name,
                    refresh,
                } => self.start_set_primary_actor(
                    database_path,
                    download_folder,
                    page_id,
                    actor_name,
                    refresh,
                ),
                UiCommand::DeleteImages {
                    database_path,
                    base_dir,
                    image_ids,
                    mode,
                    refresh,
                } => self.start_delete_images(database_path, base_dir, image_ids, mode, refresh),
                UiCommand::RescrapeUrl { url } => self.start_rescrape(url),
                UiCommand::PauseQueue => {
                    self.queue_service.pause();
                    {
                        let w = &mut self.window;
                        w.log.push("Queue paused.");
                    }
                }
                UiCommand::ResumeQueue => {
                    self.queue_service.resume();
                    {
                        let w = &mut self.window;
                        w.log.push("Queue resumed.");
                    }
                    let cfg = self.window.config.clone();
                    self.start_processor_if_needed(cfg);
                }
                UiCommand::RetryFailedBatch { kind, limit } => {
                    if self.window.config.has_download_folder()
                        && !self.window.storage_settings_applying()
                    {
                        match self.queue_service.retry_failed_batch(kind, limit) {
                            Ok(retried) => {
                                self.window.log.push(format!(
                                    "Returned {retried} failed download(s) to the queue."
                                ));
                                self.start_processor_if_needed(self.window.config.clone());
                            }
                            Err(error) => self
                                .window
                                .log
                                .push(format!("Could not retry failed downloads: {error}")),
                        }
                        ctx.request_repaint();
                    }
                }
                UiCommand::RetryQueueItem { url } => {
                    if self.window.config.has_download_folder()
                        && !self.window.storage_settings_applying()
                    {
                        match self.queue_service.retry_failure(&url) {
                            Ok(true) => {
                                self.window.download_status.queued(url);
                                self.window
                                    .log
                                    .push("Failed download returned to the queue.");
                                self.start_processor_if_needed(self.window.config.clone());
                            }
                            Ok(false) => self
                                .window
                                .log
                                .push("This download is no longer marked as failed."),
                            Err(error) => self
                                .window
                                .log
                                .push(format!("Could not retry download: {error}")),
                        }
                        ctx.request_repaint();
                    }
                }
                UiCommand::RemoveFailedDownloads { urls } => {
                    let result = self.queue_service.remove_failed_downloads(&urls);
                    self.window.failed_downloads_removed(result);
                    ctx.request_repaint();
                }
                UiCommand::RepairPageImages { url } => {
                    if self.window.config.has_download_folder()
                        && !self.window.storage_settings_applying()
                    {
                        if let Err(error) = self.enqueue_collection_images(url.clone()) {
                            self.window.download_status.complete(&url, &error, true);
                        }
                        ctx.request_repaint();
                    }
                }
                UiCommand::LoadImageAccess => self.load_image_access(None),
                UiCommand::ChangeImageAccess {
                    extension_id,
                    origin,
                    action,
                } => {
                    self.load_image_access(Some((extension_id, origin, action)));
                }
                UiCommand::ImportTorrentFile { url, file } => self.import_torrent_file(url, file),
                UiCommand::DownloadTorrentFile { url } => {
                    if self.window.config.has_download_folder()
                        && !self.window.storage_settings_applying()
                    {
                        match self.queue_service.enqueue_torrent_download(&url) {
                            Ok(true) => {
                                self.window.download_status.queued(url);
                                self.window.log.push("Torrent file download queued.");
                                self.start_processor_if_needed(self.window.config.clone());
                            }
                            Ok(false) if !self.window.download_status.is_pending(&url) => {
                                self.window.download_status.complete(
                                    &url,
                                    "A download is already queued for this card.",
                                    true,
                                );
                            }
                            Ok(false) => {}
                            Err(error) => {
                                self.window
                                    .download_status
                                    .complete(&url, &error.to_string(), true)
                            }
                        }
                        ctx.request_repaint();
                    }
                }
                UiCommand::DownloadMissingTorrentFiles { query, limit } => {
                    self.queue_missing_torrent_files(query, limit);
                    ctx.request_repaint();
                }
                UiCommand::RepairSavedCollection { url } => {
                    if self.window.config.has_download_folder()
                        && !self.window.storage_settings_applying()
                    {
                        self.find_saved_collection(url);
                    }
                }
                UiCommand::OpenQueuedCard { url } => {
                    let state_tx = self.state_tx.clone();
                    let database_path = self.window.config.database_path.clone();
                    if let Err(error) = spawn_background(move || {
                        let result = Database::new(&database_path)
                            .saved_page_location(&url)
                            .map_err(|error| error.to_string());
                        let _ = state_tx.send(WorkerState::QueuedCardLoaded {
                            database_path,
                            url,
                            result,
                        });
                    }) {
                        self.window.queued_card_resolved(ctx, Err(error));
                    }
                }
                UiCommand::ClearPendingQueue => {
                    self.queue_service.clear_pending();
                    self.window
                        .download_status
                        .clear_pending(&self.queue_service.snapshot_light().in_progress);
                    {
                        let w = &mut self.window;
                        w.log.push("Pending queue cleared.");
                    }
                }
                UiCommand::RunSqlQuery {
                    database_path,
                    query,
                } => {
                    self.start_sql_query(database_path, query);
                }
                UiCommand::ExportSqlQuery {
                    database_path,
                    query,
                    output_path,
                } => {
                    self.start_sql_export(database_path, query, output_path);
                }
                UiCommand::BrowseDateGroups {
                    database_path,
                    site_key,
                    catalog_profile,
                    seq,
                    cursor,
                    direction,
                    ascending,
                    max_favorites_exclusive,
                } => {
                    self.start_browse_date_groups(
                        database_path,
                        site_key,
                        catalog_profile,
                        seq,
                        cursor,
                        direction,
                        ascending,
                        max_favorites_exclusive,
                    );
                }
            }
        }

        if self.window.begin_library_sites_load() {
            let database_path = self.window.config.database_path.clone();
            let state_tx = self.state_tx.clone();
            if let Err(error) = spawn_background(move || {
                let database = Database::new(&database_path);
                let result = database
                    .library_sites()
                    .and_then(|sites| {
                        database
                            .library_profiles()
                            .map(|profiles| (sites, profiles))
                    })
                    .map_err(|error| error.to_string());
                let _ = state_tx.send(WorkerState::LibrarySitesLoaded {
                    database_path,
                    result,
                    knife_options: database
                        .knife_filter_options()
                        .map_err(|error| error.to_string()),
                });
            }) {
                self.window.log.push(error);
                self.window.invalidate_library_sites();
            }
        }
        if self.window.take_search_refresh() {
            self.refresh_current_search();
        }

        let paused_without_active_work =
            self.queue_service.is_paused() && self.window.queue_snapshot.in_progress.is_empty();
        if let Some(delay) = background_poll_delay(self.worker_running, paused_without_active_work)
        {
            ctx.request_repaint_after(delay);
        }
    }
}

impl eframe::App for DesktopApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update_ui(ctx);
    }
}

impl DesktopApp {
    fn start_sql_query(&mut self, database_path: String, query: String) {
        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let result = run_sql_query(database_path, query);
            let worker_state = match result {
                Ok(r) => WorkerState::SqlQueryFinished(Ok(r)),
                Err(e) => WorkerState::SqlQueryFinished(Err(e.to_string())),
            };
            let _ = state_tx.send(worker_state);
        }) {
            self.window.apply_sql_result(Err(error));
        }
    }

    fn start_sql_export(&mut self, database_path: String, query: String, output_path: String) {
        let state_tx = self.state_tx.clone();
        let rejected_output = output_path.clone();
        if let Err(error) = spawn_background(move || {
            let result = run_sql_export(&database_path, &query, &output_path)
                .map_err(|error| error.to_string());
            let _ = state_tx.send(WorkerState::SqlExportFinished {
                output_path,
                result,
            });
        }) {
            self.window
                .apply_sql_export_result(&rejected_output, Err(error));
        }
    }

    fn start_browse_date_groups(
        &mut self,
        database_path: String,
        site_key: Option<String>,
        catalog_profile: Option<String>,
        seq: u64,
        cursor: Option<DateGroupCursor>,
        direction: DateBrowseDirection,
        ascending: bool,
        max_favorites_exclusive: Option<usize>,
    ) {
        self.cancel_metadata();
        self.cancel_image_search();
        let state_tx = self.state_tx.clone();
        if let Err(error) = spawn_background(move || {
            let result = Database::new(database_path).get_date_group_page_for_scope(
                cursor.as_ref(),
                direction,
                ascending,
                max_favorites_exclusive,
                site_key.as_deref(),
                catalog_profile.as_deref(),
            );
            let worker_state = WorkerState::DateGroupsLoaded {
                seq,
                result: result.map_err(|error| error.to_string()),
            };
            let _ = state_tx.send(worker_state);
        }) {
            self.window.apply_date_groups_loaded(seq, Err(error));
        }
    }
}

// ── Worker state & background jobs ───────────────────────────────────────────

enum WorkerState {
    TorrentBatchQueued {
        limit: usize,
        queued: usize,
        error: Option<String>,
    },
    TorrentImported {
        database_path: String,
        result: Result<(), String>,
    },
    ImageAccessLoaded {
        database_path: String,
        result: Result<Vec<crate::db::image_access::ImageAccessGroup>, String>,
        queued: Vec<String>,
        message: Option<String>,
    },
    ExtensionVersionSwitched(Result<AppConfig, String>),
    SettingSecretStored {
        target: String,
        result: Result<(), String>,
    },
    AccountFinished {
        id: String,
        result: Result<
            crate::scraper::extensions::accounts::AccountOutcome,
            crate::scraper::extensions::accounts::AccountError,
        >,
    },
    StorageSettingsApplied(Result<AppConfig, String>),
    ImportFinished {
        file_path: String,
        result: Result<UrlQueueReport, String>,
    },
    QueueFinished(Result<(), String>),
    ContentFinished {
        url: String,
        message: String,
        repair: bool,
    },
    LibrarySitesLoaded {
        database_path: String,
        result: Result<(Vec<String>, Vec<String>), String>,
        knife_options: Result<crate::db::KnifeFilterOptions, String>,
    },
    QueuedCardLoaded {
        database_path: String,
        url: String,
        result: Result<Option<(i64, bool, String)>, String>,
    },
    SavedCollectionFound {
        database_path: String,
        result: Result<String, String>,
    },
    SearchRefreshed {
        seq: u64,
        result: Result<SearchResultPage, String>,
    },
    SearchFinished {
        seq: u64,
        append: bool,
        result: Result<SearchResultPage, String>,
    },
    SearchMetadataLoaded {
        cancellation: QueryCancellation,
        database_path: String,
        seq: u64,
        requested_ids: Vec<i64>,
        result: Result<Vec<SearchImageResult>, String>,
    },
    TagSuggestions {
        query: String,
        results: Vec<String>,
    },
    ActorSuggestions {
        database_path: String,
        generation: u64,
        query: String,
        results: Vec<String>,
    },
    CategorySuggestions {
        query: String,
        results: Vec<String>,
    },
    StudioSuggestions {
        query: String,
        results: Vec<String>,
    },
    CreatorSuggestions {
        database_path: String,
        generation: u64,
        query: String,
        results: Vec<String>,
    },
    TorrentFacetSuggestions {
        database_path: String,
        facet: TorrentFacet,
        query: String,
        results: Vec<String>,
    },
    MetadataUpdated {
        message: String,
        results: Result<SearchMutationResult, String>,
    },
    FavoriteUpdated(Result<SearchMutationResult, String>),
    PageRatingUpdated {
        database_path: String,
        page_id: i64,
        rating: Option<u8>,
        result: Result<(), String>,
    },
    ActorGenderUpdated(Result<Vec<SearchImageResult>, String>),
    PrimaryActorUpdated(Result<Vec<SearchImageResult>, String>),
    DeleteFinished {
        image_ids: Vec<i64>,
        result: Result<(), String>,
    },
    SqlQueryFinished(Result<app_window::SqlQueryResult, String>),
    SqlExportFinished {
        output_path: String,
        result: Result<usize, String>,
    },
    DateGroupsLoaded {
        seq: u64,
        result: Result<DateGroupPage, String>,
    },
}

fn run_queue_processor(
    config: AppConfig,
    queue_service: Arc<UrlQueueService>,
    log: UiLog,
    max_parallel: usize,
    live_presets: Arc<RwLock<LivePresets>>,
    progress: QueueProgress,
    state_tx: &RepaintingSender<WorkerState>,
) -> AppResult<()> {
    let runtime = shared_async_runtime()
        .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })?;
    runtime.block_on(async move {
        use futures::stream::FuturesUnordered;

        if !queue_service.try_has_pending_work()? {
            return Ok(());
        }
        queue_service.prepare_processor()?;
        let base_dir = config.effective_download_dir();
        let concurrency = max_parallel.max(1);

        // Each future returns the processed URL plus any newly-discovered URLs
        // (non-empty only for listing pages).
        type BoxedFut = std::pin::Pin<
            Box<dyn std::future::Future<Output = (String, QueueJob, AppResult<Vec<String>>)> + Send>,
        >;
        let mut active: FuturesUnordered<BoxedFut> = FuturesUnordered::new();
        let mut persistence_error = None;

        loop {
            // Fill up to concurrency limit when not paused.
            while persistence_error.is_none() && !queue_service.is_paused() && active.len() < concurrency {
                match queue_service.try_take_next_job() {
                    Ok(Some((url, job))) => {
                        let mut config = config.clone();
                        // Read the latest preset tags/categories from the shared
                        // RwLock so changes made in the UI take effect immediately
                        // without needing to restart the queue processor.
                        if let Ok(p) = live_presets.read() {
                            config.preset_tags = p.tags.clone();
                            config.preset_categories = p.categories.clone();
                        }
                        let base_dir = base_dir.clone();
                        let log = log.clone();
                        let image_progress = progress.clone();
                        let scraper_registry = queue_service.registry_for_job(&mut config);
                        active.push(Box::pin(async move {
                            let storage = if job != QueueJob::Full {
                                tokio::fs::metadata(&base_dir).await.is_ok_and(|metadata| metadata.is_dir())
                            } else {
                                tokio::fs::create_dir_all(&base_dir).await.is_ok()
                            };
                            if !storage {
                                return (url, job, Err(crate::services::url_queue::StorageUnavailable.into()));
                            }
                            // ── Random throttle delay ─────────────────────────
                            let delay_ms = sample_delay(
                                config.request_delay_min_ms,
                                config.request_delay_max_ms,
                            );
                            if delay_ms > 0 {
                                tokio::time::sleep(
                                    std::time::Duration::from_millis(delay_ms),
                                )
                                .await;
                            }
                            // ─────────────────────────────────────────────────
                            let thumb_dir = config.thumb_dir();
                            let service = ContentDownloadService::new(
                                scraper_registry,
                                Database::new(&config.database_path),
                                FileDownloadStore::new(),
                                ConsoleUi::with_queue_progress(log, image_progress),
                                StructuredDirectoryStrategy,
                                base_dir,
                                thumb_dir,
                            );
                            let result = match job {
                                QueueJob::Full => service.run_for_url(&config, &url).await,
                                QueueJob::Images => service.repair_page_images(&config, &url).await,
                                QueueJob::Torrent => service.download_torrent_file(&config, &url).await,
                            };
                            (url, job, result)
                        }));
                    }
                    Ok(None) => break,
                    Err(error) => {
                        persistence_error = Some(error);
                        break;
                    }
                }
            }

            if active.is_empty() {
                if let Some(error) = persistence_error {
                    return Err(error);
                }
                if queue_service.try_has_pending_work()? {
                    // Paused with items still in queue — wait.
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    continue;
                }
                break; // All done.
            }

            // Wait for any task to complete.
            if let Some((url, job, result)) = active.next().await {
                let repair = job != QueueJob::Full;
                let result = result.and_then(|discovered| {
                    if discovered.is_empty() {
                        queue_service.mark_finished(&url)?;
                        Ok(None)
                    } else {
                        let db = Database::new(&config.database_path);
                        queue_service.finish_listing(&db, &url, discovered).map(Some)
                    }
                });
                if let Err(error) = &result {
                    let kind = url_queue::download_failure_kind(error.as_ref());
                    if let Err(save_error) = queue_service.mark_failed_with_kind(&url, &error.to_string(), kind) {
                        persistence_error.get_or_insert_with(|| {
                            format!("Could not record the queue result: {save_error}. Original error: {error}").into()
                        });
                        continue;
                    }
                }
                progress.finish_page(result.is_err());
                match result {
                    Ok(Some(report)) => {
                        log.push(format!(
                            "Listing [{url}]: {} links found, {} queued, {} invalid, {} duplicate or processed",
                            report.loaded, report.queued_successfully, report.empty_or_invalid,
                            report.duplicate_or_processed,
                        ));
                    }
                    Ok(None) => {
                        let message = if job == QueueJob::Torrent {
                            "Torrent file saved."
                        } else {
                            "Image download completed."
                        };
                        let _ = state_tx.send(WorkerState::ContentFinished {
                            url, repair, message: message.into()
                        });
                    }
                    Err(error) => {
                        log.push(format!("Download failed [{}]: {}", url, error));
                        let _ = state_tx.send(WorkerState::ContentFinished {
                            url, repair, message: format!("Download incomplete. {error}"),
                        });
                    }
                }
            }
        }

        Ok(())
    })
}

fn run_search_page_job(
    database_path: String,
    query: SearchQuery,
    cursor: Option<SearchCursor>,
    cancellation: &QueryCancellation,
) -> AppResult<SearchResultPage> {
    let database = Database::new(database_path);
    let service = SearchService::new(database);
    service.search_images_page_lightweight(
        &query,
        cursor.as_ref(),
        app_window::SEARCH_PAGE_SIZE,
        cancellation,
    )
}

fn reload_search_window(
    service: &SearchService,
    refresh: &SearchRefresh,
    limit: usize,
    cancellation: &QueryCancellation,
) -> AppResult<SearchResultPage> {
    let mut items = Vec::new();
    let mut cursor = None;
    loop {
        let remaining = limit.saturating_sub(items.len()).max(1);
        let page = match refresh {
            SearchRefresh::Query(query) => service.search_images_page_lightweight(
                query,
                cursor.as_ref(),
                remaining,
                cancellation,
            )?,
            SearchRefresh::RecentPages(pages) => service.search_recent_pages_page_lightweight(
                *pages,
                cursor.as_ref(),
                remaining,
                cancellation,
            )?,
        };
        let empty = page.items.is_empty();
        items.extend(page.items);
        cursor = page.next_cursor;
        if empty || cursor.is_none() || items.len() >= limit {
            return Ok(SearchResultPage {
                items,
                next_cursor: cursor,
            });
        }
    }
}

fn run_import_job(
    queue_service: &UrlQueueService,
    database_path: &str,
    file_path: &std::path::Path,
    retain_processed_decisions: bool,
) -> AppResult<UrlQueueReport> {
    let database = Database::new(database_path);
    queue_service.import_urls_from_file_summary(&database, file_path, retain_processed_decisions)
}

fn spawn_import_worker<F>(
    queue_service: Arc<UrlQueueService>,
    database_path: String,
    file_path: String,
    retain_processed_decisions: bool,
    on_complete: F,
) -> thread::JoinHandle<()>
where
    F: FnOnce(String, Result<UrlQueueReport, String>) + Send + 'static,
{
    thread::spawn(move || {
        let result = run_import_job(
            &queue_service,
            &database_path,
            PathBuf::from(&file_path).as_path(),
            retain_processed_decisions,
        )
        .map_err(|error| error.to_string());
        on_complete(file_path, result);
    })
}

fn run_search_recent_pages(
    database_path: String,
    page_limit: usize,
    cursor: Option<SearchCursor>,
    cancellation: &QueryCancellation,
) -> AppResult<SearchResultPage> {
    let database = Database::new(database_path);
    let service = SearchService::new(database);
    service.search_recent_pages_page_lightweight(
        page_limit,
        cursor.as_ref(),
        app_window::SEARCH_PAGE_SIZE,
        cancellation,
    )
}

fn run_suggestions(
    database_path: String,
    kind: SuggestionKind,
    query: String,
) -> AppResult<Vec<String>> {
    let database = Database::new(database_path);
    database.initialize()?;
    match kind {
        SuggestionKind::Creator => database.suggest_creators(&query, 8),
        SuggestionKind::Torrent(facet) => database.suggest_torrent_facet(facet, &query, 8),
        _ => database.suggest_attribute_values(kind.database_kind(), &query, 8),
    }
}

fn run_add_attributes(
    database_path: String,
    image_ids: Vec<i64>,
    values: Vec<String>,
    kind: &str,
    _label: &str,
    refresh: SearchRefresh,
) -> AppResult<SearchMutationResult> {
    let database = Database::new(database_path);
    let service = SearchService::new(database);
    match kind {
        "tag" => service.add_tags_to_images(&image_ids, &values)?,
        "category" => service.add_categories_to_images(&image_ids, &values)?,
        "actor" => service.add_actors_to_images(&image_ids, &values)?,
        "studio" => service.add_studios_to_images(&image_ids, &values)?,
        _ => {}
    }
    mutation_result(
        &service,
        &image_ids,
        &refresh,
        attribute_mutation_affects_filter(kind, &refresh),
    )
}

fn run_remove_attributes(
    database_path: String,
    image_ids: Vec<i64>,
    values: Vec<String>,
    kind: &str,
    refresh: SearchRefresh,
) -> AppResult<SearchMutationResult> {
    let database = Database::new(database_path);
    let service = SearchService::new(database);
    match kind {
        "tag" => service.remove_tags_from_images(&image_ids, &values)?,
        "category" => service.remove_categories_from_images(&image_ids, &values)?,
        "actor" => service.remove_actors_from_images(&image_ids, &values)?,
        "studio" => service.remove_studios_from_images(&image_ids, &values)?,
        _ => {}
    }
    mutation_result(
        &service,
        &image_ids,
        &refresh,
        attribute_mutation_affects_filter(kind, &refresh),
    )
}

fn run_set_favorite(
    database_path: String,
    image_id: i64,
    is_favorite: bool,
    refresh: SearchRefresh,
) -> AppResult<SearchMutationResult> {
    let database = Database::new(&database_path);
    let service = SearchService::new(database);
    service.toggle_favorite(image_id, is_favorite)?;
    let affects_filter = matches!(&refresh, SearchRefresh::Query(query) if query.favorites_only);
    mutation_result(&service, &[image_id], &refresh, affects_filter)
}

fn mutation_result(
    service: &SearchService,
    image_ids: &[i64],
    refresh: &SearchRefresh,
    replace: bool,
) -> AppResult<SearchMutationResult> {
    let (results, next_cursor) = if replace {
        match refresh {
            SearchRefresh::Query(query) => {
                let page = service.search_images_page(query, None, app_window::SEARCH_PAGE_SIZE)?;
                (page.items, page.next_cursor)
            }
            SearchRefresh::RecentPages(limit) => (service.search_recent_pages(*limit)?, None),
        }
    } else {
        (service.load_images_by_ids(image_ids)?, None)
    };
    Ok(SearchMutationResult {
        results,
        next_cursor,
        replace,
    })
}

fn attribute_mutation_affects_filter(kind: &str, refresh: &SearchRefresh) -> bool {
    let SearchRefresh::Query(query) = refresh else {
        return false;
    };
    !query.text.trim().is_empty()
        || match kind {
            "tag" => !query.tags.is_empty(),
            "actor" => !query.actors.is_empty(),
            "category" => !query.categories.is_empty(),
            "studio" => !query.studios.is_empty(),
            "channel" => !query.channels.is_empty(),
            "director" | "author" | "photographer" | "creator" => !query.creators.is_empty(),
            _ => false,
        }
}

fn run_set_actor_gender(
    database_path: String,
    actor_name: String,
    is_female: Option<bool>,
    image_ids: Vec<i64>,
    _refresh: SearchRefresh,
) -> AppResult<Vec<SearchImageResult>> {
    let database = Database::new(&database_path);
    let service = SearchService::new(database);
    service.set_actor_gender_only(&actor_name, is_female)?;
    service.load_images_by_ids(&image_ids)
}

fn run_delete_images(
    database_path: String,
    base_dir: String,
    image_ids: Vec<i64>,
    mode: DeleteMode,
    _refresh: SearchRefresh,
) -> AppResult<()> {
    let database = Database::new(&database_path);
    let service = SearchService::new(database);
    service.delete_images_only(&image_ids, mode, &base_dir)?;
    Ok(())
}

fn run_set_primary_actor(
    database_path: String,
    download_folder: String,
    page_id: i64,
    actor_name: String,
    _refresh: SearchRefresh,
) -> AppResult<Vec<SearchImageResult>> {
    use crate::fs::structured::actor_folder_name;
    use std::path::{Path, PathBuf};

    let database = Database::new(&database_path);
    let new_actor_dir = actor_folder_name(&actor_name);
    database.initialize()?;
    if database.is_torrent_page(page_id)? {
        return Err("Torrent cards are organized by primary studio. Use Search → Torrents to move their files.".into());
    }
    let base = Path::new(&download_folder);

    let images = database.get_page_images_with_paths(page_id)?;
    let page_image_ids = images
        .iter()
        .map(|(image_id, _)| *image_id)
        .collect::<Vec<_>>();
    let mut path_updates = Vec::new();

    for (image_id, rel_path) in images {
        // Expected structure: {site}/{actor}/{content}/{filename}
        let rel = Path::new(&rel_path);
        let parts: Vec<_> = rel.components().collect();
        if parts.len() < 4 {
            continue; // unexpected layout — skip silently
        }

        let site = PathBuf::from(parts[0].as_os_str());
        // parts[1] is the old actor folder — we replace it
        let content_dir = PathBuf::from(parts[2].as_os_str());
        let filename = PathBuf::from(parts[3].as_os_str());

        let new_rel = site.join(&new_actor_dir).join(&content_dir).join(&filename);

        if new_rel == rel {
            continue; // already in the right folder
        }

        let old_abs = base.join(&rel_path);
        let new_abs = base.join(&new_rel);

        if old_abs.exists() {
            if let Some(parent) = new_abs.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&old_abs, &new_abs)?;
        }

        let new_rel_str = new_rel.to_string_lossy().into_owned();
        path_updates.push(ImageLocalPathUpdate {
            image_id,
            new_path: new_rel_str,
        });
    }

    database.update_image_local_paths(&path_updates)?;

    let service = SearchService::new(Database::new(&database_path));
    service.load_images_by_ids(&page_image_ids)
}

#[cfg(test)]
mod torrent_actor_guard_tests {
    use super::*;
    use crate::models::{MetadataAttribute, ScrapedImage, ScrapedItem};

    #[test]
    fn actor_folder_command_cannot_relocate_torrent_images() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("library.sqlite3");
        let db = Database::new(&path);
        db.initialize().unwrap();
        let item = ScrapedItem {
            site_key: "example".into(),
            page_url: "https://example.test/topic?t=1".into(),
            title: "Example".into(),
            raw_html: String::new(),
            images: vec![ScrapedImage {
                source_url: "https://example.test/image.png".into(),
                preview_url: None,
                alt_text: None,
                width: None,
                height: None,
                sort_order: 0,
                local_file_path: None,
            }],
            attributes: vec![MetadataAttribute {
                kind: "magnet".into(),
                label: "Magnet".into(),
                value: "magnet:?xt=urn:btih:0123456789012345678901234567890123456789".into(),
                source_url: None,
                is_female: None,
            }],
        };
        let persisted = db.upsert_scraped_item(&item).unwrap();
        let image_id = persisted.image_ids_by_url[&item.images[0].source_url];
        let relative = "torrents/example/studio/item/images/cover.png";
        let base = root.path().join("files");
        let image = base.join(relative);
        std::fs::create_dir_all(image.parent().unwrap()).unwrap();
        std::fs::write(&image, b"original").unwrap();
        db.update_image_file_location(persisted.page_id, image_id, relative)
            .unwrap();
        let result = run_set_primary_actor(
            path.display().to_string(),
            base.display().to_string(),
            persisted.page_id,
            "Actor".into(),
            SearchRefresh::Query(SearchQuery::default()),
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(image).unwrap(), b"original");
        assert_eq!(
            db.get_page_images_with_paths(persisted.page_id).unwrap()[0].1,
            relative
        );
    }
}

// ── SQL query runner ──────────────────────────────────────────────────────────

fn run_sql_query(database_path: String, query: String) -> AppResult<app_window::SqlQueryResult> {
    use rusqlite::types::ValueRef;

    let conn = rusqlite::Connection::open(&database_path)?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;

    let mut stmt = conn.prepare(&query)?;
    let total_columns = stmt.column_count();
    let displayed_columns = total_columns.min(SQL_QUERY_COLUMN_LIMIT);

    let columns: Vec<String> = (0..displayed_columns)
        .map(|i| stmt.column_name(i).unwrap_or("?").to_string())
        .collect();
    let mut query_rows = stmt.query([])?;
    let mut rows = Vec::with_capacity(SQL_QUERY_ROW_LIMIT.min(256));
    let mut retained_bytes = columns.iter().map(String::len).sum::<usize>();
    let mut truncated = total_columns > displayed_columns;
    'rows: while let Some(row) = query_rows.next()? {
        if rows.len() == SQL_QUERY_ROW_LIMIT {
            truncated = true;
            break;
        }
        let mut cells = Vec::with_capacity(displayed_columns);
        for index in 0..displayed_columns {
            let (cell, cell_truncated) = match row.get_ref(index) {
                Ok(ValueRef::Null) => ("NULL".to_string(), false),
                Ok(ValueRef::Integer(value)) => (value.to_string(), false),
                Ok(ValueRef::Real(value)) => (value.to_string(), false),
                Ok(ValueRef::Text(value)) => bounded_sql_text(value, SQL_QUERY_CELL_BYTE_LIMIT),
                Ok(ValueRef::Blob(value)) => (format!("<blob {} B>", value.len()), false),
                Err(_) => (String::new(), false),
            };
            if retained_bytes.saturating_add(cell.len()) > SQL_QUERY_TOTAL_BYTE_LIMIT {
                truncated = true;
                break 'rows;
            }
            retained_bytes += cell.len();
            truncated |= cell_truncated;
            cells.push(cell);
        }
        rows.push(cells);
    }

    Ok(app_window::SqlQueryResult {
        columns,
        total_columns,
        rows,
        truncated,
    })
}

fn bounded_sql_text(value: &[u8], max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (String::from_utf8_lossy(value).into_owned(), false);
    }

    let payload_limit = max_bytes.saturating_sub(SQL_CELL_TRUNCATED_SUFFIX.len());
    let mut result = String::from_utf8_lossy(&value[..payload_limit.min(value.len())]).into_owned();
    while result.len() > payload_limit {
        result.pop();
    }
    result.push_str(SQL_CELL_TRUNCATED_SUFFIX);
    (result, true)
}

fn run_sql_export(database_path: &str, query: &str, output_path: &str) -> AppResult<usize> {
    use rusqlite::types::ValueRef;

    let connection = rusqlite::Connection::open(database_path)?;
    connection.execute_batch(
        "PRAGMA busy_timeout = 5000; PRAGMA cache_size = -4096; PRAGMA temp_store = FILE;",
    )?;
    let mut statement = connection.prepare(query)?;
    let column_count = statement.column_count();
    let file = std::fs::File::create(output_path)?;
    let mut writer = BufWriter::new(file);

    for index in 0..column_count {
        if index > 0 {
            writer.write_all(b",")?;
        }
        write_csv_field(
            &mut writer,
            statement.column_name(index).unwrap_or("?").as_bytes(),
        )?;
    }
    writer.write_all(b"\n")?;

    let mut rows = statement.query([])?;
    let mut row_count = 0usize;
    while let Some(row) = rows.next()? {
        for index in 0..column_count {
            if index > 0 {
                writer.write_all(b",")?;
            }
            match row.get_ref(index)? {
                ValueRef::Null => writer.write_all(b"NULL")?,
                ValueRef::Integer(value) => write!(writer, "{value}")?,
                ValueRef::Real(value) => write!(writer, "{value}")?,
                ValueRef::Text(value) => {
                    let value = String::from_utf8_lossy(value);
                    write_csv_field(&mut writer, value.as_bytes())?;
                }
                ValueRef::Blob(value) => write!(writer, "<blob {} B>", value.len())?,
            }
        }
        writer.write_all(b"\n")?;
        row_count += 1;
    }
    writer.flush()?;
    Ok(row_count)
}

fn write_csv_field(writer: &mut impl Write, value: &[u8]) -> std::io::Result<()> {
    let needs_quotes = value
        .iter()
        .any(|byte| matches!(*byte, b',' | b'"' | b'\n' | b'\r'));
    if !needs_quotes {
        return writer.write_all(value);
    }

    writer.write_all(b"\"")?;
    let mut chunk_start = 0;
    for (index, byte) in value.iter().enumerate() {
        if *byte == b'"' {
            writer.write_all(&value[chunk_start..index])?;
            writer.write_all(b"\"\"")?;
            chunk_start = index + 1;
        }
    }
    writer.write_all(&value[chunk_start..])?;
    writer.write_all(b"\"")
}

#[cfg(test)]
mod sql_query_tests {
    use super::{
        bounded_sql_text, run_sql_export, run_sql_query, SQL_CELL_TRUNCATED_SUFFIX,
        SQL_QUERY_CELL_BYTE_LIMIT, SQL_QUERY_COLUMN_LIMIT, SQL_QUERY_ROW_LIMIT,
        SQL_QUERY_TOTAL_BYTE_LIMIT,
    };
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_test_root(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock drift")
            .as_nanos();
        std::env::temp_dir().join(format!("archivesift_sql_{label}_{nanos}"))
    }

    #[test]
    fn sql_console_retains_only_the_display_budget() {
        let root = unique_test_root("bounded_rows");
        std::fs::create_dir_all(&root).expect("create SQL test root");
        let database_path = root.join("test.sqlite3");
        let result = run_sql_query(
            database_path.to_string_lossy().into_owned(),
            "WITH RECURSIVE seq(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM seq WHERE x < 2105) SELECT x FROM seq"
                .to_string(),
        )
        .expect("run bounded SQL query");

        assert_eq!(result.rows.len(), SQL_QUERY_ROW_LIMIT);
        assert!(result.truncated);
        assert_eq!(result.rows[0], vec!["1"]);
        assert_eq!(
            result.rows.last().expect("last retained row"),
            &vec!["2000"]
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sql_console_caps_columns_and_large_text_cells() {
        let root = unique_test_root("bounded_cells");
        std::fs::create_dir_all(&root).expect("create SQL test root");
        let database_path = root.join("test.sqlite3");
        let columns = (0..(SQL_QUERY_COLUMN_LIMIT + 3))
            .map(|index| {
                if index == 0 {
                    "hex(zeroblob(65536)) AS huge".to_string()
                } else {
                    format!("{index} AS c{index}")
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let result = run_sql_query(
            database_path.to_string_lossy().into_owned(),
            format!("SELECT {columns}"),
        )
        .expect("run bounded SQL query");

        assert_eq!(result.total_columns, SQL_QUERY_COLUMN_LIMIT + 3);
        assert_eq!(result.columns.len(), SQL_QUERY_COLUMN_LIMIT);
        assert!(result.rows[0][0].len() <= SQL_QUERY_CELL_BYTE_LIMIT);
        assert!(result.rows[0][0].ends_with(SQL_CELL_TRUNCATED_SUFFIX));
        assert!(result.truncated);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sql_console_stops_at_the_aggregate_byte_budget() {
        let root = unique_test_root("aggregate_budget");
        std::fs::create_dir_all(&root).expect("create SQL test root");
        let database_path = root.join("test.sqlite3");
        let result = run_sql_query(
            database_path.to_string_lossy().into_owned(),
            "WITH RECURSIVE seq(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM seq WHERE x < 2000) SELECT printf('%010000d', x) AS payload FROM seq".to_string(),
        )
        .expect("run aggregate-bounded SQL query");

        let retained = result.rows.iter().flatten().map(String::len).sum::<usize>();
        assert!(retained <= SQL_QUERY_TOTAL_BYTE_LIMIT);
        assert!(result.rows.len() < SQL_QUERY_ROW_LIMIT);
        assert!(result.truncated);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sql_text_truncation_keeps_utf8_valid() {
        let (value, truncated) = bounded_sql_text("Р–".repeat(100).as_bytes(), 63);
        assert!(truncated);
        assert!(value.len() <= 63);
        assert!(value.ends_with(SQL_CELL_TRUNCATED_SUFFIX));
        assert!(std::str::from_utf8(value.as_bytes()).is_ok());
    }

    #[test]
    fn sql_export_reexecutes_and_streams_the_complete_result_as_csv() {
        let root = unique_test_root("stream_export");
        std::fs::create_dir_all(&root).expect("create SQL export root");
        let database_path = root.join("test.sqlite3");
        let output_path = root.join("result.csv");
        let exported = run_sql_export(
            &database_path.to_string_lossy(),
            "WITH RECURSIVE seq(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM seq WHERE x < 2105) SELECT x, CASE WHEN x = 1 THEN 'a,\"b\"' ELSE 'plain' END AS label FROM seq",
            &output_path.to_string_lossy(),
        )
        .expect("stream SQL export");

        assert_eq!(exported, 2105);
        let csv = std::fs::read_to_string(&output_path).expect("read exported CSV");
        assert_eq!(csv.lines().count(), 2106);
        assert!(csv.starts_with("x,label\n1,\"a,\"\"b\"\"\"\n"));
        assert!(csv.ends_with("2105,plain\n"));

        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod startup_ui_tests {
    use super::*;

    mod agent_edits;
    mod torrent_queue;

    fn test_app(configured: bool) -> (DesktopApp, tempfile::TempDir, egui::Context) {
        test_app_with_registry(
            configured,
            crate::scraper::ScraperRegistry::with_public_scrapers(),
        )
    }

    fn test_app_with_registry(
        configured: bool,
        registry: crate::scraper::ScraperRegistry,
    ) -> (DesktopApp, tempfile::TempDir, egui::Context) {
        let root = tempfile::tempdir().unwrap();
        let config = AppConfig {
            clipboard_listener_enabled: false,
            database_path: root.path().join("archive.sqlite3").display().to_string(),
            download_folder: if configured {
                root.path().join("downloads").display().to_string()
            } else {
                String::new()
            },
            preset_tags: "portrait, outdoor".to_string(),
            ..AppConfig::default()
        };
        let context = egui::Context::default();
        let mut app = DesktopApp::new(config, context.clone(), root.path(), registry);
        app.agent_profile = root.path().join("app-config.json");
        (app, root, context)
    }

    #[test]
    fn isolated_ui_and_queue_leave_installed_plugin_discovery_to_production() {
        use crate::scraper::{global_registry, global_registry_initialized};

        const CHILD: &str = "ARCHIVESIFT_TEST_REGISTRY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert!(!global_registry_initialized());
            let (mut app, _root, ctx) = test_app(false);
            let queue = UrlQueueService::try_new().unwrap();
            for registry in [
                app.window.extensions.snapshot(),
                app.queue_service.registry(),
                queue.registry(),
            ] {
                assert_eq!(registry.list_site_keys(), ["demo-site"]);
                assert!(registry.extension_statuses().is_empty());
            }
            let size = egui::vec2(740.0, 620.0);
            let output = render(&mut app, &ctx, size, Vec::new());
            let output = click_label_at_size(&mut app, &ctx, &output, "Search", size);
            let menu = click_label_at_size(&mut app, &ctx, &output, "All sites", size);
            assert_labels(&menu, &["demo-site"]);
            assert!(!global_registry_initialized());
            let installed = global_registry().snapshot();
            assert_eq!(installed.extension_statuses().len(), 1);
            assert!(!installed.extension_statuses()[0].loaded);
            return;
        }

        let profile = tempfile::tempdir().unwrap();
        let package = profile.path().join("invalid-fixture");
        std::fs::create_dir(&package).unwrap();
        std::fs::write(package.join("plugin.json"), "{}").unwrap();
        let test_module = module_path!().split_once("::").unwrap().1;
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{test_module}::isolated_ui_and_queue_leave_installed_plugin_discovery_to_production")])
            .env(CHILD, "1")
            .env("ARCHIVESIFT_PLUGIN_DIR", profile.path())
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && output.contains("1 passed"),
            "{output}\n{}",
            String::from_utf8_lossy(&result.stderr),
        );
    }

    #[test]
    fn startup_backfills_saved_knife_dimensions_without_a_download_folder() {
        use crate::models::{MetadataAttribute, ScrapedItem};

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("existing.sqlite3");
        let database = Database::new(&path);
        database.initialize().unwrap();
        let page = database
            .upsert_scraped_item(&ScrapedItem {
                page_url: "https://example.test/saved".into(),
                title: "Saved knife".into(),
                site_key: "example".into(),
                raw_html: String::new(),
                images: Vec::new(),
                attributes: [
                    ("catalog_profile", "knife"),
                    ("manufacturer", "Example"),
                    ("model", "Saved knife"),
                    (
                        "technical_details",
                        "Blade length: 69 mm; Blade thickness: 4 mm",
                    ),
                ]
                .into_iter()
                .map(|(kind, value)| MetadataAttribute {
                    kind: kind.into(),
                    label: kind.into(),
                    value: value.into(),
                    source_url: None,
                    is_female: None,
                })
                .collect(),
            })
            .unwrap();
        let probe = rusqlite::Connection::open(&path).unwrap();
        probe
            .execute("DELETE FROM search_numeric_values", [])
            .unwrap();

        let app = DesktopApp::new(
            AppConfig {
                database_path: path.display().to_string(),
                download_folder: String::new(),
                clipboard_listener_enabled: false,
                ..AppConfig::default()
            },
            egui::Context::default(),
            root.path(),
            crate::scraper::ScraperRegistry::with_public_scrapers(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ready: i64 = probe
                .query_row(
                    "SELECT count(*) FROM search_numeric_fields WHERE ready=1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            if ready == 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "startup backfill did not complete"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let mut values = probe
            .prepare(
                "SELECT numeric_value FROM search_numeric_values WHERE page_id=?1 ORDER BY field_id",
            )
            .unwrap();
        let values = values
            .query_map([page.page_id], |row| row.get::<_, f64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(values, [69.0, 4.0]);
        assert!(!app.window.config.has_download_folder());
    }

    #[test]
    fn agent_settings_toggle_grants_access_and_revokes_it_without_persisting_permissions() {
        let (mut app, _root, context) = test_app(false);
        assert!(app.agent_session.is_none());
        assert!(!app.window.agent_access.enabled);
        let output = render(&mut app, &context, egui::vec2(1900.0, 1400.0), Vec::new());
        let output = click_label(&mut app, &context, &output, "Settings");
        let output = click_label(&mut app, &context, &output, "Agent access");
        assert_labels(
            &output,
            &["Agent access · MCP", "Allow agents to use this application"],
        );
        let _ = click_label(
            &mut app,
            &context,
            &output,
            "Allow agents to use this application",
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.agent_starting {
            app.poll_agent_access();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let service = Arc::clone(app.agent_session.as_ref().unwrap().service());
        assert!(service.enabled());
        assert!(!service.allow_downloads());
        assert!(!service.allow_library_edits());
        let output = render(&mut app, &context, egui::vec2(1900.0, 1400.0), Vec::new());
        let output = click_label(
            &mut app,
            &context,
            &output,
            "Allow queue changes and downloads",
        );
        assert!(service.allow_downloads());
        assert!(!service.allow_library_edits());
        let output = click_label(
            &mut app,
            &context,
            &output,
            "Allow rating and download-mark edits",
        );
        assert!(service.allow_library_edits());
        let output = click_label(
            &mut app,
            &context,
            &output,
            "Allow queue changes and downloads",
        );
        assert!(!service.allow_downloads());
        assert!(service.allow_library_edits());
        let _ = click_label(&mut app, &context, &output, "Create new token");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.agent_starting {
            app.poll_agent_access();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!service.enabled());
        assert!(!service.allow_library_edits());
        let service = Arc::clone(app.agent_session.as_ref().unwrap().service());
        assert!(service.enabled());
        assert!(!service.allow_library_edits());
        let output = render(&mut app, &context, egui::vec2(1900.0, 1400.0), Vec::new());
        let _ = click_label(
            &mut app,
            &context,
            &output,
            "Allow agents to use this application",
        );
        assert!(!service.enabled());
        assert!(app.agent_session.is_none());
        assert!(serde_json::to_value(&app.window.config)
            .unwrap()
            .get("agent_access_enabled")
            .is_none());
        assert!(serde_json::to_value(&app.window.config)
            .unwrap()
            .get("library_edits")
            .is_none());
        let mut document = serde_json::to_value(&app.window.config).unwrap();
        document["agent_access_enabled"] = true.into();
        assert!(crate::services::configuration::validate(
            &document,
            &crate::scraper::extensions::settings::SettingsCatalog::default()
        )
        .is_err());
    }

    #[test]
    fn cancelling_agent_startup_or_changing_storage_cannot_leave_a_live_grant() {
        let (mut app, _root, _context) = test_app(false);
        app.set_agent_access(true, false, false);
        app.set_agent_access(false, false, false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.agent_starting {
            app.poll_agent_access();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(app.agent_session.is_none());
        assert!(!app.window.agent_access.enabled);
        app.set_agent_access(true, false, false);
        while app.agent_starting {
            app.poll_agent_access();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let service = Arc::clone(app.agent_session.as_ref().unwrap().service());
        app.set_agent_library_edit_permission(true);
        assert!(service.allow_library_edits());
        app.window.config.database_path = "different-library.sqlite3".into();
        app.poll_agent_access();
        assert!(!service.enabled());
        assert!(!service.allow_library_edits());
        assert!(!app.window.agent_access.library_edits);
        assert!(app.agent_session.is_none());
    }

    #[test]
    fn metadata_batches_are_bounded_deduplicated_and_isolated_by_generation_and_library() {
        let job = |db: &str, seq, ids| MetadataJob {
            database_path: db.into(),
            seq,
            image_ids: ids,
            cancellation: QueryCancellation::default(),
        };
        let (old, rejected) = coalesce_metadata(None, job("first", 1, (0..1000).collect()));
        assert_eq!(old.image_ids.len(), METADATA_PENDING_LIMIT);
        assert_eq!(rejected.len(), 1000 - METADATA_PENDING_LIMIT);
        let (merged, rejected) = coalesce_metadata(Some(old), job("first", 1, vec![0, 0, 5000]));
        assert_eq!(&merged.image_ids[..2], &[0, 5000]);
        assert_eq!(merged.image_ids.len(), METADATA_PENDING_LIMIT);
        assert_eq!(rejected.len(), 1);
        let (new, rejected) = coalesce_metadata(Some(merged), job("first", 2, vec![7]));
        assert_eq!(new.image_ids, [7]);
        assert!(rejected.is_empty());
        let (other, _) = coalesce_metadata(Some(new), job("second", 2, vec![8]));
        assert_eq!(other.image_ids, [8]);
        let (mut app, _root, _ctx) = test_app(false);
        let token = QueryCancellation::default();
        app.metadata_generation = Some(("first".into(), 1, token.clone()));
        app.cancel_metadata();
        assert!(token.is_cancelled());
        assert!(app.metadata_generation.is_none());
    }

    #[test]
    fn full_configuration_jobs_apply_presets_accounts_and_reload_the_saved_document() {
        use crate::scraper::extensions::settings::SettingsCatalog;
        let (mut app, root, _ctx) = test_app(true);
        let path = root.path().join("app-config.json");
        app.window.config.save_to(&path).unwrap();
        app.window.config = AppConfig::load_from(&path).unwrap();
        let expected = serde_json::to_value(&app.window.config).unwrap();
        let mut document = crate::services::configuration::document(
            &app.window.config,
            &SettingsCatalog::default(),
        )
        .unwrap();
        document["preset_tags"] = serde_json::json!("new tags");
        document["preset_categories"] = serde_json::json!("new category");
        document["search_columns"] = serde_json::json!(6);
        document["extension_accounts"]["example.parser"] =
            serde_json::json!({"username":"test-user","remember_password":true});
        app.start_configuration_job(
            Some((document, expected)),
            path.clone(),
            SettingsCatalog::default,
        );
        assert!(app.window.storage_settings_applying());
        app.start_configuration_job(None, path.clone(), SettingsCatalog::default);
        assert!(
            app.window.storage_settings_applying(),
            "a duplicate request must not unlock an active apply"
        );
        let WorkerState::StorageSettingsApplied(result) = app
            .state_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
        else {
            panic!("unexpected result")
        };
        assert!(result.is_ok());
        app.finish_storage_settings(result);
        assert_eq!(app.window.config.search_columns, 6);
        assert_eq!(app.live_presets.read().unwrap().tags, "new tags");
        assert_eq!(app.live_presets.read().unwrap().categories, "new category");
        assert_eq!(
            app.window.config.extension_accounts["example.parser"].username,
            "test-user"
        );
        assert!(!app.window.storage_settings_applying());
        let mut saved = AppConfig::load_from(&path).unwrap();
        saved.search_columns = 8;
        saved.save_to(&path).unwrap();
        app.start_configuration_job(None, path, SettingsCatalog::default);
        let WorkerState::StorageSettingsApplied(result) = app
            .state_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
        else {
            panic!("unexpected result")
        };
        app.finish_storage_settings(result);
        assert_eq!(app.window.config.search_columns, 8);
    }

    #[test]
    fn full_configuration_jobs_reject_stale_documents_and_busy_downloads_before_writing() {
        use crate::scraper::extensions::settings::SettingsCatalog;
        let (mut app, root, _ctx) = test_app(true);
        let path = root.path().join("app-config.json");
        let document = serde_json::to_value(&app.window.config).unwrap();
        let mut stale = document.clone();
        stale["search_columns"] = serde_json::json!(9);
        app.start_configuration_job(
            Some((document.clone(), stale)),
            path.clone(),
            SettingsCatalog::default,
        );
        assert!(!app.window.storage_settings_applying());
        assert!(!path.exists());
        app.worker_running = true;
        app.start_configuration_job(
            Some((document.clone(), document)),
            path.clone(),
            SettingsCatalog::default,
        );
        assert!(!app.window.storage_settings_applying());
        assert!(!path.exists());
    }

    fn render(
        app: &mut DesktopApp,
        context: &egui::Context,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        context.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            },
            |ctx| app.update_ui(ctx),
        )
    }

    fn rendered_text(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn visit(shape: &egui::Shape, text: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(shape) => text.push((
                    shape.galley.job.text.clone(),
                    egui::Rect::from_min_size(shape.pos, shape.galley.size()),
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        visit(shape, text);
                    }
                }
                _ => {}
            }
        }
        let mut text = Vec::new();
        for shape in &output.shapes {
            visit(&shape.shape, &mut text);
        }
        text
    }

    #[test]
    fn startup_renders_a_frame_before_the_queue_is_ready() {
        let context = egui::Context::default();
        let (sender, result) = repainting_channel(&context, 1);
        let root = tempfile::tempdir().unwrap();
        let config = AppConfig {
            database_path: root.path().join("library.sqlite3").display().to_string(),
            clipboard_listener_enabled: false,
            ..Default::default()
        };
        let mut session = DesktopSession::Starting {
            config: Box::new(config),
            result,
        };
        let first = context.run(egui::RawInput::default(), |ctx| session.render(ctx));
        assert_labels(&first, &["Opening ArchiveSift…"]);

        assert!(sender
            .send(Ok(StartupData {
                queue: Arc::new(UrlQueueService::with_registry_and_queue_path(
                    crate::scraper::ScraperRegistry::with_public_scrapers(),
                    root.path().join("queue.sqlite3"),
                )),
                extensions: test_extensions(
                    root.path(),
                    crate::scraper::ScraperRegistry::with_public_scrapers(),
                ),
                database_exists: false,
                warning: None,
            }))
            .is_ok());
        let ready = context.run(egui::RawInput::default(), |ctx| session.render(ctx));
        assert_labels(&ready, &["Scrape", "Search"]);
    }

    fn assert_labels(output: &egui::FullOutput, expected: &[&str]) {
        let text = rendered_text(output);
        for expected in expected {
            assert!(
                text.iter().any(|(label, _)| label == expected),
                "Missing {expected:?} in {text:?}"
            );
        }
    }

    fn click_label(
        app: &mut DesktopApp,
        context: &egui::Context,
        output: &egui::FullOutput,
        label: &str,
    ) -> egui::FullOutput {
        click_label_at_size(app, context, output, label, egui::vec2(1900.0, 1400.0))
    }

    fn click_label_at_size(
        app: &mut DesktopApp,
        context: &egui::Context,
        output: &egui::FullOutput,
        label: &str,
        size: egui::Vec2,
    ) -> egui::FullOutput {
        let pos = rendered_text(output)
            .into_iter()
            .find(|(text, _)| text == label)
            .unwrap_or_else(|| panic!("Missing click target {label:?}"))
            .1
            .center();
        click_position(app, context, size, pos)
    }

    fn click_position(
        app: &mut DesktopApp,
        context: &egui::Context,
        size: egui::Vec2,
        pos: egui::Pos2,
    ) -> egui::FullOutput {
        for pressed in [true, false] {
            let _ = render(
                app,
                context,
                size,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        render(app, context, size, Vec::new())
    }

    fn result_star_row(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        let mut stars: Vec<_> = rendered_text(output)
            .into_iter()
            .filter(|(text, _)| text == "★" || text == "☆")
            .collect();
        let row_y = stars
            .last()
            .expect("Rating stars should be visible")
            .1
            .center()
            .y;
        stars.retain(|(_, bounds)| (bounds.center().y - row_y).abs() < 2.0);
        stars.sort_by(|(_, a), (_, b)| a.min.x.total_cmp(&b.min.x));
        assert_eq!(stars.len(), 5, "Rating must have five stars on one row");
        stars
    }

    fn click_result_star(
        app: &mut DesktopApp,
        context: &egui::Context,
        size: egui::Vec2,
        output: &egui::FullOutput,
        score: usize,
    ) -> egui::FullOutput {
        let position = result_star_row(output)[score - 1].1.center();
        let mut output = click_position(app, context, size, position);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.window.running {
            assert!(
                std::time::Instant::now() < deadline,
                "Rating write did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
            output = render(app, context, size, Vec::new());
        }
        output
    }

    #[test]
    fn download_progress_stays_in_the_tab_bar_across_screens() {
        let (mut app, _root, context) = test_app(false);
        let progress = app.window.queue_progress.clone();
        progress.finish_page(false);
        progress.finish_page(true);
        let reporter = ConsoleUi::with_queue_progress(UiLog::default(), progress);
        reporter.begin_image_batch(12);
        for _ in 0..6 {
            reporter.finish_image();
        }
        for url in [
            "https://example.test/active",
            "https://example.test/pending",
        ] {
            app.queue_service.mark_failed(url, "Fixture").unwrap();
            assert!(app.queue_service.retry_failure(url).unwrap());
        }
        assert!(app.queue_service.take_next_job().is_some());
        app.queue_service.pause();

        let size = egui::vec2(800.0 / 1.5, 600.0 / 1.5);
        app.window.config.appearance.zoom_percent = 150;
        let _ = render(&mut app, &context, size, Vec::new());
        let mut output = render(&mut app, &context, size, Vec::new());
        for tab in ["Search", "SQL", "Extensions", "Settings", "Scrape"] {
            output = click_label_at_size(&mut app, &context, &output, tab, size);
            let text = rendered_text(&output);
            for label in [
                "2/4 pages",
                "6/12 images",
                "Queue paused",
                "1 failed this run",
            ] {
                let bounds = text.iter().find(|(text, _)| text == label).unwrap().1;
                assert!(
                    bounds.right() <= size.x && bounds.bottom() < 75.0,
                    "{label}: {bounds:?}"
                );
            }
        }
    }

    #[test]
    fn fresh_start_exposes_workspace_settings_queue_and_activity_log() {
        let (mut app, _root, context) = test_app(false);
        app.window.log.push("Download progress is visible here");
        for (size, zoom) in [
            (egui::vec2(800.0, 600.0), 100),
            (egui::vec2(800.0 / 1.5, 600.0 / 1.5), 150),
        ] {
            app.window.config.appearance.zoom_percent = zoom;
            let _ = render(&mut app, &context, size, Vec::new());
            let output = render(&mut app, &context, size, Vec::new());
            let expected = [
                "Scrape",
                "Search",
                "SQL",
                "Extensions",
                "Settings",
                "Content or listing URL",
                "Add to queue",
                "Destination",
                "Queue",
                "Operations",
                "0 active · 0 pending · 0 failed",
            ];
            assert_labels(&output, &expected);
            for (label, bounds) in rendered_text(&output) {
                if expected.contains(&label.as_str()) {
                    assert!(bounds.left() >= 0.0 && bounds.top() >= 0.0);
                    assert!(
                        bounds.right() <= size.x && bounds.bottom() <= size.y,
                        "{label} is clipped at {zoom}%: {bounds:?}"
                    );
                }
            }
            let output = click_label_at_size(&mut app, &context, &output, "Add to queue", size);
            assert!(!app.worker_running);
            assert!(!app.queue_service.has_pending_work());
            let output = click_label_at_size(&mut app, &context, &output, "Activity", size);
            assert_labels(
                &output,
                &[
                    "Download progress is visible here",
                    "Image host permissions",
                ],
            );
            let _ = click_label_at_size(&mut app, &context, &output, "Operations", size);
        }
    }

    #[test]
    fn activity_approves_a_host_and_repairs_only_its_affected_cards() {
        use crate::image_access::ImageAccessIssue;
        use crate::models::{ScrapedImage, ScrapedItem};
        use crate::scraper::{ContentScraper, ScraperRegistry};
        use std::io::{Read, Write};

        const HOST: &str = "https://cdn.example.test";
        const EXTENSION: &str = "demo.activity-fixture";
        struct Fixture {
            local_origin: Vec<String>,
        }
        impl ContentScraper for Fixture {
            fn extension_id(&self) -> Option<&str> {
                Some(EXTENSION)
            }
            fn site_key(&self) -> &str {
                "demo-site"
            }
            fn asset_origins(&self) -> Option<&[String]> {
                Some(&self.local_origin)
            }
            fn supports_url(&self, url: &str) -> bool {
                url.starts_with("https://demo.example.test/gallery/")
            }
            fn scrape_content<'a>(
                &'a self,
                url: &'a str,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = AppResult<ScrapedItem>> + Send + 'a>,
            > {
                self.scrape_content_with_image_origins(url, None, &[])
            }
            fn scrape_content_with_image_origins<'a>(
                &'a self,
                url: &'a str,
                _: Option<&'a serde_json::Value>,
                grants: &'a [String],
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = AppResult<ScrapedItem>> + Send + 'a>,
            > {
                Box::pin(async move {
                    if !grants.iter().any(|grant| grant == HOST) {
                        return Err("image permission was not delivered to extension".into());
                    }
                    let id = url.rsplit('/').next().unwrap();
                    Ok(ScrapedItem {
                        site_key: self.site_key().into(),
                        page_url: url.into(),
                        title: "Changed source title".into(),
                        raw_html: String::new(),
                        attributes: vec![],
                        images: vec![ScrapedImage {
                            source_url: format!("{}/{id}.png", self.local_origin[0]),
                            preview_url: None,
                            alt_text: None,
                            width: None,
                            height: None,
                            sort_order: 0,
                            local_file_path: None,
                        }],
                    })
                })
            }
        }
        let (mut app, temp, context) = test_app(true);
        app.window.config.request_delay_min_ms = 0;
        app.window.config.request_delay_max_ms = 0;
        let download_dir = app.window.config.effective_download_dir();
        std::fs::create_dir_all(&download_dir).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(8, 8)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let png = png.into_inner();
        let server = std::thread::spawn(move || {
            let mut paths = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 4096];
                let read = stream.read(&mut request).unwrap();
                paths.push(
                    String::from_utf8_lossy(&request[..read])
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .to_owned(),
                );
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len()).unwrap();
                stream.write_all(&png).unwrap();
            }
            paths
        });
        let mut registry = ScraperRegistry::new();
        registry.register(Box::new(Fixture {
            local_origin: vec![origin],
        }));
        app.queue_service = Arc::new(UrlQueueService::with_registry_and_queue_path(
            registry,
            temp.path().join("permission-queue.db"),
        ));
        app.queue_service.pause();
        let db = Database::new(&app.window.config.database_path);
        db.initialize().unwrap();
        let mut pages = Vec::new();
        for (name, host) in [
            ("one", HOST),
            ("two", HOST),
            ("other", "https://other.example.test"),
        ] {
            let page = db
                .upsert_scraped_item(&ScrapedItem {
                    site_key: "demo-site".into(),
                    page_url: format!("https://demo.example.test/gallery/{name}"),
                    title: format!("Saved card {name}"),
                    raw_html: String::new(),
                    attributes: vec![],
                    images: vec![],
                })
                .unwrap();
            let issue = ImageAccessIssue::for_reference(
                &format!("{host}/{name}.png?signature=fixture"),
                "discovered",
            )
            .unwrap();
            db.update_image_access_issues(page.page_id, EXTENSION, &[issue], false)
                .unwrap();
            pages.push(page.page_id);
        }
        let size = egui::vec2(1900.0, 1400.0);
        let output = render(&mut app, &context, size, Vec::new());
        let _ = click_label(&mut app, &context, &output, "Activity");
        let group = format!("{HOST} · Needs permission · 2 cards");
        let output = wait_for_label(&mut app, &context, size, &group);
        let _ = click_label(&mut app, &context, &output, &group);
        let output = wait_for_label(&mut app, &context, size, "Saved card one");
        assert_labels(
            &output,
            &["Saved card two", "Open card", "Allow host and retry all"],
        );
        let _ = click_label(&mut app, &context, &output, "Allow host and retry all");
        wait_for_label(
            &mut app,
            &context,
            size,
            &format!("{HOST} · Allowed · 2 cards"),
        );
        assert!(app.queue_service.is_paused());
        assert_eq!(db.image_origin_cards(EXTENSION, HOST).unwrap().len(), 2);

        app.queue_service.resume();
        app.start_processor_if_needed(app.window.config.clone());
        wait_for_label(
            &mut app,
            &context,
            size,
            &format!("{HOST} · Allowed · 0 cards"),
        );
        let mut downloaded = server.join().unwrap();
        downloaded.sort();
        assert_eq!(downloaded, ["/one.png", "/two.png"]);
        let groups = db.image_access_groups().unwrap();
        assert_eq!(
            groups[1].cards.keys().copied().collect::<Vec<_>>(),
            [pages[2]]
        );
        let read = rusqlite::Connection::open(&app.window.config.database_path).unwrap();
        for (id, name) in pages.iter().zip(["one", "two"]) {
            let images = db.page_repair_images(*id).unwrap();
            assert_eq!(images.len(), 1);
            assert!(download_dir
                .join(images[0].1.local_file_path.as_ref().unwrap())
                .is_file());
            let title: String = read
                .query_row("SELECT title FROM source_pages WHERE id=?1", [id], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(title, format!("Saved card {name}"));
        }
    }

    #[test]
    fn scrape_can_queue_missing_images_for_a_collection_without_images() {
        use crate::models::ScrapedItem;
        let (mut app, _root, context) = test_app(true);
        let url = "https://demo.example.test/demo-site/galleries/summer-escape-001";
        let db = Database::new(&app.window.config.database_path);
        db.initialize().unwrap();
        db.upsert_scraped_item(&ScrapedItem {
            site_key: "demo-site".into(),
            page_url: url.into(),
            title: "Saved collection".into(),
            raw_html: String::new(),
            images: vec![],
            attributes: vec![],
        })
        .unwrap();
        app.window.config.source_url = format!("{url}/#photos");
        app.queue_service.pause();

        let size = egui::vec2(1400.0, 900.0);
        let output = render(&mut app, &context, size, Vec::new());
        let _ = click_label_at_size(&mut app, &context, &output, "Download missing images", size);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !app.queue_service.has_pending_work() && std::time::Instant::now() < deadline {
            let _ = render(&mut app, &context, size, Vec::new());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(app.window.download_status.is_pending(url));
        app.queue_service.resume();
        assert_eq!(
            app.queue_service.take_next_job(),
            Some((url.into(), QueueJob::Images))
        );
        assert!(app.queue_service.take_next_job().is_none());
    }

    #[test]
    fn narrow_image_search_shows_results_before_details_and_returns_to_the_grid() {
        use crate::models::{SearchImageResult, SearchPageSummary};
        let (mut app, _root, context) = test_app(true);
        app.window.config.appearance.zoom_percent = 150;
        let size = egui::vec2(800.0 / 1.5, 600.0 / 1.5);
        let _ = render(&mut app, &context, size, Vec::new());
        let output = render(&mut app, &context, size, Vec::new());
        let _ = click_label_at_size(&mut app, &context, &output, "Search", size);
        let page = Arc::new(SearchPageSummary {
            page_id: 1,
            url: "https://example.test/page".into(),
            title: "First result".into(),
            rating: None,
            attributes: Arc::new(Vec::new()),
        });
        app.window.set_search_results(vec![SearchImageResult {
            image_id: 1,
            source_url: "https://example.test/image.jpg".into(),
            page,
            preview_url: None,
            local_file_path: None,
            thumbnail_path: None,
            is_favorite: false,
            attributes: Arc::new(Vec::new()),
        }]);
        let output = render(&mut app, &context, size, Vec::new());
        assert_labels(
            &output,
            &[
                "Newest",
                "Min ★",
                "Run Search",
                "Filters (0)",
                "Results (1)",
                "First result",
            ],
        );
        assert!(result_star_row(&output)
            .iter()
            .all(|(_, bounds)| bounds.bottom() < size.y));
        let (label, bounds) = rendered_text(&output)
            .into_iter()
            .find(|(label, _)| label == "First result")
            .unwrap();
        assert!(
            bounds.bottom() < size.y,
            "{label} must fit above the footer"
        );
        assert!(!rendered_text(&output)
            .iter()
            .any(|(label, _)| label == "Details"));
        let output = click_label_at_size(&mut app, &context, &output, "First result", size);
        assert_labels(
            &output,
            &[
                "Details",
                "Back to results",
                "Gallery rating",
                "Links and paths",
            ],
        );
        assert!(!rendered_text(&output)
            .iter()
            .any(|(label, _)| label == "Results (1)"));
        let output = click_label_at_size(&mut app, &context, &output, "Back to results", size);
        assert_labels(&output, &["Results (1)", "First result"]);
    }

    #[test]
    fn operations_shows_persisted_queue_error_and_retry_after_switching_tabs() {
        let (mut app, _root, context) = test_app(true);
        let url = "https://example.test/fixture";
        app.queue_service
            .mark_failed(url, "Fixture download failed")
            .unwrap();
        app.queue_service.pause();
        let size = egui::vec2(800.0, 600.0);
        let output = render(&mut app, &context, size, Vec::new());
        let output = click_label_at_size(&mut app, &context, &output, "Search", size);
        assert_labels(
            &output,
            &["0 active · 0 pending · 1 failed", "Failed downloads"],
        );
        let output = click_label_at_size(&mut app, &context, &output, "Failed downloads", size);
        assert_labels(
            &output,
            &[
                "1 failed downloads",
                "Fixture download failed",
                "Batch size",
            ],
        );
        let _ = click_label_at_size(&mut app, &context, &output, "Retry 1", size);
        let snapshot = app.queue_service.snapshot_light();
        assert_eq!(snapshot.failed_total, 0);
        assert_eq!(snapshot.pending_total, 1);
        assert!(snapshot.paused);
    }

    #[test]
    fn operation_opens_the_saved_card_and_repair_refreshes_it_in_place() {
        use crate::models::{QueueFailureKind, ScrapedImage, ScrapedItem};
        let (mut app, _root, context) = test_app(true);
        let url = "https://demo.example.test/demo-site/galleries/summer-escape-001/";
        let database = Database::new(&app.window.config.database_path);
        database.initialize().unwrap();
        let images = ["first", "second"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| ScrapedImage {
                source_url: format!("https://example.test/{name}.png"),
                preview_url: None,
                alt_text: None,
                width: None,
                height: None,
                sort_order: index as i64,
                local_file_path: None,
            })
            .collect::<Vec<_>>();
        let item = database
            .upsert_scraped_item(&ScrapedItem {
                site_key: "retired-example-extension".into(),
                page_url: url.into(),
                title: "Saved fixture card".into(),
                raw_html: String::new(),
                images: images.clone(),
                attributes: vec![],
            })
            .unwrap();
        let root = app.window.config.effective_download_dir();
        std::fs::create_dir_all(&root).unwrap();
        let save = |index: usize, file: &str| {
            image::RgbImage::new(5, 5).save(root.join(file)).unwrap();
            database
                .update_image_file_location(
                    item.page_id,
                    item.image_ids_by_url[&images[index].source_url],
                    file,
                )
                .unwrap();
        };
        save(0, "first.png");
        app.queue_service.enqueue_image_repair(url).unwrap();
        app.queue_service
            .mark_failed_with_kind(url, "Fixture image failed", QueueFailureKind::Download)
            .unwrap();
        app.queue_service
            .mark_failed_with_kind(
                "https://example.test/unrelated",
                "Other credentials missing",
                QueueFailureKind::Authorization,
            )
            .unwrap();
        app.queue_service.pause();

        let size = egui::vec2(1900.0, 1400.0);
        let output = render(&mut app, &context, size, Vec::new());
        let output = click_label(&mut app, &context, &output, "Failed downloads");
        assert_labels(
            &output,
            &["Fixture image failed", "Other credentials missing"],
        );

        // The oldest row is the selected card. Locate its action under that row.
        let text = rendered_text(&output);
        let row = text
            .iter()
            .find(|(text, _)| text == "Fixture image failed")
            .unwrap()
            .1;
        let pos = text
            .iter()
            .find(|(text, bounds)| text == "Open card" && bounds.top() >= row.bottom())
            .unwrap()
            .1
            .center();
        for pressed in [true, false] {
            render(
                &mut app,
                &context,
                size,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        let output = wait_for_label(&mut app, &context, size, "Images saved · 1 of 2");
        assert_labels(
            &output,
            &[
                "Showing images from one saved card",
                "Saved fixture card",
                "Download missing images",
            ],
        );
        let output = click_label(&mut app, &context, &output, "Download missing images");
        assert_labels(&output, &["Repair queued"]);
        assert_eq!(app.queue_service.snapshot_light().pending_total, 1);
        assert_eq!(app.queue_service.snapshot_light().failed_total, 1);

        // Complete the queued repair as the download worker would.
        app.queue_service.resume();
        assert_eq!(
            app.queue_service.take_next_job(),
            Some((url.into(), QueueJob::Images))
        );
        save(1, "second.png");
        app.queue_service.mark_finished(url).unwrap();
        app.state_tx
            .send(WorkerState::ContentFinished {
                url: url.into(),
                message: "Image download completed.".into(),
                repair: true,
            })
            .unwrap();
        let output = wait_for_label(&mut app, &context, size, "Images saved · 2 of 2");
        assert_labels(
            &output,
            &[
                "Saved fixture card",
                "Image download completed.",
                "Check for missing images",
            ],
        );
    }

    #[test]
    fn queue_row_retry_leaves_other_failures_and_the_pause_setting_intact() {
        let (mut app, _root, context) = test_app(true);
        let url = "https://example.test/only";
        app.queue_service
            .mark_failed("https://example.test/other", "Other failure")
            .unwrap();
        app.queue_service
            .mark_failed(url, "Retry this one")
            .unwrap();
        app.queue_service.pause();
        let size = egui::vec2(1900.0, 1400.0);
        let output = render(&mut app, &context, size, Vec::new());
        let output = click_label(&mut app, &context, &output, "Failed downloads");
        let output = click_label(&mut app, &context, &output, "Retry");
        assert_labels(&output, &["Other failure", "Paused"]);
        let queue = app.queue_service.snapshot();
        assert_eq!(queue.pending, [url]);
        assert_eq!(queue.failed_total, 1);
        assert!(queue.paused);
    }

    #[test]
    fn removing_one_failed_download_keeps_its_saved_card_and_file() {
        use crate::models::{MetadataAttribute, ScrapedItem};
        let (mut app, root, context) = test_app(false);
        let url = "https://example.test/release";
        let source = "https://example.test/release.torrent";
        let db = Database::new(&app.window.config.database_path);
        db.initialize().unwrap();
        let id = db
            .upsert_scraped_item(&ScrapedItem {
                site_key: "fixture".into(),
                page_url: url.into(),
                title: "Saved release".into(),
                raw_html: String::new(),
                images: vec![],
                attributes: vec![MetadataAttribute {
                    kind: "attachment".into(),
                    label: "release.torrent".into(),
                    value: String::new(),
                    source_url: Some(source.into()),
                    is_female: None,
                }],
            })
            .unwrap()
            .page_id;
        let local_file = root.path().join("release.torrent");
        std::fs::write(&local_file, b"fixture torrent").unwrap();
        db.save_page_attachment(id, source, "release.torrent", "release.torrent")
            .unwrap();

        app.queue_service
            .mark_failed("https://example.test/other", "Other failure")
            .unwrap();
        app.queue_service
            .mark_failed(url, "Remove this failure")
            .unwrap();
        app.queue_service.pause();

        let size = egui::vec2(1900.0, 1400.0);
        let output = render(&mut app, &context, size, Vec::new());
        let output = click_label(&mut app, &context, &output, "Failed downloads");
        let output = click_label(&mut app, &context, &output, "Remove from list");
        assert_labels(&output, &["Removed 1 failed download.", "Other failure"]);
        let queue = app.queue_service.snapshot_for_ui(0..0, Some((None, 0)));
        assert_eq!(queue.failed_total, 1);
        assert_eq!(queue.failed_preview[0].url, "https://example.test/other");
        assert_eq!(queue.pending_total, 0);
        assert!(queue.paused);
        let card = db.torrent_card(id).unwrap();
        assert_eq!(card.title, "Saved release");
        assert_eq!(card.attachments[0].filename, "release.torrent");
        assert_eq!(std::fs::read(local_file).unwrap(), b"fixture torrent");
    }

    #[test]
    fn removing_the_shown_failure_page_keeps_other_pages() {
        let (mut app, _root, context) = test_app(false);
        for number in 0..12 {
            app.queue_service
                .mark_failed(&format!("https://example.test/{number}"), "Failed")
                .unwrap();
        }
        let size = egui::vec2(1900.0, 1400.0);
        let output = render(&mut app, &context, size, Vec::new());
        let output = click_label(&mut app, &context, &output, "Failed downloads");
        let output = click_label(&mut app, &context, &output, "Next errors");
        let output = click_label(&mut app, &context, &output, "Remove this page (2)");
        assert_labels(
            &output,
            &["Removed 2 failed downloads.", "10 failed downloads"],
        );
        let queue = app.queue_service.snapshot_for_ui(0..0, Some((None, 0)));
        assert_eq!(queue.failed_total, 10);
        let remaining: Vec<_> = queue
            .failed_preview
            .iter()
            .map(|failure| failure.url.as_str())
            .collect();
        assert!(remaining.contains(&"https://example.test/2"));
        assert!(remaining.contains(&"https://example.test/11"));
        assert!(!remaining.contains(&"https://example.test/0"));
        assert!(!remaining.contains(&"https://example.test/1"));
    }

    #[test]
    fn download_refresh_keeps_results_beyond_one_database_page() {
        use crate::models::{ScrapedImage, ScrapedItem};
        let root = tempfile::tempdir().unwrap();
        let database = Database::new(root.path().join("library.sqlite3"));
        database.initialize().unwrap();
        let item = database
            .upsert_scraped_item(&ScrapedItem {
                site_key: "fixture".into(),
                page_url: "https://example.test/page".into(),
                title: "Large fixture".into(),
                raw_html: String::new(),
                attributes: Vec::new(),
                images: (0..525)
                    .map(|index| ScrapedImage {
                        source_url: format!("https://example.test/{index}.png"),
                        preview_url: None,
                        alt_text: None,
                        width: None,
                        height: None,
                        sort_order: index,
                        local_file_path: None,
                    })
                    .collect(),
            })
            .unwrap();
        let refresh = SearchRefresh::Query(SearchQuery {
            page_id: Some(item.page_id),
            ..Default::default()
        });
        let page = reload_search_window(
            &SearchService::new(database),
            &refresh,
            520,
            &QueryCancellation::default(),
        )
        .unwrap();
        assert_eq!(page.items.len(), 520);
        assert_eq!(
            page.items
                .iter()
                .map(|image| image.image_id)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            520
        );
        assert!(page.next_cursor.is_some());
    }

    #[test]
    fn both_searches_offer_historical_sites_and_only_apply_submitted_filters() {
        use crate::models::{MetadataAttribute, ScrapedImage, ScrapedItem};
        let (mut app, _root, context) = test_app(false);
        let database = Database::new(&app.window.config.database_path);
        database.initialize().unwrap();
        for site in ["retired-example", "other-example"] {
            database
                .upsert_scraped_item(&ScrapedItem {
                    site_key: site.into(),
                    page_url: format!("https://example.test/{site}/"),
                    title: format!("Fixture for {site}"),
                    raw_html: String::new(),
                    images: vec![ScrapedImage {
                        source_url: format!("https://example.test/{site}/image.jpg"),
                        preview_url: None,
                        alt_text: None,
                        width: None,
                        height: None,
                        sort_order: 0,
                        local_file_path: None,
                    }],
                    attributes: vec![MetadataAttribute {
                        kind: "magnet".into(),
                        label: "Magnet".into(),
                        value: "magnet:?xt=urn:btih:0123456789012345678901234567890123456789"
                            .into(),
                        source_url: None,
                        is_female: None,
                    }],
                })
                .unwrap();
        }
        let size = egui::vec2(1900.0, 1400.0);
        let output = render(&mut app, &context, size, Vec::new());
        let output = click_label(&mut app, &context, &output, "Search");
        click_label(&mut app, &context, &output, "All sites");
        let output = wait_for_label(&mut app, &context, size, "retired-example");
        let output = click_label(&mut app, &context, &output, "retired-example");
        assert!(!rendered_text(&output)
            .iter()
            .any(|(text, _)| text == "Applied"));
        click_label(&mut app, &context, &output, "Apply filters");
        let output = wait_for_label(&mut app, &context, size, "Results (1)");
        assert_labels(&output, &["Site retired-example ×"]);
        let displayed_rating = |output: &egui::FullOutput| {
            result_star_row(output)
                .iter()
                .filter(|(text, _)| text == "★")
                .count()
        };
        assert_eq!(displayed_rating(&output), 0);
        let output = click_result_star(&mut app, &context, size, &output, 4);
        assert_eq!(displayed_rating(&output), 4);
        assert!(!rendered_text(&output)
            .iter()
            .any(|(text, _)| text == "Gallery rating" || text == "Details"));
        let output = click_label(&mut app, &context, &output, "Newest");
        let output = click_label(&mut app, &context, &output, "Highest rating");
        let output = click_label(&mut app, &context, &output, "Min ★");
        let output = click_label(&mut app, &context, &output, "4★");
        assert_labels(&output, &["High rating", "4★+", "Apply filters"]);
        click_label(&mut app, &context, &output, "Apply filters");
        let output = wait_for_label(&mut app, &context, size, "Results (1)");
        assert_labels(&output, &["Sort Highest rating ×", "Rating 4★+ ×"]);
        let output = click_label(&mut app, &context, &output, "retired-example");
        let output = click_label(&mut app, &context, &output, "other-example");
        assert_labels(
            &output,
            &["Apply filters", "Site retired-example ×", "Results (1)"],
        );
        click_label(&mut app, &context, &output, "Tags");
        let output = render(
            &mut app,
            &context,
            size,
            vec![egui::Event::Text("no-such-tag".into())],
        );
        click_label(&mut app, &context, &output, "Apply filters");
        let output = wait_for_label(&mut app, &context, size, "Reset filters");
        click_label(&mut app, &context, &output, "Reset filters");
        let output = wait_for_label(&mut app, &context, size, "Results (2)");

        click_label(&mut app, &context, &output, "Torrents");
        let output = wait_for_label(&mut app, &context, size, "2 torrent cards");
        let output = click_label(&mut app, &context, &output, "All sites");
        let output = click_label(&mut app, &context, &output, "retired-example");
        assert_labels(&output, &["2 torrent cards", "Apply filters"]);
        click_label(&mut app, &context, &output, "Apply filters");
        let output = wait_for_label(&mut app, &context, size, "1 torrent cards");
        assert_labels(
            &output,
            &["Site retired-example ×", "Fixture for retired-example"],
        );
        assert_eq!(displayed_rating(&output), 4);
        let output = click_result_star(&mut app, &context, size, &output, 3);
        assert_eq!(displayed_rating(&output), 3);
        assert!(!rendered_text(&output)
            .iter()
            .any(|(text, _)| text == "Release rating"));
        let read_rating = || {
            database
                .search_images(&SearchQuery {
                    site_key: Some("retired-example".into()),
                    ..Default::default()
                })
                .unwrap()[0]
                .page
                .rating
        };
        assert_eq!(read_rating(), Some(3));
        let output = click_result_star(&mut app, &context, size, &output, 3);
        assert_eq!(displayed_rating(&output), 0);
        assert_eq!(read_rating(), None);
        let output = click_label(&mut app, &context, &output, "Newest");
        let output = click_label(&mut app, &context, &output, "Lowest rating");
        let output = click_label(&mut app, &context, &output, "Min ★");
        let output = click_label(&mut app, &context, &output, "1★");
        assert_labels(&output, &["Low rating", "1★+", "Apply filters"]);
        click_label(&mut app, &context, &output, "Apply filters");
        let output = wait_for_label(&mut app, &context, size, "No torrents match these filters.");
        assert_labels(
            &output,
            &["0 torrent cards", "Sort Lowest rating ×", "Rating 1★+ ×"],
        );
    }

    #[test]
    fn narrow_image_source_picker_applies_a_source_after_scrolling() {
        use crate::scraper::{ContentScraper, ScraperRegistry};

        struct Source(String);

        impl ContentScraper for Source {
            fn site_key(&self) -> &str {
                &self.0
            }

            fn supports_url(&self, _url: &str) -> bool {
                false
            }

            fn scrape_content<'a>(
                &'a self,
                _url: &'a str,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = AppResult<crate::models::ScrapedItem>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async { Err("Source picker fixture cannot scrape".into()) })
            }
        }

        let mut registry = ScraperRegistry::with_public_scrapers();
        for index in 0..48 {
            registry.register(Box::new(Source(format!("fixture-source-{index:02}"))));
        }
        let (mut app, _root, ctx) = test_app_with_registry(false, registry);
        let size = egui::vec2(740.0, 620.0);
        let output = render(&mut app, &ctx, size, Vec::new());
        let output = click_label_at_size(&mut app, &ctx, &output, "Search", size);
        let menu = click_label_at_size(&mut app, &ctx, &output, "All sites", size);
        let labels = rendered_text(&menu);
        let target = "fixture-source-47";
        assert!(!labels.iter().any(|(label, _)| label == target));
        let scroll_position = labels
            .iter()
            .find(|(label, _)| label == "demo-site")
            .unwrap()
            .1
            .center();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let menu = loop {
            let menu = render(
                &mut app,
                &ctx,
                size,
                vec![
                    egui::Event::PointerMoved(scroll_position),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, -180.0),
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            if rendered_text(&menu)
                .iter()
                .any(|(label, _)| label == target)
            {
                break render(&mut app, &ctx, size, Vec::new());
            }
            assert!(
                std::time::Instant::now() < deadline,
                "could not scroll to {target}"
            );
            std::thread::sleep(std::time::Duration::from_millis(16));
        };
        let draft = click_label_at_size(&mut app, &ctx, &menu, target, size);
        let labels = rendered_text(&draft);
        assert!(labels.iter().any(|(label, _)| label == target));
        let apply = labels
            .iter()
            .find(|(label, _)| label == "Apply filters")
            .unwrap()
            .1;
        assert!(egui::Rect::from_min_size(egui::Pos2::ZERO, size).contains_rect(apply));
        assert!(!labels
            .iter()
            .any(|(label, _)| label == "Site fixture-source-47 ×"));
        let output = click_label_at_size(&mut app, &ctx, &draft, "Apply filters", size);
        assert_labels(&output, &["Site fixture-source-47 ×"]);
    }

    #[test]
    fn image_search_selects_knife_group_and_registered_sites_without_saved_pages() {
        use crate::models::{MetadataAttribute, ScrapedImage, ScrapedItem};

        let (mut app, _root, context) = test_app(false);
        let database = Database::new(&app.window.config.database_path);
        database.initialize().unwrap();
        let attributes = [
            ("catalog_profile", "knife"),
            ("manufacturer", "Example Forge"),
            ("model", "Ridge"),
        ]
        .into_iter()
        .map(|(kind, value)| MetadataAttribute {
            kind: kind.into(),
            label: kind.into(),
            value: value.into(),
            source_url: None,
            is_female: None,
        })
        .collect();
        database
            .upsert_scraped_item(&ScrapedItem {
                site_key: "archived-example".into(),
                page_url: "https://example.test/archived".into(),
                title: "Archived knife".into(),
                raw_html: String::new(),
                images: vec![ScrapedImage {
                    source_url: "https://example.test/archived/knife.jpg".into(),
                    preview_url: None,
                    alt_text: None,
                    width: None,
                    height: None,
                    sort_order: 0,
                    local_file_path: None,
                }],
                attributes,
            })
            .unwrap();

        let size = egui::vec2(1900.0, 1400.0);
        let output = render(&mut app, &context, size, Vec::new());
        let output = click_label(&mut app, &context, &output, "Search");
        click_label(&mut app, &context, &output, "All sites");
        let output = wait_for_label(&mut app, &context, size, "Knives (group)");
        let output = click_label(&mut app, &context, &output, "Knives (group)");
        click_label(&mut app, &context, &output, "Apply filters");
        let output = wait_for_label(&mut app, &context, size, "Results (1)");
        assert_labels(&output, &["Group Knives ×"]);

        let selector = rendered_text(&output)
            .into_iter()
            .find(|(label, _)| label == "Knives (group)")
            .unwrap()
            .1;
        let mut menu = click_label(&mut app, &context, &output, "Knives (group)");
        let scroll_position = selector.left_bottom() + egui::vec2(12.0, 45.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut delta = 600.0;
        while !rendered_text(&menu)
            .iter()
            .any(|(label, _)| label == "demo-site")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "demo-site is missing from the source menu"
            );
            menu = render(
                &mut app,
                &context,
                size,
                vec![
                    egui::Event::PointerMoved(scroll_position),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, delta),
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            delta = -110.0;
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        let menu = render(&mut app, &context, size, Vec::new());
        let draft = click_label(&mut app, &context, &menu, "demo-site");
        assert_labels(&draft, &["Apply filters", "Group Knives ×"]);
        click_label(&mut app, &context, &draft, "Apply filters");
        let output = wait_for_label(&mut app, &context, size, "Reset filters");
        assert_labels(&output, &["Site demo-site ×"]);
        let SearchRefresh::Query(query) = app.window.search_refresh() else {
            panic!("expected an image search")
        };
        assert_eq!(query.site_key.as_deref(), Some("demo-site"));
        assert!(query.catalog_profile.is_none());
    }

    fn wait_for_label(
        app: &mut DesktopApp,
        context: &egui::Context,
        size: egui::Vec2,
        label: &str,
    ) -> egui::FullOutput {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let output = render(app, context, size, Vec::new());
            if rendered_text(&output).iter().any(|(text, _)| text == label) {
                return output;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Timed out waiting for {label:?} in {:?}",
                rendered_text(&output)
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn tabs_switch_to_search_filters_sql_and_extensions_without_destination_setup() {
        let (mut app, _root, context) = test_app(false);
        let output = render(&mut app, &context, egui::vec2(1900.0, 1400.0), Vec::new());
        let output = click_label(&mut app, &context, &output, "Search");
        assert_labels(
            &output,
            &[
                "Search images",
                "All sites",
                "Tags",
                "Run Search",
                "Filters (0)",
                "Browse",
            ],
        );
        let output = click_label(&mut app, &context, &output, "Filters (0)");
        assert_labels(
            &output,
            &["Actors", "Categories", "Studios", "Apply filters"],
        );
        let output = click_label(&mut app, &context, &output, "SQL");
        assert_labels(&output, &["SQL Console", "Ctrl+Enter"]);
        let output = click_label(&mut app, &context, &output, "Extensions");
        assert_labels(&output, &["Extensions", "Scrape", "Search", "SQL"]);
        let output = click_label(&mut app, &context, &output, "Settings");
        assert_labels(
            &output,
            &[
                "Storage",
                "Download folder",
                "Database file",
                "Thumbnail folder",
                "Save and apply",
                "Settings file",
            ],
        );
        let output = click_label(&mut app, &context, &output, "Scrape");
        assert_labels(
            &output,
            &["Content or listing URL", "Destination", "Queue", "Activity"],
        );
    }

    #[test]
    fn configured_start_preserves_destination_and_presets() {
        let (mut app, root, context) = test_app(true);
        let output = render(&mut app, &context, egui::vec2(1900.0, 1400.0), Vec::new());
        assert_labels(
            &output,
            &["Scrape", "Search", "SQL", "Extensions", "Activity"],
        );
        assert_eq!(
            app.window.config.download_folder,
            root.path().join("downloads").display().to_string()
        );
        assert_eq!(app.live_presets.read().unwrap().tags, "portrait, outdoor");
        assert!(app.window.error.is_none());
        assert!(!app.worker_running);
    }

    #[test]
    fn clipboard_array_queues_each_supported_url_once() {
        let (mut app, _root, _context) = test_app(true);
        app.window.config.clipboard_listener_enabled = true;
        app.queue_service.pause();
        let (sender, receiver) = mpsc::channel();
        app.clipboard_rx = Some(receiver);
        let first = "https://demo.example.test/demo-site/galleries/summer-escape-001/?x=1,2&y=3";
        let second = "https://demo.example.test/demo-site/galleries/city-lights-002/";
        let text = serde_json::to_string(&[first, second, first]).unwrap();
        sender.send(ClipboardEvent::Text(text)).unwrap();

        app.handle_clipboard_events();

        assert_eq!(app.queue_service.snapshot().pending, [first, second]);
        assert!(app.queue_service.is_paused());
    }

    #[test]
    fn missing_destination_blocks_manual_import_clipboard_rescrape_and_restored_queue() {
        let (mut app, _root, _context) = test_app(false);
        let config = app.window.config.clone();
        app.enqueue_manual_url(config.clone());
        assert!(app.window.error.is_some());
        app.start_import_url_file("missing.txt".to_string());
        assert!(!app.window.import_running);
        app.start_rescrape(String::new());
        assert!(!app.window.running);

        app.window.config.clipboard_listener_enabled = true;
        let (sender, receiver) = mpsc::channel();
        app.clipboard_rx = Some(receiver);
        let url = "https://demo.example.test/galleries/test/";
        sender.send(ClipboardEvent::Text(url.to_string())).unwrap();
        app.handle_clipboard_events();
        assert!(!app.queue_service.has_pending_work());

        let report = app
            .queue_service
            .enqueue_urls(&Database::new(&config.database_path), vec![url.to_string()])
            .unwrap();
        assert_eq!(report.queued_successfully, 1);
        app.start_processor_if_needed(config);
        assert!(app.queue_service.has_pending_work());
        assert!(!app.worker_running);
    }

    #[test]
    fn storage_settings_switch_library_in_background_and_discard_old_job_results() {
        let (mut app, root, context) = test_app(true);
        let old_sender = app.state_tx.clone();
        let config_path = root.path().join("app-config.json");
        let settings = StorageSettings {
            download_folder: root.path().join("new-files").display().to_string(),
            database_path: root
                .path()
                .join("new-library.sqlite3")
                .display()
                .to_string(),
            thumbnail_folder: Some(root.path().join("new-previews").display().to_string()),
        };
        let original_path = app.window.config.database_path.clone();
        app.window.log.push("Previous activity");
        app.start_storage_settings(settings.clone(), config_path.clone());
        assert!(app.window.storage_settings_applying());
        assert_eq!(app.window.config.database_path, original_path);
        let result = app
            .state_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let WorkerState::StorageSettingsApplied(result) = result else {
            panic!("Unexpected worker result");
        };
        app.finish_storage_settings(result);
        assert!(!app.window.storage_settings_applying());
        assert_eq!(StorageSettings::from(&app.window.config), settings);
        assert_eq!(
            StorageSettings::from(&AppConfig::load_from(&config_path).unwrap()),
            settings
        );
        assert!(old_sender
            .send(WorkerState::TagSuggestions {
                query: "old".into(),
                results: vec!["stale".into()]
            })
            .is_err());
        assert!(app
            .window
            .log
            .snapshot()
            .iter()
            .any(|line| line == "Previous activity"));
        let output = render(&mut app, &context, egui::vec2(1900.0, 1400.0), Vec::new());
        assert_labels(
            &output,
            &["Settings", "Storage settings saved and applied."],
        );
    }

    #[test]
    fn storage_settings_do_not_switch_a_busy_or_failed_library() {
        let (mut app, root, _context) = test_app(true);
        let original = StorageSettings::from(&app.window.config);
        let config_path = root.path().join("config.json");
        app.worker_running = true;
        app.start_storage_settings(original.clone(), config_path.clone());
        assert!(!app.window.storage_settings_applying());
        assert!(!config_path.exists());
        app.worker_running = false;
        let mut invalid = original.clone();
        invalid.database_path.clear();
        app.start_storage_settings(invalid, config_path);
        let WorkerState::StorageSettingsApplied(result) = app
            .state_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
        else {
            panic!("Unexpected result");
        };
        assert!(result.is_err());
        app.finish_storage_settings(result);
        assert_eq!(StorageSettings::from(&app.window.config), original);
        assert!(!app.window.storage_settings_applying());
    }
}

#[cfg(test)]
mod repaint_tests {
    use super::{
        attribute_mutation_affects_filter, background_poll_delay, repainting_channel,
        spawn_import_worker, try_start_import,
    };
    use crate::models::SearchQuery;
    use crate::services::UrlQueueService;
    use crate::ui::SearchRefresh;
    use eframe::egui;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    #[test]
    fn repainting_worker_channel_applies_backpressure_at_capacity() {
        let context = egui::Context::default();
        let (sender, receiver) = repainting_channel(&context, 1);
        sender.send(1usize).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            sender.send(2usize).unwrap();
            done_tx.send(()).unwrap();
        });

        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(25)).is_err());
        assert_eq!(receiver.recv().unwrap(), 1);
        done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(receiver.recv().unwrap(), 2);
        worker.join().unwrap();
    }

    #[test]
    fn idle_and_paused_states_do_not_schedule_periodic_repaints() {
        assert_eq!(background_poll_delay(false, false), None);
        assert_eq!(background_poll_delay(true, true), None);
    }

    #[test]
    fn active_queue_worker_keeps_progress_updates_visible() {
        assert_eq!(
            background_poll_delay(true, false),
            Some(std::time::Duration::from_millis(100))
        );
    }

    #[test]
    fn import_guard_allows_only_one_in_flight_job() {
        let mut import_running = false;

        assert!(try_start_import(&mut import_running));
        assert!(import_running);
        assert!(!try_start_import(&mut import_running));

        import_running = false;
        assert!(try_start_import(&mut import_running));
    }

    #[test]
    fn metadata_mutations_refresh_only_when_the_active_filter_can_change() {
        let unfiltered = SearchRefresh::Query(SearchQuery::default());
        assert!(!attribute_mutation_affects_filter("tag", &unfiltered));

        let tag_filtered = SearchRefresh::Query(SearchQuery {
            tags: vec!["portrait".to_string()],
            ..SearchQuery::default()
        });
        assert!(attribute_mutation_affects_filter("tag", &tag_filtered));
        assert!(!attribute_mutation_affects_filter("studio", &tag_filtered));

        let text_filtered = SearchRefresh::Query(SearchQuery {
            text: "alice".to_string(),
            ..SearchQuery::default()
        });
        assert!(attribute_mutation_affects_filter("actor", &text_filtered));
    }

    #[test]
    fn import_worker_delivers_file_errors_asynchronously() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let missing_path = std::env::temp_dir()
            .join(format!("archivesift_missing_import_{unique}.txt"))
            .to_string_lossy()
            .into_owned();
        let database_path = std::env::temp_dir()
            .join(format!("archivesift_unused_import_{unique}.db"))
            .to_string_lossy()
            .into_owned();
        let (sender, receiver) = mpsc::channel();

        let worker = spawn_import_worker(
            Arc::new(UrlQueueService::new()),
            database_path,
            missing_path.clone(),
            false,
            move |file_path, result| sender.send((file_path, result)).unwrap(),
        );

        let (reported_path, result) = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("background worker should deliver its result");
        assert_eq!(reported_path, missing_path);
        assert!(result.is_err());
        worker.join().unwrap();
    }
}

// ── Throttle helpers ──────────────────────────────────────────────────────────

/// Returns a uniformly-sampled delay in milliseconds within `[min_ms, max_ms]`.
/// Returns 0 when both bounds are 0 (throttling disabled).
///
/// Uses a lightweight xorshift64 seeded from wall-clock nanoseconds so each
/// call produces a different value without requiring the `rand` crate.
fn sample_delay(min_ms: u64, max_ms: u64) -> u64 {
    if min_ms == 0 && max_ms == 0 {
        return 0;
    }
    let hi = max_ms.max(min_ms);
    if min_ms == hi {
        return min_ms;
    }
    let range = hi - min_ms + 1;

    // Cheap entropy: nanosecond bits from the system clock.
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ (d.as_secs() << 20))
        .unwrap_or(min_ms.wrapping_add(1));

    // One round of xorshift64 to spread the bits.
    let mut x = seed | 1; // ensure non-zero
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;

    min_ms + (x % range)
}
