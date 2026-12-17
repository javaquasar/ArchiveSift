use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
    Arc,
};

use eframe::egui;

use super::background_executor::{shared_async_runtime, spawn_background};
use crate::app::AppConfig;
use crate::db::Database;
use crate::models::TorrentQuery;
use crate::scraper::RegistryProvider;
use crate::services::metadata_refresh::{
    FieldStatus, MetadataField, MetadataJob, MetadataJobItem, MetadataJobScope, MetadataRefresh,
    MetadataSelection, RefreshItemState, RefreshPhase, RefreshReason, METADATA_BATCH_SIZE,
};
use crate::AppResult;

#[cfg(test)]
mod tests;

const PAGE_SIZE: usize = 10;
const FIELDS: [MetadataField; 4] = [
    MetadataField::Actor,
    MetadataField::Director,
    MetadataField::Tag,
    MetadataField::Category,
];

#[derive(Clone, Debug, Eq, PartialEq)]
struct Library {
    database: String,
    storage: PathBuf,
}

impl From<&AppConfig> for Library {
    fn from(config: &AppConfig) -> Self {
        Self {
            database: config.database_path.clone(),
            storage: config.effective_download_dir(),
        }
    }
}

#[derive(Clone)]
pub(super) enum Scope {
    AllMatches(Box<TorrentQuery>),
    Card(i64, String),
}

enum Action {
    List(usize),
    Open(i64, usize),
    Create {
        scope: Scope,
        fields: Vec<MetadataField>,
        missing_actors: bool,
    },
    Review(i64, i64, bool, Vec<MetadataField>),
    ReviewAll(i64, bool),
    Apply(i64),
    Resume(i64),
    Retry(i64, Option<i64>),
    Discard(i64),
    Tick(i64, RefreshPhase),
}

struct JobPage {
    job: MetadataJob,
    items: Vec<MetadataJobItem>,
    offset: usize,
}

enum Reply {
    Jobs {
        jobs: Vec<MetadataJob>,
        offset: usize,
    },
    Job(JobPage),
}

struct Pending {
    library: Library,
    generation: u64,
    result: Receiver<Result<Reply, String>>,
    stop: Arc<StopSignal>,
    applying: bool,
}

#[derive(Default)]
struct StopSignal {
    requested: AtomicBool,
    #[cfg(test)]
    hook: Option<Arc<dyn Fn(RefreshPhase) + Send + Sync>>,
}

impl StopSignal {
    fn should_stop(&self, _phase: RefreshPhase) -> bool {
        #[cfg(test)]
        if let Some(hook) = &self.hook {
            hook(_phase);
        }
        self.requested.load(Ordering::Acquire)
    }
}

pub(super) struct MetadataRefreshUi {
    open: bool,
    library: Option<Library>,
    generation: u64,
    scope: Option<Scope>,
    missing_actors: bool,
    fields: [bool; 4],
    current: Option<JobPage>,
    saved: Vec<MetadataJob>,
    saved_offset: usize,
    pending: Option<Pending>,
    running: bool,
    error: Option<String>,
    confirm_discard: bool,
    #[cfg(test)]
    hook: Option<Arc<dyn Fn(RefreshPhase) + Send + Sync>>,
}

impl Default for MetadataRefreshUi {
    fn default() -> Self {
        Self {
            open: false,
            library: None,
            generation: 0,
            scope: None,
            missing_actors: true,
            fields: [true, false, false, false],
            current: None,
            saved: Vec::new(),
            saved_offset: 0,
            pending: None,
            running: false,
            error: None,
            confirm_discard: false,
            #[cfg(test)]
            hook: None,
        }
    }
}

impl Drop for MetadataRefreshUi {
    fn drop(&mut self) {
        self.stop();
    }
}

impl MetadataRefreshUi {
    fn stop(&mut self) {
        self.running = false;
        if let Some(pending) = &self.pending {
            pending.stop.requested.store(true, Ordering::Release);
        }
    }

    fn bind(&mut self, config: &AppConfig) {
        let library = Library::from(config);
        if self.library.as_ref() != Some(&library) {
            self.stop();
            let generation = self.generation.wrapping_add(1);
            *self = Self::default();
            self.library = Some(library);
            self.generation = generation;
        }
    }

    pub(super) fn open(
        &mut self,
        ctx: &egui::Context,
        config: &AppConfig,
        provider: &RegistryProvider,
        scope: Scope,
    ) {
        self.bind(config);
        self.open = true;
        if self.scope.is_none() {
            self.missing_actors = matches!(&scope, Scope::AllMatches(_));
        }
        self.scope = Some(scope);
        if self.pending.is_none() && self.current.is_none() {
            self.submit(ctx, config, provider, Action::List(0));
        }
    }

    fn submit(
        &mut self,
        ctx: &egui::Context,
        config: &AppConfig,
        provider: &RegistryProvider,
        action: Action,
    ) {
        let Some(library) = self.library.clone() else {
            return;
        };
        if self.pending.is_some() {
            return;
        }
        let offset = self.current.as_ref().map_or(0, |page| page.offset);
        let applying = matches!(action, Action::Tick(_, RefreshPhase::Applying));
        let stop = Arc::new(StopSignal {
            #[cfg(test)]
            hook: self.hook.clone(),
            ..Default::default()
        });
        let worker_stop = Arc::clone(&stop);
        let (sender, result) = mpsc::sync_channel(1);
        let worker_library = library.clone();
        let config = config.clone();
        let provider = provider.clone();
        let ctx = ctx.clone();
        if let Err(error) = spawn_background(move || {
            let result = execute(
                &worker_library,
                &config,
                &provider,
                action,
                offset,
                &worker_stop,
            )
            .map_err(|error| error.to_string());
            let _ = sender.send(result);
            ctx.request_repaint();
        }) {
            self.running = false;
            self.error = Some(error);
            return;
        }
        self.error = None;
        self.pending = Some(Pending {
            library,
            generation: self.generation,
            result,
            stop,
            applying,
        });
    }

    /// Polled from the workspace even when the Search tab is hidden.
    pub(super) fn poll(
        &mut self,
        ctx: &egui::Context,
        config: &AppConfig,
        provider: &RegistryProvider,
    ) -> bool {
        self.bind(config);
        let Some(pending) = self.pending.as_ref() else {
            return false;
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                Err("The metadata worker stopped. Reopen the job to resume.".into())
            }
        };
        let Some(pending) = self.pending.take() else {
            return false;
        };
        if self.library.as_ref() != Some(&pending.library) || self.generation != pending.generation
        {
            return false;
        }
        let previous_changes = self.current.as_ref().map_or(0, |page| page.job.changed);
        let mut changed = false;
        match result {
            Ok(Reply::Jobs { jobs, offset }) => {
                self.saved = jobs;
                self.saved_offset = offset;
                self.current = None;
                self.running = false;
            }
            Ok(Reply::Job(page)) => {
                changed = pending.applying && page.job.changed > previous_changes;
                self.running &= !page.job.paused
                    && matches!(
                        page.job.phase,
                        RefreshPhase::Previewing | RefreshPhase::Applying
                    );
                self.current = Some(page);
            }
            Err(error) => {
                // A database error can arrive after an earlier card in this batch committed.
                changed = pending.applying;
                self.running = false;
                self.error = Some(error);
            }
        }
        if self.running {
            if let Some(page) = &self.current {
                self.submit(
                    ctx,
                    config,
                    provider,
                    Action::Tick(page.job.id, page.job.phase),
                );
            }
        }
        changed
    }

    pub(super) fn render(
        &mut self,
        ctx: &egui::Context,
        config: &AppConfig,
        provider: &RegistryProvider,
    ) {
        if !self.open {
            return;
        }
        let mut open = self.open;
        let busy = self.pending.is_some();
        let mut action = None;
        egui::Window::new("Reparse metadata")
            .open(&mut open)
            .default_width(670.0)
            .vscroll(true)
            .show(ctx, |ui| {
                if let Some(error) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                if self.running && ui.button("Stop").clicked() {
                    self.stop();
                }
                if busy {
                    ui.spinner();
                }
                if let Some(page) = &self.current {
                    action = render_job(ui, page, busy, self.running, &mut self.confirm_discard);
                } else {
                    ui.add_enabled_ui(!busy, |ui| {
                        action = self.render_start(ui);
                    });
                }
            });
        self.open = open;
        if let Some(action) = action {
            self.running = matches!(
                action,
                Action::Create { .. } | Action::Apply(_) | Action::Resume(_) | Action::Retry(..)
            );
            self.submit(ctx, config, provider, action);
        }
    }

    fn render_start(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let mut action = None;
        if let Some(scope) = &self.scope {
            match scope {
                Scope::AllMatches(_) => {
                    ui.label("Scope · All matches for the applied torrent filters")
                }
                Scope::Card(_, title) => ui.label(format!("Scope · {title}")),
            };
            ui.label("Fill missing fields only");
            ui.checkbox(&mut self.missing_actors, "Missing actors");
            ui.horizontal_wrapped(|ui| {
                for (field, include) in FIELDS.into_iter().zip(&mut self.fields) {
                    ui.checkbox(include, field_name(field));
                }
            });
            if ui
                .add_enabled(
                    self.fields.contains(&true),
                    egui::Button::new("Preview saved pages"),
                )
                .clicked()
            {
                action = Some(Action::Create {
                    scope: scope.clone(),
                    fields: FIELDS
                        .into_iter()
                        .zip(self.fields)
                        .filter_map(|(field, include)| include.then_some(field))
                        .collect(),
                    missing_actors: self.missing_actors,
                });
            }
        }
        ui.separator();
        ui.heading("Saved jobs");
        if self.saved.is_empty() {
            ui.label("No saved jobs in this library.");
        }
        for job in self.saved.iter().take(PAGE_SIZE) {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "Job {} · {} cards · {}{}",
                    job.id,
                    job.total,
                    phase_name(job.phase),
                    if job.paused { " · Stopped" } else { "" }
                ));
                if ui.push_id(job.id, |ui| ui.button("Open")).inner.clicked() {
                    action = Some(Action::Open(job.id, 0));
                }
            });
        }
        if let Some(offset) = pagination(
            ui,
            self.saved_offset,
            self.saved.len() > PAGE_SIZE,
            "saved-jobs",
        ) {
            action = Some(Action::List(offset));
        }
        action
    }
}

fn render_job(
    ui: &mut egui::Ui,
    page: &JobPage,
    busy: bool,
    running: bool,
    confirm_discard: &mut bool,
) -> Option<Action> {
    let job = &page.job;
    let id = job.id;
    let mut action = None;
    ui.heading(format!("Job {id} · {}", phase_name(job.phase)));
    let all_fields = job
        .fields
        .iter()
        .map(|field| field_name(*field))
        .collect::<Vec<_>>()
        .join(", ");
    ui.label(format!(
        "{} · {} cards · {all_fields} · Fill missing fields only",
        scope_name(job.scope),
        job.total
    ));
    if job.total == 0 {
        ui.label("No cards matched this selection.");
    }
    match job.phase {
        RefreshPhase::Previewing => {
            let complete = job.total - job.pending_preview;
            show_progress(ui, complete, job.total, "previewed");
        }
        RefreshPhase::Applying => {
            show_progress(ui, job.total - job.pending_apply, job.total, "resolved");
        }
        RefreshPhase::Review | RefreshPhase::Complete => {}
    }
    ui.label(format!(
        "{} changed · {} unchanged · {} skipped · {} failed",
        job.changed, job.unchanged, job.skipped, job.failed
    ));
    ui.label(format!(
        "Added · {} actors · {} directors · {} tags · {} categories",
        job.added.actor, job.added.director, job.added.tag, job.added.category
    ));

    ui.add_enabled_ui(!busy && !running, |ui| {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Saved jobs").clicked() {
                *confirm_discard = false;
                action = Some(Action::List(0));
            }
            if matches!(job.phase, RefreshPhase::Previewing | RefreshPhase::Applying) &&
                ui.button("Resume").clicked()
            {
                action = Some(Action::Resume(id));
            }
            if job.phase == RefreshPhase::Review {
                if ui.button("Select all").clicked() {
                    action = Some(Action::ReviewAll(id, true));
                }
                if ui.button("Clear selection").clicked() {
                    action = Some(Action::ReviewAll(id, false));
                }
                let approved = job.eligible + job.pending_apply;
                if ui.add_enabled(approved > 0, egui::Button::new(format!("Apply ({approved})"))).clicked() {
                    action = Some(Action::Apply(id));
                }
            }
            if job.phase == RefreshPhase::Complete && job.failed > 0 && ui.button("Retry failed").clicked() {
                action = Some(Action::Retry(id, None));
            }
            if ui.button("Discard job").clicked() {
                *confirm_discard = true;
            }
        });
        if *confirm_discard {
            ui.horizontal_wrapped(|ui| {
                ui.label("Discard removes this job’s review and progress. Committed changes stay in the library.");
                if ui.button("Discard").clicked() {
                    *confirm_discard = false;
                    action = Some(Action::Discard(id));
                }
                if ui.button("Keep job").clicked() {
                    *confirm_discard = false;
                }
            });
        }
    });
    if running || job.paused {
        ui.weak("Stop keeps changes that have already committed.");
    }
    ui.separator();
    for item in &page.items {
        let title = item.title.as_deref().unwrap_or("Unavailable card");
        egui::CollapsingHeader::new(format!(
            "{title} · #{} · {}",
            item.page_id,
            item_state(item.state)
        ))
        .id_salt((id, item.page_id))
        .default_open(job.total == 1)
        .show(ui, |ui| {
            if let Some(parser) = &item.parser {
                ui.label(format!(
                    "Parser · {} {}",
                    parser.extension_id, parser.version
                ));
            }
            if let Some(reason) = item.reason {
                ui.label(reason_text(reason));
            }
            let reviewing =
                !busy && job.phase == RefreshPhase::Review && item.state == RefreshItemState::Ready;
            let (mut included, mut fields) = (item.included, item.included_fields.clone());
            if reviewing {
                ui.checkbox(&mut included, "Include this card");
            }
            for field in &item.fields {
                ui.horizontal_wrapped(|ui| {
                    let name = field_name(field.field);
                    if reviewing && field.status == FieldStatus::Available {
                        let mut checked = fields.contains(&field.field);
                        if ui
                            .add_enabled(included, egui::Checkbox::new(&mut checked, name))
                            .changed()
                        {
                            fields.retain(|kind| *kind != field.field);
                            if checked {
                                fields.push(field.field);
                            }
                        }
                    } else {
                        ui.strong(name);
                    }
                    if let Some(note) = field_note(field.status) {
                        ui.weak(note);
                    }
                    if field.excluded_values > 0 {
                        ui.weak(format!("{} manually removed", field.excluded_values));
                    }
                });
                if !field.values.is_empty() {
                    ui.label(
                        field
                            .values
                            .iter()
                            .map(|value| value.value.as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                }
            }
            if included != item.included || fields != item.included_fields {
                action = Some(Action::Review(id, item.page_id, included, fields));
            }
            if job.phase == RefreshPhase::Complete
                && item.state == RefreshItemState::Failed
                && ui
                    .add_enabled(!busy, egui::Button::new("Retry this card"))
                    .clicked()
            {
                action = Some(Action::Retry(id, Some(item.page_id)));
            }
        });
    }
    ui.add_enabled_ui(!busy && !running, |ui| {
        if let Some(offset) = pagination(
            ui,
            page.offset,
            page.offset + PAGE_SIZE < job.total,
            "job-items",
        ) {
            action = Some(Action::Open(id, offset));
        }
    });
    action
}

fn pagination(ui: &mut egui::Ui, offset: usize, more: bool, id: &str) -> Option<usize> {
    ui.push_id(id, |ui| {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(offset > 0, egui::Button::new("Previous"))
                .clicked()
            {
                return Some(offset.saturating_sub(PAGE_SIZE));
            }
            if ui.add_enabled(more, egui::Button::new("Next")).clicked() {
                return Some(offset + PAGE_SIZE);
            }
            None
        })
        .inner
    })
    .inner
}

fn show_progress(ui: &mut egui::Ui, done: usize, total: usize, verb: &str) {
    let fraction = done as f32 / total.max(1) as f32;
    ui.add(egui::ProgressBar::new(fraction).text(format!("{done} / {total} {verb}")));
}

fn field_name(field: MetadataField) -> &'static str {
    match field {
        MetadataField::Actor => "Actors",
        MetadataField::Director => "Directors",
        MetadataField::Tag => "Tags",
        MetadataField::Category => "Categories",
    }
}

fn phase_name(phase: RefreshPhase) -> &'static str {
    match phase {
        RefreshPhase::Previewing => "Previewing",
        RefreshPhase::Review => "Review",
        RefreshPhase::Applying => "Applying",
        RefreshPhase::Complete => "Complete",
    }
}

fn scope_name(scope: MetadataJobScope) -> &'static str {
    match scope {
        MetadataJobScope::Unrecorded => "Saved selection",
        MetadataJobScope::Explicit => "Selected cards",
        MetadataJobScope::ExplicitMissingActors => "Selected cards missing actors",
        MetadataJobScope::Filters => "All matching results",
        MetadataJobScope::FiltersMissingActors => "All matching results missing actors",
    }
}

fn item_state(state: RefreshItemState) -> &'static str {
    match state {
        RefreshItemState::PendingPreview => "Waiting for preview",
        RefreshItemState::Ready => "Ready",
        RefreshItemState::PendingApply => "Waiting to apply",
        RefreshItemState::Changed => "Changed",
        RefreshItemState::Unchanged => "Unchanged",
        RefreshItemState::Skipped => "Skipped",
        RefreshItemState::Failed => "Failed",
    }
}

fn field_note(status: FieldStatus) -> Option<&'static str> {
    match status {
        FieldStatus::Available => None,
        FieldStatus::Filled => Some("Already filled"),
        FieldStatus::Suppressed => Some("Hidden by a manual removal"),
        FieldStatus::RemovedValues => Some("Every proposed value was removed manually"),
        FieldStatus::NoValues => Some("No values found"),
    }
}

fn reason_text(reason: RefreshReason) -> &'static str {
    match reason {
        RefreshReason::Missing => "The saved card is unavailable.",
        RefreshReason::Stale => {
            "The card, saved HTML or parser changed. Retry to generate a fresh preview."
        }
        RefreshReason::Busy => {
            "A scrape or move owns this card. Retry when that operation finishes."
        }
        RefreshReason::Filled => "The selected fields already contain metadata.",
        RefreshReason::Protected => "Manual removals prevent these additions.",
        RefreshReason::NoValues => "The saved page did not yield any selected metadata.",
        RefreshReason::Deselected => "Excluded during review.",
        RefreshReason::ParserUnavailable => {
            "Enable an installed parser for this source, then retry."
        }
        RefreshReason::Unsupported => {
            "This parser cannot replay the saved page. Retry after installing a compatible version."
        }
        RefreshReason::MissingHtml => "This card has no saved HTML.",
        RefreshReason::NeedsLiveFetch => {
            "This parser needs another site response to extract metadata."
        }
        RefreshReason::Limit => "The saved page exceeded the parser’s offline limits.",
        RefreshReason::ParseError => "The parser could not read this saved page.",
        RefreshReason::StorageError => {
            "The library could not finish this card. Retry after checking storage."
        }
    }
}

fn execute(
    library: &Library,
    config: &AppConfig,
    provider: &RegistryProvider,
    action: Action,
    offset: usize,
    stop: &StopSignal,
) -> AppResult<Reply> {
    let database = Database::new(&library.database);
    database.initialize()?;
    let refresh = MetadataRefresh::new(database, provider, config);
    let page = |job: MetadataJob, offset| {
        let items = refresh.items(job.id, offset, PAGE_SIZE)?;
        Ok(Reply::Job(JobPage { job, items, offset }))
    };
    let list = |offset| {
        Ok(Reply::Jobs {
            jobs: refresh.jobs(offset, PAGE_SIZE + 1)?,
            offset,
        })
    };
    match action {
        Action::List(offset) => list(offset),
        Action::Open(id, offset) => page(refresh.job(id)?, offset),
        Action::Create {
            scope,
            fields,
            missing_actors,
        } => {
            let id;
            let selection = match &scope {
                Scope::AllMatches(query) => MetadataSelection::AppliedFilters {
                    query,
                    storage_root: Some(&library.storage),
                },
                Scope::Card(page_id, _) => {
                    id = [*page_id];
                    MetadataSelection::PageIds(&id)
                }
            };
            page(
                refresh.create_selected_job(selection, &fields, missing_actors)?,
                0,
            )
        }
        Action::Review(id, item, included, fields) => {
            refresh.set_review(id, item, included, &fields)?;
            page(refresh.job(id)?, offset)
        }
        Action::ReviewAll(id, included) => {
            refresh.set_all_reviews(id, included)?;
            page(refresh.job(id)?, offset)
        }
        Action::Apply(id) => page(refresh.begin_apply(id)?, offset),
        Action::Resume(id) => page(refresh.resume_job(id)?, offset),
        Action::Retry(id, item) => {
            let job = match item {
                Some(item) => refresh.retry_item(id, item)?,
                None => refresh.retry_failed(id)?,
            };
            page(job, offset)
        }
        Action::Discard(id) => {
            refresh.discard_job(id)?;
            list(0)
        }
        Action::Tick(id, RefreshPhase::Previewing) => {
            let job = shared_async_runtime()?.block_on(refresh.preview_batch_until(
                id,
                METADATA_BATCH_SIZE,
                || stop.should_stop(RefreshPhase::Previewing),
            ))?;
            if job.phase == RefreshPhase::Review && job.eligible == 0 && job.pending_apply == 0 {
                page(refresh.begin_apply(id)?, offset)
            } else {
                page(job, offset)
            }
        }
        Action::Tick(id, RefreshPhase::Applying) => page(
            refresh.apply_batch_until(id, METADATA_BATCH_SIZE, || {
                stop.should_stop(RefreshPhase::Applying)
            })?,
            offset,
        ),
        Action::Tick(_, _) => Err("This metadata job phase does not have background work.".into()),
    }
}
