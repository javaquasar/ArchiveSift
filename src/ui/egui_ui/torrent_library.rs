use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;

use super::app_window::{
    filter_chip, filter_value_chips, replace_last_token, site_selector, suggestion_choice,
};
use super::background_executor::spawn_background;
use super::creator_filter::CreatorFilter;
use super::download_status::DownloadStatus;
use super::metadata_refresh::{MetadataRefreshUi, Scope as MetadataScope};
use super::preview_loader::{
    ImageLoadMode, PreviewLoader, PreviewRequestDisposition, PreviewSource,
};
use super::texture_cache::SizedLruCache;
use crate::app::{parse_comma_list, AppConfig};
use crate::db::Database;
use crate::models::{
    torrent_year_bounds, RatingOptions, RatingSort, TorrentCard, TorrentEdit, TorrentFacet,
    TorrentField, TorrentImage, TorrentQuery, TorrentSummaryPage, TORRENT_UNAVAILABLE_NOTICE,
    TORRENT_VIDEO_FIELDS,
};
use crate::scraper::RegistryProvider;
use crate::services::torrent_library::{
    generated_directory, MoveProgress, TorrentLibrary, TorrentMovePlan,
};
use crate::services::SearchService;
use eframe::egui;

const MAX_COVER_PAGES: usize = 2;
const COVER_TEXTURE_MAX_SIDE: u32 = 2048;
const COVER_CACHE_BYTES: usize = MAX_COVER_PAGES * (COVER_TEXTURE_MAX_SIDE as usize).pow(2) * 4;

#[derive(Default)]
struct Filters {
    title: String,
    filename: String,
    video: String,
    text: String,
    site: String,
    studio: String,
    actors: String,
    creators: CreatorFilter,
    tags: String,
    genres: String,
    categories: String,
    year: String,
    missing_torrent: bool,
    not_downloaded_only: bool,
    rating: RatingOptions,
    facet_suggestions: HashMap<TorrentFacet, (String, Vec<String>)>,
    offset: usize,
}
impl Filters {
    fn query(&self) -> TorrentQuery {
        TorrentQuery {
            title: self.title.trim().into(),
            filename: self.filename.trim().into(),
            video: self.video.trim().into(),
            text: self.text.trim().into(),
            site_key: self.site.clone(),
            studio: self.studio.trim().into(),
            actors: parse_comma_list(&self.actors),
            creators: self.creators.values(),
            tags: parse_comma_list(&self.tags),
            genres: parse_comma_list(&self.genres),
            categories: parse_comma_list(&self.categories),
            year: self.year.trim().into(),
            missing_torrent: self.missing_torrent,
            not_downloaded_only: self.not_downloaded_only,
            rating: self.rating,
            offset: self.offset,
        }
    }

    fn facet_value(&mut self, facet: TorrentFacet) -> &mut String {
        match facet {
            TorrentFacet::Studio => &mut self.studio,
            TorrentFacet::Tag => &mut self.tags,
            TorrentFacet::Genre => &mut self.genres,
        }
    }

    fn facet_query(&self, facet: TorrentFacet) -> &str {
        match facet {
            TorrentFacet::Studio => self.studio.trim(),
            TorrentFacet::Tag => self.tags.rsplit(',').next().unwrap_or_default().trim(),
            TorrentFacet::Genre => self.genres.rsplit(',').next().unwrap_or_default().trim(),
        }
    }

    fn facet_changed(
        &mut self,
        facet: TorrentFacet,
        config: &AppConfig,
    ) -> Option<crate::ui::UiCommand> {
        self.facet_suggestions.remove(&facet);
        let query = self.facet_query(facet);
        (!query.is_empty()).then(|| crate::ui::UiCommand::SuggestTorrentFacet {
            database_path: config.database_path.clone(),
            facet,
            query: query.into(),
        })
    }

    fn render_facet_suggestions(&mut self, ui: &mut egui::Ui, facet: TorrentFacet) {
        let choice = self
            .facet_suggestions
            .get(&facet)
            .filter(|(query, _)| query == self.facet_query(facet))
            .and_then(|(_, suggestions)| suggestion_choice(ui, suggestions));
        if let Some(choice) = choice {
            let value = self.facet_value(facet);
            *value = match facet {
                TorrentFacet::Studio => choice,
                TorrentFacet::Tag | TorrentFacet::Genre => replace_last_token(value, &choice),
            };
            self.facet_suggestions.remove(&facet);
        }
    }
}

fn torrent_filter_count(query: &TorrentQuery) -> usize {
    usize::from(!query.site_key.is_empty())
        + usize::from(!query.text.is_empty())
        + usize::from(!query.studio.is_empty())
        + usize::from(!query.year.is_empty())
        + usize::from(!query.filename.is_empty())
        + usize::from(!query.video.is_empty())
        + usize::from(query.missing_torrent)
        + usize::from(query.not_downloaded_only)
        + usize::from(query.rating.minimum.is_some())
        + query.actors.len()
        + query.tags.len()
        + query.genres.len()
        + query.categories.len()
        + query.creators.len()
}

#[derive(Default, Clone)]
struct Suggestions {
    studios: Vec<String>,
    tags: Vec<String>,
    categories: Vec<String>,
}
enum Outcome {
    Recovered,
    FolderLocated(std::path::PathBuf),
    Loaded(TorrentSummaryPage, Suggestions, Option<TorrentCard>),
    Selected(TorrentCard),
    Planned(TorrentMovePlan),
    Saved(TorrentCard),
    PrimaryImageSaved(TorrentCard),
    DownloadStatusSaved { page_id: i64, downloaded: bool },
}
enum Message {
    Progress(MoveProgress),
    Finished(u64, Result<Outcome, String>),
}

pub(super) struct TorrentLibraryUi {
    handoff: Option<Vec<i64>>,
    checked_cards: std::collections::BTreeSet<i64>,
    pending_command: Option<crate::ui::UiCommand>,
    filters: Filters,
    applied: TorrentQuery,
    torrent_batch_size: usize,
    filters_open: bool,
    details_open: bool,
    editing: bool,
    description: Option<(String, String)>,
    page: TorrentSummaryPage,
    selected: Option<Arc<TorrentCard>>,
    cover_count: usize,
    edit: TorrentEdit,
    folder_name: String,
    inputs: [String; 3],
    actor_input: String,
    actor_suggestions: Vec<String>,
    suggestions: Suggestions,
    refresh_suggestions: bool,
    organize: bool,
    organize_available: bool,
    plan: Option<Arc<TorrentMovePlan>>,
    receiver: Option<Receiver<Message>>,
    pub(super) busy: bool,
    loaded: bool,
    reload: bool,
    status: Option<String>,
    error: Option<String>,
    changed: bool,
    recovering: bool,
    pub(super) startup_error: Option<String>,
    loader: Option<PreviewLoader>,
    textures: SizedLruCache<String, egui::TextureHandle>,
    cover_textures: SizedLruCache<String, egui::TextureHandle>,
    viewer_request: Option<i64>,
    metadata: MetadataRefreshUi,
    reload_during_edit: bool,
    editor_conflict: bool,
    catalog_generation: u64,
    reopen_card: Option<i64>,
}

impl Default for TorrentLibraryUi {
    fn default() -> Self {
        Self {
            handoff: None,
            checked_cards: Default::default(),
            pending_command: None,
            filters: Filters::default(),
            applied: TorrentQuery::default(),
            torrent_batch_size: 10,
            filters_open: false,
            details_open: false,
            editing: false,
            description: None,
            page: TorrentSummaryPage {
                cards: vec![],
                total: 0,
            },
            selected: None,
            cover_count: 0,
            edit: TorrentEdit::default(),
            folder_name: String::new(),
            inputs: Default::default(),
            actor_input: String::new(),
            actor_suggestions: Vec::new(),
            suggestions: Suggestions::default(),
            refresh_suggestions: true,
            organize: false,
            organize_available: false,
            plan: None,
            receiver: None,
            busy: false,
            loaded: false,
            reload: false,
            status: None,
            error: None,
            changed: false,
            recovering: false,
            startup_error: None,
            loader: None,
            textures: SizedLruCache::new(96, 48 * 1024 * 1024),
            cover_textures: SizedLruCache::new(MAX_COVER_PAGES, COVER_CACHE_BYTES),
            viewer_request: None,
            metadata: MetadataRefreshUi::default(),
            reload_during_edit: false,
            editor_conflict: false,
            catalog_generation: 0,
            reopen_card: None,
        }
    }
}

impl TorrentLibraryUi {
    pub(super) fn take_handoff(&mut self) -> Option<Vec<i64>> {
        self.handoff.take()
    }
    pub(super) fn take_command(&mut self) -> Option<crate::ui::UiCommand> {
        self.pending_command.take()
    }

    pub(super) fn apply_page_rating(&mut self, page_id: i64, rating: Option<u8>) {
        if let Some(summary) = self
            .page
            .cards
            .iter_mut()
            .find(|card| card.page_id == page_id)
        {
            summary.rating = rating;
        }
        if let Some(card) = self
            .selected
            .as_mut()
            .filter(|card| card.page_id == page_id)
        {
            Arc::make_mut(card).rating = rating;
        }
        if self.applied.rating != RatingOptions::default() {
            self.applied.offset = 0;
            self.reload = true;
        } else if self.busy {
            self.reload = true;
        }
    }

    pub(super) fn apply_torrent_downloaded(&mut self, page_id: i64, downloaded: bool) {
        if let Some(summary) = self
            .page
            .cards
            .iter_mut()
            .find(|card| card.page_id == page_id)
        {
            summary.is_downloaded = downloaded;
        }
        if let Some(card) = self
            .selected
            .as_mut()
            .filter(|card| card.page_id == page_id)
        {
            Arc::make_mut(card).is_downloaded = downloaded;
        }
        if self.applied.not_downloaded_only {
            self.applied.offset = 0;
            self.reload = true;
        }
    }

    pub(super) fn invalidate_agent_edits(&mut self, overflowed: bool) {
        self.catalog_generation = self.catalog_generation.wrapping_add(1);
        if overflowed {
            self.applied.offset = 0;
        }
        self.reload |= self.busy || overflowed;
        self.reload_during_edit |= self.reload;
    }

    fn preserve_visible_flags(&self, card: &mut TorrentCard) {
        if let Some(current) = self
            .selected
            .as_ref()
            .filter(|current| current.page_id == card.page_id)
        {
            card.rating = current.rating;
            card.is_downloaded = current.is_downloaded;
        }
    }

    pub(super) fn take_description(&mut self) -> Option<(String, String)> {
        self.description.take()
    }

    pub(super) fn take_viewer_request(&mut self) -> Option<(i64, i64)> {
        let image_id = self.viewer_request.take()?;
        Some((self.selected.as_ref()?.page_id, image_id))
    }

    pub(super) fn viewer_card(&self, page_id: i64) -> Option<Arc<TorrentCard>> {
        self.selected
            .as_ref()
            .filter(|card| card.page_id == page_id)
            .cloned()
    }

    pub(super) fn viewer_primary_image(&self, card: &TorrentCard) -> Option<i64> {
        if self.editing {
            self.edit.primary_image_id
        } else {
            card.primary_image_id
        }
    }

    pub(super) fn can_change_primary_image(&self) -> bool {
        !self.busy && self.plan.is_none()
    }

    pub(super) fn viewer_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(super) fn set_viewer_primary_image(
        &mut self,
        ctx: &egui::Context,
        config: &AppConfig,
        card: Arc<TorrentCard>,
        image_id: Option<i64>,
    ) {
        if !self.can_change_primary_image() {
            return;
        }
        if self.editing {
            self.edit.primary_image_id = image_id;
            return;
        }

        let library = TorrentLibrary::new(
            Database::new(&config.database_path),
            config.effective_download_dir(),
        );
        self.status = Some("Saving main image…".into());
        self.job(ctx, move |_, _| {
            library
                .set_primary_image(&card, image_id)
                .map(Outcome::PrimaryImageSaved)
                .map_err(|error| error.to_string())
        });
    }

    pub(super) fn can_open_card(&self) -> bool {
        !self.busy && !self.editing
    }

    pub(super) fn begin_torrent_batch(&mut self) -> bool {
        if self.busy || self.editing {
            return false;
        }
        self.busy = true;
        self.error = None;
        self.status = Some("Finding cards with missing .torrent files…".into());
        true
    }

    pub(super) fn finish_torrent_batch(
        &mut self,
        limit: usize,
        result: Result<usize, String>,
    ) -> String {
        self.busy = false;
        self.status = None;
        match result {
            Ok(queued) => {
                let message = if queued == 0 {
                    "No matching missing .torrent files to queue. Check the filters and enabled extensions.".into()
                } else {
                    format!("Queued {queued} of {limit} requested .torrent downloads.")
                };
                self.status = Some(message.clone());
                message
            }
            Err(error) => {
                let message = format!("Could not queue missing .torrent files: {error}");
                self.error = Some(message.clone());
                message
            }
        }
    }

    pub(super) fn open_card(&mut self, ctx: &egui::Context, config: &AppConfig, id: i64) {
        if !self.can_open_card() {
            return;
        }
        let database = Database::new(&config.database_path);
        self.job(ctx, move |_, _| {
            database
                .torrent_card(id)
                .map(Outcome::Selected)
                .map_err(|error| error.to_string())
        });
    }

    pub(super) fn page_download_finished(&mut self, url: &str) {
        let selected = self
            .selected
            .as_ref()
            .is_some_and(|card| card.page_url == url);
        if self.applied.missing_torrent
            || selected
            || self.page.cards.iter().any(|card| card.page_url == url)
        {
            self.reload = true;
        }
        if selected {
            self.invalidate_previews();
        }
    }

    pub(super) fn set_creator_suggestions(
        &mut self,
        database: &str,
        query: &str,
        values: Vec<String>,
    ) {
        self.filters
            .creators
            .set_suggestions(database, query, values);
    }

    pub(super) fn set_actor_suggestions(&mut self, query: &str, suggestions: &[String]) {
        if self.editing && self.actor_input.trim() == query {
            self.actor_suggestions = suggestions.to_vec();
        }
    }

    pub(super) fn poll_metadata(
        &mut self,
        ctx: &egui::Context,
        config: &AppConfig,
        provider: &RegistryProvider,
    ) -> bool {
        if !self.metadata.poll(ctx, config, provider) {
            return false;
        }
        self.actor_suggestions.clear();
        self.filters.facet_suggestions.clear();
        self.filters.creators.invalidate_suggestions();
        if self.editing && !self.actor_input.trim().is_empty() {
            self.pending_command
                .get_or_insert_with(|| crate::ui::UiCommand::SuggestActors {
                    database_path: config.database_path.clone(),
                    query: self.actor_input.trim().to_owned(),
                });
        }
        self.refresh_suggestions = true;
        self.reload = true;
        self.reload_during_edit = true;
        true
    }

    pub(super) fn set_facet_suggestions(
        &mut self,
        facet: TorrentFacet,
        query: &str,
        values: Vec<String>,
    ) {
        if self.filters.facet_query(facet) == query {
            self.filters
                .facet_suggestions
                .insert(facet, (query.into(), values));
        }
    }

    pub(super) fn recover_on_start(&mut self, ctx: &egui::Context, config: &AppConfig) {
        self.recovering = true;
        let library = TorrentLibrary::new(
            Database::new(&config.database_path),
            config.effective_download_dir(),
        );
        self.job(ctx, move |_, _| {
            library
                .recover()
                .map(|_| Outcome::Recovered)
                .map_err(|e| e.to_string())
        });
    }

    /// Polled even while a different tab is visible, so completion unlocks settings.
    pub(super) fn poll(&mut self) -> bool {
        while let Some(message) = self.receiver.as_ref().and_then(|r| r.try_recv().ok()) {
            match message {
                Message::Progress(p) => {
                    self.status = Some(format!("Moving files: {} / {}", p.completed, p.total))
                }
                Message::Finished(generation, result) => {
                    self.busy = false;
                    self.receiver = None;
                    let stale = self.catalog_generation != generation;
                    match result {
                        Ok(Outcome::Recovered) => (),
                        Ok(Outcome::FolderLocated(folder)) => {
                            self.status = None;
                            if let Err(error) = super::app_window::open_folder(&folder) {
                                self.error =
                                    Some(format!("Could not open {}: {error}", folder.display()));
                            }
                        }
                        Err(error) => {
                            if self.recovering {
                                self.startup_error = Some(error.clone());
                            }
                            self.error = Some(error);
                            self.plan = None;
                            self.status = None;
                        }
                        Ok(Outcome::Loaded(..)) if stale => {}
                        Ok(Outcome::Loaded(page, suggestions, card)) => {
                            self.page = page;
                            self.suggestions = suggestions;
                            self.refresh_suggestions = false;
                            self.loaded = true;
                            if self.editing {
                                self.editor_conflict =
                                    self.selected.as_ref().is_some_and(|draft| {
                                        card.as_ref().is_none_or(|current| {
                                            current.revision != draft.revision
                                        })
                                    });
                                if let (Some(draft), Some(current)) = (&mut self.selected, &card) {
                                    if draft.page_id == current.page_id {
                                        let draft = Arc::make_mut(draft);
                                        draft.rating = current.rating;
                                        draft.is_downloaded = current.is_downloaded;
                                    }
                                }
                            } else {
                                let details_open = self.details_open;
                                if let Some(card) = card {
                                    self.select(card);
                                } else {
                                    self.selected = None;
                                }
                                self.details_open = details_open && self.selected.is_some();
                            }
                        }
                        Ok(Outcome::Selected(card)) if stale => {
                            self.reopen_card = Some(card.page_id);
                            self.status = None;
                        }
                        Ok(Outcome::Selected(card)) => {
                            self.select(card);
                            self.status = None;
                        }
                        Ok(Outcome::Planned(plan)) => {
                            self.plan = Some(Arc::new(plan));
                            self.status = None;
                        }
                        Ok(Outcome::Saved(mut card)) => {
                            if stale {
                                self.preserve_visible_flags(&mut card);
                            }
                            self.select(card);
                            self.plan = None;
                            self.changed = true;
                            self.reload = true;
                            self.refresh_suggestions = true;
                            self.status = Some("Card saved. File paths updated.".into());
                            self.invalidate_previews();
                        }
                        Ok(Outcome::PrimaryImageSaved(mut card)) => {
                            if stale {
                                self.preserve_visible_flags(&mut card);
                            }
                            self.edit.primary_image_id = card.primary_image_id;
                            self.cover_count = leading_covers(&card);
                            self.selected = Some(Arc::new(card));
                            self.status = Some("Main image saved.".into());
                        }
                        Ok(Outcome::DownloadStatusSaved {
                            page_id,
                            downloaded,
                        }) => {
                            if !stale {
                                self.apply_torrent_downloaded(page_id, downloaded);
                            }
                            self.status = None;
                        }
                    }
                    self.recovering = false;
                }
            }
        }
        std::mem::take(&mut self.changed)
    }

    fn select(&mut self, card: impl Into<Arc<TorrentCard>>) {
        let card = card.into();
        self.edit = TorrentEdit::from(card.as_ref());
        self.edit.actors = Some(card.values("actor"));
        self.edit.directors = Some(card.values("director"));
        self.edit.description = Some(card.value("description").into());
        self.edit.full_description = Some(card.value("full_description").into());
        self.edit.details = TorrentField::ALL
            .into_iter()
            .map(|field| (field, field.value(&card).to_owned()))
            .collect();
        self.actor_input.clear();
        self.actor_suggestions.clear();
        self.folder_name = card.directory_name().unwrap_or("").to_owned();
        self.organize_available = needs_organization(&card);
        self.cover_count = leading_covers(&card);
        self.selected = Some(card);
        self.details_open = true;
        self.editing = false;
        self.editor_conflict = false;
        self.inputs = Default::default();
        self.organize = false;
        self.plan = None;
        self.viewer_request = None;
    }

    fn draft_edit(&self, card: &TorrentCard) -> TorrentEdit {
        let mut edit = self.edit.clone();
        edit.details
            .retain(|field, value| value.trim() != field.value(card));
        edit.actors = edit.actors.filter(|values| *values != card.values("actor"));
        edit.directors = edit
            .directors
            .filter(|values| *values != card.values("director"));
        edit.description = edit
            .description
            .filter(|value| value != card.value("description"));
        edit.full_description = edit
            .full_description
            .filter(|value| value != card.value("full_description"));
        if !edit.regenerate_folder && self.folder_name != card.directory_name().unwrap_or("") {
            edit.folder_name = Some(self.folder_name.clone());
        }
        edit
    }

    fn job(
        &mut self,
        ctx: &egui::Context,
        work: impl FnOnce(SyncSender<Message>, egui::Context) -> Result<Outcome, String>
            + Send
            + 'static,
    ) {
        let (tx, rx) = mpsc::sync_channel(8);
        self.receiver = Some(rx);
        self.busy = true;
        self.error = None;
        let ctx = ctx.clone();
        let generation = self.catalog_generation;
        if let Err(error) = spawn_background(move || {
            let result = work(tx.clone(), ctx.clone());
            let _ = tx.send(Message::Finished(generation, result));
            ctx.request_repaint();
        }) {
            self.busy = false;
            self.receiver = None;
            if self.recovering {
                self.startup_error = Some(error.clone());
            }
            self.recovering = false;
            self.error = Some(error);
            self.status = None;
        }
    }

    fn set_downloaded(
        &mut self,
        ctx: &egui::Context,
        config: &AppConfig,
        page_id: i64,
        downloaded: bool,
    ) {
        let database = Database::new(&config.database_path);
        self.status = Some("Saving download status…".into());
        self.job(ctx, move |_, _| {
            SearchService::new(database)
                .set_torrent_downloaded(page_id, downloaded)
                .map(|()| Outcome::DownloadStatusSaved {
                    page_id,
                    downloaded,
                })
                .map_err(|error| format!("Could not save download status: {error}"))
        });
    }

    fn load(&mut self, ctx: &egui::Context, config: &AppConfig) {
        self.loaded = true;
        let database = Database::new(&config.database_path);
        let root = config.effective_download_dir();
        let query = self.applied.clone();
        let selected = self.selected.as_ref().map(|card| card.page_id);
        let cached_suggestions = (!self.refresh_suggestions).then(|| self.suggestions.clone());
        self.reload = false;
        self.reload_during_edit = false;
        self.job(ctx, move |_, _| {
            let run = || -> crate::AppResult<Outcome> {
                database.initialize()?;
                TorrentLibrary::new(database.clone(), &root).recover()?;
                let page = SearchService::new(database.clone()).search_torrent_summaries(
                    &query,
                    Some(&root),
                    None,
                )?;
                let card = selected.map(|id| database.torrent_card(id)).transpose()?;
                let suggestions = if let Some(cached) = cached_suggestions {
                    cached
                } else {
                    Suggestions {
                        studios: database.suggest_attribute_values("studio", "", 500)?,
                        tags: database.suggest_attribute_values("tag", "", 500)?,
                        categories: database.suggest_attribute_values("category", "", 500)?,
                    }
                };
                Ok(Outcome::Loaded(page, suggestions, card))
            };
            run().map_err(|e| e.to_string())
        });
    }

    pub(super) fn render_with_downloads(
        &mut self,
        ui: &mut egui::Ui,
        config: &AppConfig,
        sites: &[String],
        downloads: &mut DownloadStatus,
        can_rate: bool,
        provider: &RegistryProvider,
    ) {
        if self.can_open_card() {
            if let Some(id) = self.reopen_card.take() {
                self.open_card(ui.ctx(), config, id);
            }
        }
        if (!self.loaded || self.reload) && !self.busy && (!self.editing || self.reload_during_edit)
        {
            self.load(ui.ctx(), config);
        }
        self.install_previews(ui.ctx());
        self.render_filters(ui, config, sites);
        if self.busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    self.status
                        .as_deref()
                        .unwrap_or("Loading / checking files…"),
                );
            });
        } else if let Some(status) = &self.status {
            ui.label(status);
        }
        if let Some(error) = &self.error {
            ui.colored_label(egui::Color32::RED, error);
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("{} torrent cards", self.page.total));
            ui.menu_button("Reparse metadata", |ui| {
                if ui.button("All matching results").clicked() {
                    self.metadata.open(ui.ctx(), config, provider, MetadataScope::AllMatches(Box::new(self.applied.clone())));
                    ui.close_menu();
                }
                if let Some(card) = &self.selected {
                    if ui.button("Selected card").clicked() {
                        self.metadata.open(ui.ctx(), config, provider, MetadataScope::Card(card.page_id, card.content_title().to_owned()));
                        ui.close_menu();
                    }
                }
            });
            if ui
                .add_enabled(
                    !self.busy && !self.editing && self.plan.is_none() && self.applied.offset > 0,
                    egui::Button::new("Previous"),
                )
                .clicked()
            {
                self.applied.offset = self.applied.offset.saturating_sub(40);
                self.load(ui.ctx(), config);
            }
            if ui
                .add_enabled(
                    !self.busy
                        && !self.editing
                        && self.plan.is_none()
                        && self.applied.offset + 40 < self.page.total,
                    egui::Button::new("Next"),
                )
                .clicked()
            {
                self.applied.offset += 40;
                self.load(ui.ctx(), config);
            }
            ui.separator();
            ui.label("Batch size");
            ui.add(egui::DragValue::new(&mut self.torrent_batch_size).range(1..=usize::MAX));
            if ui
                .add_enabled(
                    self.can_open_card()
                        && self.page.total > 0
                        && config.has_download_folder(),
                    egui::Button::new("Download missing .torrent files"),
                )
                .on_hover_text(
                    "Queue up to this many missing .torrent files across all pages of the applied search.",
                )
                .clicked()
            {
                self.pending_command = Some(crate::ui::UiCommand::DownloadMissingTorrentFiles {
                    query: self.applied.clone(),
                    limit: self.torrent_batch_size,
                });
            }
        });
        ui.separator();
        if !self.checked_cards.is_empty() {
            ui.horizontal_wrapped(|ui| {
                let visible = self
                    .page
                    .cards
                    .iter()
                    .filter(|card| self.checked_cards.contains(&card.page_id))
                    .count();
                ui.label(format!(
                    "{} selected · {} outside this page",
                    self.checked_cards.len(),
                    self.checked_cards.len() - visible
                ));
                if ui
                    .add_enabled(
                        !self.busy
                            && config.peerlume.enabled
                            && !self.checked_cards.is_empty()
                            && self.checked_cards.len() <= 100,
                        egui::Button::new("Download selected in PeerLume"),
                    )
                    .clicked()
                {
                    self.handoff = Some(self.checked_cards.iter().copied().collect());
                }
                if ui.button("Clear selection").clicked() {
                    self.checked_cards.clear();
                }
            });
        }
        let height = ui.available_height();
        let selected = self.details_open && self.selected.is_some();
        if selected && ui.available_width() >= 820.0 {
            ui.columns(2, |columns| {
                self.render_cards(&mut columns[0], config, height, downloads, can_rate);
                self.render_details(&mut columns[1], config, height, downloads, can_rate);
            });
        } else if selected {
            if !self.editing && ui.button("Back to torrent cards").clicked() {
                self.details_open = false;
                ui.ctx().request_repaint();
            }
            self.render_details(ui, config, ui.available_height(), downloads, can_rate);
        } else {
            self.render_cards(ui, config, height, downloads, can_rate);
        }
        self.confirm(ui.ctx(), config);
        self.metadata.render(ui.ctx(), config, provider);
    }

    fn render_cards(
        &mut self,
        ui: &mut egui::Ui,
        config: &AppConfig,
        height: f32,
        downloads: &DownloadStatus,
        can_rate: bool,
    ) {
        egui::ScrollArea::vertical()
            .id_salt("torrent_cards")
            .max_height(height)
            .show(ui, |ui| {
                let mut choose = None;
                let mut open_folder = None;
                let mut download_change = None;
                let can_act = !self.busy && !self.editing && self.plan.is_none();
                for card in &self.page.cards {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        let mut checked = self.checked_cards.contains(&card.page_id);
                        if ui.checkbox(&mut checked, "Select for PeerLume").changed() {
                            if checked {
                                self.checked_cards.insert(card.page_id);
                            } else {
                                self.checked_cards.remove(&card.page_id);
                            }
                        }
                        ui.set_width(ui.available_width());
                        if ui
                            .add_enabled(
                                !self.busy && !self.editing && self.plan.is_none(),
                                egui::Button::new(&card.content_title).wrap().selected(
                                    self.selected
                                        .as_ref()
                                        .is_some_and(|c| c.page_id == card.page_id),
                                ),
                            )
                            .clicked()
                        {
                            choose = Some(card.page_id);
                        }
                        ui.label(format!(
                            "{} · {}",
                            card.site_key,
                            if card.primary_studio.is_empty() {
                                "Unknown studio"
                            } else {
                                &card.primary_studio
                            }
                        ));
                        ui.horizontal_wrapped(|ui| {
                            if let Some(rating) = super::rating::result_stars(
                                ui,
                                card.page_id,
                                "Release rating",
                                card.rating,
                                can_rate && can_act,
                            ) {
                                self.pending_command = Some(crate::ui::UiCommand::SetPageRating {
                                    page_id: card.page_id,
                                    rating,
                                });
                            }
                            if let Some(downloaded) =
                                downloaded_checkbox(ui, card.is_downloaded, can_rate && can_act)
                            {
                                download_change = Some((card.page_id, downloaded));
                            }
                            let image_count = match card.image_count {
                                0 => "No images".into(),
                                1 => "1 image".into(),
                                count => format!("{count} images"),
                            };
                            let attachment_count = match card.attachment_count {
                                0 => "No attachments".into(),
                                1 => "1 attachment".into(),
                                count => format!("{count} attachments"),
                            };
                            ui.weak(format!("{attachment_count} · {image_count}"));
                            if folder_button(
                                ui,
                                config,
                                !self.busy && !self.editing && self.plan.is_none(),
                            ) {
                                open_folder = Some(card.page_id);
                            }
                            if self.applied.missing_torrent
                                && torrent_file_button(
                                    ui,
                                    config,
                                    can_act,
                                    downloads,
                                    &card.page_url,
                                )
                            {
                                self.pending_command =
                                    Some(crate::ui::UiCommand::DownloadTorrentFile {
                                        url: card.page_url.clone(),
                                    });
                            }
                        });
                        if self.applied.missing_torrent {
                            if let Some(message) = downloads.result_for(&card.page_url) {
                                ui.weak(message);
                            }
                        }
                    });
                }
                if let Some((id, downloaded)) = download_change {
                    self.set_downloaded(ui.ctx(), config, id, downloaded);
                } else if let Some(id) = open_folder {
                    self.locate_folder(ui.ctx(), config, id);
                } else if let Some(id) = choose {
                    if self
                        .selected
                        .as_ref()
                        .is_some_and(|card| card.page_id == id)
                    {
                        self.details_open = true;
                        ui.ctx().request_repaint();
                    } else {
                        self.open_card(ui.ctx(), config, id);
                    }
                }
                if self.page.total == 0 && !self.busy {
                    if self.applied == TorrentQuery::default() {
                        ui.label(
                            "Download a page containing a torrent or magnet to create a card.",
                        );
                    } else {
                        ui.label("No torrents match these filters.");
                        if ui.button("Reset filters").clicked() {
                            self.filters = Filters::default();
                            self.search_from_first_page(ui.ctx(), config);
                        }
                    }
                }
            });
    }

    fn render_details(
        &mut self,
        ui: &mut egui::Ui,
        config: &AppConfig,
        height: f32,
        downloads: &mut DownloadStatus,
        can_rate: bool,
    ) {
        egui::ScrollArea::vertical()
            .id_salt((
                "torrent_details",
                self.editing,
                self.selected.as_ref().map(|card| card.page_id),
            ))
            .max_height(height)
            .show(ui, |ui| self.details(ui, config, downloads, can_rate));
    }

    fn render_filters(&mut self, ui: &mut egui::Ui, config: &AppConfig, sites: &[String]) {
        let draft = self.filters.query();
        let count = torrent_filter_count(&draft);
        let query = self.applied.clone();
        let dirty = TorrentQuery {
            offset: query.offset,
            ..draft
        } != query;
        let applied_count = torrent_filter_count(&query)
            + usize::from(!query.title.is_empty())
            + usize::from(query.rating.sort != RatingSort::Newest);
        let width = ui.available_width();
        let can_search = !self.busy && !self.editing && self.plan.is_none();
        ui.add_enabled_ui(can_search, |ui| {
            ui.horizontal_wrapped(|ui| {
                let title = ui.add(
                    egui::TextEdit::singleline(&mut self.filters.title)
                        .hint_text("Movie title")
                        .desired_width((width * 0.32).clamp(105.0, 320.0)),
                );
                site_selector(ui, "torrent_site_filter", &mut self.filters.site, sites);
                let tags = ui.add(
                    egui::TextEdit::singleline(&mut self.filters.tags)
                        .hint_text("Tags")
                        .desired_width(105.0),
                );
                if tags.changed() {
                    self.pending_command = self.filters.facet_changed(TorrentFacet::Tag, config);
                }
                super::rating::search_controls(ui, &mut self.filters.rating);
                ui.checkbox(&mut self.filters.not_downloaded_only, "Not downloaded")
                    .on_hover_text("Show releases without the Downloaded checkmark.");
                ui.checkbox(&mut self.filters.missing_torrent, "Missing .torrent");
                let enter = (title.lost_focus() || tags.lost_focus())
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui
                    .button(if dirty { "Apply filters" } else { "Run Search" })
                    .clicked()
                    || enter
                {
                    self.search_from_first_page(ui.ctx(), config);
                }
                if ui.button(format!("Filters ({count})")).clicked() {
                    self.filters_open = !self.filters_open;
                }
            });
            self.filters.render_facet_suggestions(ui, TorrentFacet::Tag);
            if applied_count > 0 {
                let mut removed = false;
                ui.add_enabled_ui(!dirty, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.weak("Applied");
                        let mut remaining = 6;
                        if query.rating.sort != RatingSort::Newest
                            && filter_chip(
                                ui,
                                "Sort",
                                super::rating::sort_label(query.rating.sort),
                                &mut remaining,
                            )
                        {
                            self.filters.rating.sort = RatingSort::Newest;
                            removed = true;
                        }
                        if query.not_downloaded_only
                            && filter_chip(ui, "Status", "Not downloaded", &mut remaining)
                        {
                            self.filters.not_downloaded_only = false;
                            removed = true;
                        }
                        if query.missing_torrent
                            && filter_chip(ui, "File", "Missing .torrent", &mut remaining)
                        {
                            self.filters.missing_torrent = false;
                            removed = true;
                        }
                        if let Some(minimum) = query.rating.minimum {
                            if filter_chip(ui, "Rating", &format!("{minimum}★+"), &mut remaining)
                            {
                                self.filters.rating.minimum = None;
                                removed = true;
                            }
                        }
                        for (label, field, value) in [
                            ("Title", &mut self.filters.title, &query.title),
                            ("Filename", &mut self.filters.filename, &query.filename),
                            ("Video / audio", &mut self.filters.video, &query.video),
                            ("Text", &mut self.filters.text, &query.text),
                            ("Site", &mut self.filters.site, &query.site_key),
                            ("Studio", &mut self.filters.studio, &query.studio),
                            ("Year", &mut self.filters.year, &query.year),
                        ] {
                            if !value.is_empty() && filter_chip(ui, label, value, &mut remaining) {
                                field.clear();
                                removed = true;
                            }
                        }
                        removed |= filter_value_chips(
                            ui,
                            "Actor",
                            &mut self.filters.actors,
                            &query.actors,
                            &mut remaining,
                        );
                        removed |= filter_value_chips(
                            ui,
                            "Tag",
                            &mut self.filters.tags,
                            &query.tags,
                            &mut remaining,
                        );
                        removed |= filter_value_chips(
                            ui,
                            "Genre",
                            &mut self.filters.genres,
                            &query.genres,
                            &mut remaining,
                        );
                        removed |= filter_value_chips(
                            ui,
                            "Category",
                            &mut self.filters.categories,
                            &query.categories,
                            &mut remaining,
                        );
                        for value in &query.creators {
                            if filter_chip(ui, "Creator", value, &mut remaining) {
                                self.filters.creators.remove(value);
                                removed = true;
                            }
                        }
                        if applied_count > 6 {
                            ui.weak(format!("+{}", applied_count - 6));
                        }
                    })
                });
                if removed {
                    self.search_from_first_page(ui.ctx(), config);
                }
            }
        });

        if self.filters_open {
            let ctx = ui.ctx().clone();
            let mut open = self.filters_open;
            egui::Window::new("Torrent filters")
                .open(&mut open)
                .default_width(360.0)
                .max_width((ctx.screen_rect().width() - 24.0).max(160.0))
                .vscroll(true)
                .show(&ctx, |ui| {
                    ui.add_enabled_ui(can_search, |ui| {
                        ui.label("File name contains");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.filters.filename)
                                .hint_text("Part of a file name"),
                        );
                        ui.label("Video / audio");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.filters.video)
                                .hint_text("2160p H.264 AAC"),
                        );
                        for (label, facet) in [
                            ("Studio", TorrentFacet::Studio),
                            ("Genres (comma separated)", TorrentFacet::Genre),
                        ] {
                            ui.label(label);
                            if ui
                                .text_edit_singleline(self.filters.facet_value(facet))
                                .changed()
                            {
                                self.pending_command = self.filters.facet_changed(facet, config);
                            }
                            self.filters.render_facet_suggestions(ui, facet);
                        }
                        for (label, value) in [
                            ("Actors (comma separated)", &mut self.filters.actors),
                            ("Categories (comma separated)", &mut self.filters.categories),
                            ("Any text", &mut self.filters.text),
                        ] {
                            ui.label(label);
                            ui.text_edit_singleline(value);
                        }
                        ui.label("Year or range");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.filters.year)
                                .hint_text("2024 or 2018–2024")
                                .char_limit(24),
                        );
                        if let Err(error) = torrent_year_bounds(&self.filters.year) {
                            ui.colored_label(ui.visuals().error_fg_color, error);
                        }
                        ui.label("Director / Author");
                        let size = [ui.available_width(), ui.spacing().interact_size.y];
                        if let Some(command) =
                            self.filters.creators.input(ui, size, &config.database_path)
                        {
                            self.pending_command = Some(command);
                        }
                        if self.filters.creators.has_suggestions() {
                            self.filters.creators.render_suggestions(ui);
                        }
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Apply filters").clicked()
                                && self.search_from_first_page(ui.ctx(), config)
                            {
                                self.filters_open = false;
                            }
                            if ui.button("Reset filters").clicked() {
                                self.filters = Filters::default();
                            }
                        });
                    });
                });
            self.filters_open &= open;
        }
    }

    fn search_from_first_page(&mut self, ctx: &egui::Context, config: &AppConfig) -> bool {
        let mut query = self.filters.query();
        if let Err(error) = torrent_year_bounds(&query.year) {
            self.error = Some(error.into());
            return false;
        }
        self.filters.offset = 0;
        query.offset = 0;
        if self.applied != query {
            self.selected = None;
            self.details_open = false;
            self.page = TorrentSummaryPage {
                cards: Vec::new(),
                total: 0,
            };
        }
        self.applied = query;
        self.refresh_suggestions = true;
        self.load(ctx, config);
        true
    }

    fn details(
        &mut self,
        ui: &mut egui::Ui,
        config: &AppConfig,
        downloads: &mut DownloadStatus,
        can_rate: bool,
    ) {
        let Some(card) = self.selected.clone() else {
            return;
        };
        ui.add(
            egui::Label::new(card.content_title())
                .wrap()
                .selectable(true),
        );
        if self.editing {
            self.render_editor(ui, config, &card);
            return;
        }
        ui.horizontal_wrapped(|ui| {
            if let Some(rating) =
                super::rating::edit_stars(ui, "Release rating", card.rating, can_rate && !self.busy)
            {
                self.pending_command = Some(crate::ui::UiCommand::SetPageRating {
                    page_id: card.page_id,
                    rating,
                });
            }
            if let Some(downloaded) = downloaded_checkbox(
                ui,
                card.is_downloaded,
                can_rate && !self.busy && self.plan.is_none(),
            ) {
                self.set_downloaded(ui.ctx(), config, card.page_id, downloaded);
            }
        });
        if card.content_title() != card.title {
            ui.collapsing("Full page title", |ui| {
                ui.add(egui::Label::new(&card.title).wrap().selectable(true));
            });
        }
        ui.horizontal_wrapped(|ui| {
            if !card.primary_studio.is_empty() {
                ui.strong(&card.primary_studio);
            }
            if let Some(year) = crate::fs::torrent::production_year(&card.attributes) {
                ui.label(year.to_string());
            }
        });
        ui.horizontal_wrapped(|ui| {
            if folder_button(ui, config, !self.busy) {
                self.locate_folder(ui.ctx(), config, card.page_id);
            }
            if torrent_file_button(ui, config, !self.busy, downloads, &card.page_url) {
                self.pending_command = Some(crate::ui::UiCommand::DownloadTorrentFile {
                    url: card.page_url.clone(),
                });
            }
            if ui
                .add_enabled(
                    !self.busy && config.peerlume.enabled,
                    egui::Button::new("Download in PeerLume"),
                )
                .on_disabled_hover_text("Enable PeerLume in Settings → Integrations.")
                .clicked()
            {
                self.handoff = Some(vec![card.page_id]);
            }
            if ui
                .add_enabled(
                    !self.busy && !downloads.is_pending(&card.page_url),
                    egui::Button::new("Edit"),
                )
                .clicked()
            {
                self.editing = true;
                ui.ctx().request_repaint();
            }
            ui.hyperlink_to("Open source page", &card.page_url);
        });
        if downloads.render(ui, config, card.page_id, &card.page_url) {
            self.pending_command = Some(crate::ui::UiCommand::RepairPageImages {
                url: card.page_url.clone(),
            });
        }
        if let Some(notice) = card
            .attributes
            .iter()
            .find(|a| a.kind == "notice" && a.label == TORRENT_UNAVAILABLE_NOTICE)
        {
            ui.label(egui::RichText::new(&notice.value).color(ui.visuals().warn_fg_color));
        }
        for (kind, label) in [
            ("description", "Description"),
            ("full_description", "Full description"),
            ("media_info", "MediaInfo"),
            ("release_details", "Release details"),
        ] {
            let mut text = card
                .attributes
                .iter()
                .filter(|attribute| attribute.kind == kind && !attribute.value.trim().is_empty())
                .map(|attribute| attribute.value.as_str())
                .peekable();
            if text.peek().is_some() && ui.button(label).clicked() {
                let title = if matches!(kind, "media_info" | "release_details") {
                    format!("{} · {label}", card.title)
                } else {
                    card.title.clone()
                };
                self.description = Some((title, text.collect::<Vec<_>>().join("\n\n")));
            }
        }
        self.render_gallery(ui, config, &card);
        for field in TorrentField::ALL
            .into_iter()
            .filter(|field| *field != TorrentField::Title)
        {
            let value = field.value(&card);
            if !value.is_empty() {
                ui.label(format!("{} · {}", field.label(), value));
            }
        }
        if card.attributes.iter().any(|attribute| {
            TORRENT_VIDEO_FIELDS
                .iter()
                .any(|(kind, _)| attribute.kind == *kind)
        }) {
            egui::CollapsingHeader::new("Video and audio")
                .default_open(true)
                .show(ui, |ui| {
                    for (kind, label) in TORRENT_VIDEO_FIELDS {
                        for attribute in card.attributes.iter().filter(|a| a.kind == kind) {
                            ui.label(format!("{label} · {}", attribute.value));
                        }
                    }
                });
        }
        for kind in [
            "actor",
            "director",
            "author",
            "photographer",
            "creator",
            "tag",
            "genre",
            "category",
        ] {
            let values = card.values(kind);
            if !values.is_empty() {
                ui.label(format!("{}: {}", kind, values.join(", ")));
            }
        }
        ui.collapsing("Files", |ui| {
            if let Some(directory) = &card.directory {
                ui.add(egui::Label::new(directory).wrap().selectable(true));
            }
            for attachment in &card.attachments {
                ui.horizontal_wrapped(|ui| {
                    ui.label(&attachment.filename);
                    if ui.button("Show file").clicked() {
                        super::app_window::open_in_explorer(
                            &config
                                .effective_download_dir()
                                .join(&attachment.local_file_path),
                        );
                    }
                    if attachment.source_url.starts_with("magnet:")
                        && ui.button("Copy magnet").clicked()
                    {
                        ui.ctx().copy_text(attachment.source_url.clone());
                    }
                });
                if !attachment.contents.is_empty() {
                    ui.push_id(&attachment.filename, |ui| {
                        ui.collapsing(
                            format!("{} files in torrent", attachment.contents.len()),
                            |ui| {
                                let row_height = ui.text_style_height(&egui::TextStyle::Body);
                                egui::ScrollArea::vertical().max_height(180.0).show_rows(
                                    ui,
                                    row_height,
                                    attachment.contents.len(),
                                    |ui, range| {
                                        for filename in &attachment.contents[range] {
                                            ui.add(egui::Label::new(filename).truncate());
                                        }
                                    },
                                );
                            },
                        );
                    });
                }
            }
        });
    }

    fn render_gallery(&mut self, ui: &mut egui::Ui, config: &AppConfig, card: &TorrentCard) {
        if card.images.is_empty() {
            return;
        }
        let cover_count = self.cover_count.min(card.images.len());
        let primary_index = if cover_count > 0 {
            ui.heading("Cover");
            for row in card.images[..cover_count].chunks(2) {
                ui.columns(row.len(), |columns| {
                    for (ui, image) in columns.iter_mut().zip(row) {
                        self.preview(
                            ui,
                            config,
                            image,
                            egui::vec2(ui.available_width().max(1.0), f32::INFINITY),
                            ImageLoadMode::Original,
                        );
                        if self.editing {
                            self.primary_image_checkbox(ui, image.image_id);
                        }
                    }
                });
            }
            None
        } else {
            let preferred = if self.editing {
                self.edit.primary_image_id
            } else {
                card.primary_image_id
            };
            let index = preferred
                .and_then(|id| card.images.iter().position(|image| image.image_id == id))
                .unwrap_or_default();
            let image = &card.images[index];
            self.preview(
                ui,
                config,
                image,
                egui::vec2(280.0, 200.0),
                ImageLoadMode::Preview,
            );
            if self.editing {
                self.primary_image_checkbox(ui, image.image_id);
            }
            Some(index)
        };
        let count = card.images.len() - cover_count - usize::from(primary_index.is_some());
        if count == 0 {
            return;
        }
        if cover_count > 0 {
            ui.heading("Screenshots");
        }
        let columns = (ui.available_width() / 118.0).floor().max(1.0) as usize;
        egui::ScrollArea::vertical()
            .id_salt(("torrent_thumbnails", card.page_id))
            .max_height(280.0)
            .show_rows(ui, 92.0, count.div_ceil(columns), |ui, rows| {
                for row in rows {
                    ui.horizontal(|ui| {
                        for slot in row * columns..((row + 1) * columns).min(count) {
                            let index = cover_count
                                + slot
                                + usize::from(primary_index.is_some_and(|index| slot >= index));
                            let image = &card.images[index];
                            ui.allocate_ui(egui::vec2(110.0, 92.0), |ui| {
                                self.preview(
                                    ui,
                                    config,
                                    image,
                                    egui::vec2(70.0, 60.0),
                                    ImageLoadMode::Preview,
                                );
                                if self.editing {
                                    self.primary_image_checkbox(ui, image.image_id);
                                }
                            });
                        }
                    });
                }
            });
    }

    fn locate_folder(&mut self, ctx: &egui::Context, config: &AppConfig, page_id: i64) {
        let library = TorrentLibrary::new(
            Database::new(&config.database_path),
            config.effective_download_dir(),
        );
        self.status = Some("Locating saved folder…".into());
        self.job(ctx, move |_, _| {
            library
                .local_folder(page_id)
                .map(Outcome::FolderLocated)
                .map_err(|error| error.to_string())
        });
    }

    fn render_editor(&mut self, ui: &mut egui::Ui, config: &AppConfig, card: &Arc<TorrentCard>) {
        let mut cancel = false;
        if self.editor_conflict {
            ui.colored_label(ui.visuals().error_fg_color,
                "The saved card changed while you were editing. Your draft is still open. Cancel edits to reload the current card.");
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !self.busy && self.plan.is_none() && !self.editor_conflict,
                    egui::Button::new("Review and save"),
                )
                .clicked()
            {
                let library = TorrentLibrary::new(
                    Database::new(&config.database_path),
                    config.effective_download_dir(),
                );
                let edit = self.draft_edit(card);
                let organize = self.organize;
                let id = card.page_id;
                let revision = card.revision;
                self.job(ui.ctx(), move |_, _| {
                    library
                        .prepare(id, revision, edit, organize)
                        .map(Outcome::Planned)
                        .map_err(|error| error.to_string())
                });
            }
            cancel = ui
                .add_enabled(
                    !self.busy && self.plan.is_none(),
                    egui::Button::new("Cancel edits"),
                )
                .clicked();
        });
        if cancel {
            self.reload |= self.editor_conflict;
            self.select(Arc::clone(card));
            ui.ctx().request_repaint();
            return;
        }
        ui.separator();
        ui.add_enabled_ui(!self.busy && self.plan.is_none(), |ui| {
            ui.collapsing("Catalog metadata", |ui| {
                for field in TorrentField::ALL {
                    ui.label(field.label());
                    let hint = match field {
                        TorrentField::Release => "YYYY or YYYY-MM-DD",
                        TorrentField::Duration => "HH:MM:SS",
                        _ => "",
                    };
                    ui.add(
                        egui::TextEdit::singleline(self.edit.details.entry(field).or_default())
                            .hint_text(hint)
                            .desired_width(f32::INFINITY)
                            .char_limit(512),
                    );
                }
            });
            ui.collapsing("Descriptions and people", |ui| {
                self.render_descriptions_and_people(ui, config)
            });
        });
        ui.add_enabled_ui(!self.busy && self.plan.is_none(), |ui| {
            self.render_gallery(ui, config, card);
        });
        ui.add_enabled_ui(!self.busy && self.plan.is_none(), |ui| {
            ui.label("Folder name");
            ui.add_enabled(
                !self.edit.regenerate_folder,
                egui::TextEdit::singleline(&mut self.folder_name)
                    .desired_width(f32::INFINITY)
                    .hint_text("Generated from title and year")
                    .char_limit(120),
            );
            ui.checkbox(
                &mut self.edit.regenerate_folder,
                "Rename folder using catalog title and year",
            );
            if self.edit.regenerate_folder
                || [TorrentField::Title, TorrentField::Release]
                    .into_iter()
                    .any(|field| {
                        self.edit
                            .details
                            .get(&field)
                            .is_some_and(|value| value.trim() != field.value(card))
                    })
            {
                let suggested = generated_directory(card, &self.edit);
                if let Some(name) = suggested.file_name() {
                    ui.weak(format!("Suggested folder · {}", name.to_string_lossy()));
                }
            }
            ui.weak(
                "Review and save previews the new folder. Confirm and move transfers all files.",
            );
            egui::ComboBox::from_label("Primary studio")
                .selected_text(if self.edit.primary_studio.is_empty() {
                    "Unknown studio"
                } else {
                    &self.edit.primary_studio
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.edit.primary_studio,
                        String::new(),
                        "Unknown studio",
                    );
                    for studio in &self.edit.studios {
                        ui.selectable_value(&mut self.edit.primary_studio, studio.clone(), studio);
                    }
                });
            values_editor(
                ui,
                "Studios / companies",
                &mut self.edit.studios,
                &mut self.inputs[0],
                &self.suggestions.studios,
            );
            values_editor(
                ui,
                "Tags",
                &mut self.edit.tags,
                &mut self.inputs[1],
                &self.suggestions.tags,
            );
            values_editor(
                ui,
                "Categories",
                &mut self.edit.categories,
                &mut self.inputs[2],
                &self.suggestions.categories,
            );
            if self.organize_available {
                ui.checkbox(
                    &mut self.organize,
                    "Organize existing files into a studio folder",
                );
            }
            if self.edit.primary_studio != card.primary_studio {
                ui.label(
                    "Saving the new primary studio will move this card's files after confirmation.",
                );
            }
        });
    }

    fn render_descriptions_and_people(&mut self, ui: &mut egui::Ui, config: &AppConfig) {
        for (label, text, rows) in [
            ("Description", &mut self.edit.description, 3),
            ("Full description", &mut self.edit.full_description, 8),
        ] {
            ui.label(label);
            ui.add(
                egui::TextEdit::multiline(text.get_or_insert_with(String::new))
                    .desired_width(f32::INFINITY)
                    .desired_rows(rows),
            );
        }
        ui.label("Actors");
        let actors = self.edit.actors.get_or_insert_with(Vec::new);
        if actors.is_empty() {
            ui.weak("No actors listed.");
        }
        let mut removed = None;
        for (index, actor) in actors.iter_mut().enumerate() {
            ui.push_id(("actor", index), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(actor)
                            .char_limit(256)
                            .hint_text("Actor name"),
                    );
                    if ui.small_button(format!("Remove {actor}")).clicked() {
                        removed = Some(index);
                    }
                });
            });
        }
        if let Some(index) = removed {
            actors.remove(index);
        }
        let mut choice = None;
        ui.horizontal_wrapped(|ui| {
            let input = ui.add(
                egui::TextEdit::singleline(&mut self.actor_input)
                    .hint_text("Find or enter an actor")
                    .char_limit(256),
            );
            if input.changed() {
                self.actor_suggestions.clear();
                if !self.actor_input.trim().is_empty() {
                    self.pending_command = Some(crate::ui::UiCommand::SuggestActors {
                        database_path: config.database_path.clone(),
                        query: self.actor_input.trim().to_owned(),
                    });
                }
            }
            let can_add = actors.len() < 200 && !self.actor_input.trim().is_empty();
            if ui
                .add_enabled(can_add, egui::Button::new("Add actor"))
                .clicked()
                || (can_add
                    && input.lost_focus()
                    && ui.input(|input| input.key_pressed(egui::Key::Enter)))
            {
                choice = Some(self.actor_input.trim().to_owned());
            }
        });
        ui.horizontal_wrapped(|ui| {
            for actor in self
                .actor_suggestions
                .iter()
                .filter(|name| !actors.iter().any(|actor| actor.eq_ignore_ascii_case(name)))
                .take(8)
            {
                if ui
                    .add_enabled(actors.len() < 200, egui::Button::new(actor))
                    .clicked()
                {
                    choice = Some(actor.clone());
                }
            }
        });
        if let Some(actor) = choice {
            if !actors.iter().any(|name| name.eq_ignore_ascii_case(&actor)) {
                actors.push(actor);
            }
            self.actor_input.clear();
            self.actor_suggestions.clear();
        }
        ui.label("Directors");
        let directors = self.edit.directors.get_or_insert_with(Vec::new);
        let mut removed = None;
        for (index, name) in directors.iter_mut().enumerate() {
            ui.push_id(index, |ui| {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(name)
                            .hint_text("Director name")
                            .char_limit(256),
                    );
                    if ui.small_button("Remove director").clicked() {
                        removed = Some(index);
                    }
                });
            });
        }
        if let Some(index) = removed {
            directors.remove(index);
        }
        if ui
            .add_enabled(directors.len() < 200, egui::Button::new("Add director"))
            .clicked()
        {
            directors.push(String::new());
        }
    }

    fn confirm(&mut self, ctx: &egui::Context, config: &AppConfig) {
        let Some(plan) = self.plan.clone() else {
            return;
        };
        let mut cancel = false;
        egui::Window::new("Confirm card changes")
            .collapsible(false)
            .resizable(true)
            .default_width(650.0)
            .show(ctx, |ui| {
                ui.label(format!(
                    "Primary studio: {}",
                    if plan.edit.primary_studio.is_empty() {
                        "Unknown studio"
                    } else {
                        &plan.edit.primary_studio
                    }
                ));
                let image_number = self.selected.as_ref().and_then(|card| {
                    card.images
                        .iter()
                        .position(|image| Some(image.image_id) == plan.edit.primary_image_id)
                });
                ui.label(match image_number {
                    Some(index) => format!("Main image: image {}", index + 1),
                    None => "Main image: automatic (first image)".into(),
                });
                ui.label("From:");
                ui.add(
                    egui::Label::new(
                        plan.from_directory
                            .as_deref()
                            .map(|path| {
                                config
                                    .effective_download_dir()
                                    .join(path)
                                    .display()
                                    .to_string()
                            })
                            .unwrap_or_else(|| "Existing individual file locations".into()),
                    )
                    .wrap()
                    .selectable(true),
                );
                ui.label("To:");
                ui.add(
                    egui::Label::new(
                        plan.to_directory
                            .as_deref()
                            .map(|p| {
                                config
                                    .effective_download_dir()
                                    .join(p)
                                    .display()
                                    .to_string()
                            })
                            .unwrap_or_else(|| "Keep current locations".into()),
                    )
                    .wrap()
                    .selectable(true),
                );
                ui.label(format!(
                    "{} files to move · {} bytes",
                    plan.files.len(),
                    plan.files.iter().map(|f| f.size).sum::<u64>()
                ));
                if plan.description_export.is_some() {
                    ui.label("Update description.txt");
                }
                egui::ScrollArea::vertical()
                    .max_height(200.0)
                    .show(ui, |ui| {
                        for file in &plan.files {
                            ui.label(format!("{} → {}", file.from, file.to));
                        }
                    });
                ui.add_enabled_ui(!self.busy, |ui| {
                    if self.editor_conflict {
                        ui.colored_label(ui.visuals().error_fg_color,
                            "The saved card changed. Cancel this confirmation to return to your draft.");
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!self.editor_conflict, egui::Button::new(if plan.files.is_empty() {
                                    "Confirm and save"
                                } else {
                                    "Confirm and move"
                                }))
                            .clicked()
                        {
                            let library = TorrentLibrary::new(
                                Database::new(&config.database_path),
                                config.effective_download_dir(),
                            );
                            let plan = plan.as_ref().clone();
                            self.job(ctx, move |tx, ctx| {
                                library
                                    .apply(plan, |p| {
                                        let _ = tx.try_send(Message::Progress(p));
                                        ctx.request_repaint();
                                    })
                                    .map(Outcome::Saved)
                                    .map_err(|e| e.to_string())
                            });
                        }
                        if ui.button("Cancel").clicked() {
                            cancel = true;
                        }
                    });
                });
            });
        if cancel {
            self.plan = None;
        }
    }

    fn install_previews(&mut self, ctx: &egui::Context) {
        let Some(loader) = &mut self.loader else {
            return;
        };
        let ready = loader.drain_ready_up_to(4);
        if ready.len() == 4 {
            ctx.request_repaint();
        }
        for preview in ready {
            let texture = ctx.load_texture(&preview.key, preview.image, Default::default());
            self.preview_cache(preview.mode)
                .insert(preview.key, texture, preview.estimated_bytes);
        }
    }

    fn preview_cache(
        &mut self,
        mode: ImageLoadMode,
    ) -> &mut SizedLruCache<String, egui::TextureHandle> {
        match mode {
            ImageLoadMode::Preview => &mut self.textures,
            ImageLoadMode::Original => &mut self.cover_textures,
        }
    }

    fn invalidate_previews(&mut self) {
        self.textures.clear();
        self.cover_textures.clear();
        if let Some(loader) = &mut self.loader {
            loader.advance_generation();
        }
    }

    fn primary_image_checkbox(&mut self, ui: &mut egui::Ui, image_id: i64) {
        ui.push_id(("primary_image", image_id), |ui| {
            let mut selected = self.edit.primary_image_id == Some(image_id);
            if ui.add_enabled(
                !self.busy && self.plan.is_none(),
                egui::Checkbox::new(&mut selected, "Main image"),
            ).on_hover_text("Choose this image as the card preview. Save with Review and save; clear the choice to use the first image automatically.").changed() {
                self.edit.primary_image_id = selected.then_some(image_id);
            }
        });
    }

    fn preview(
        &mut self,
        ui: &mut egui::Ui,
        config: &AppConfig,
        image: &TorrentImage,
        size: egui::Vec2,
        mode: ImageLoadMode,
    ) {
        let mut mode = mode;
        let mut key = preview_key(image, mode);
        if mode == ImageLoadMode::Original
            && self
                .loader
                .as_ref()
                .is_some_and(|loader| loader.is_unavailable(&key))
        {
            mode = ImageLoadMode::Preview;
            key = preview_key(image, mode);
        }
        if let Some(texture) = self.preview_cache(mode).get(&key) {
            if ui
                .add(
                    egui::Image::new(texture)
                        .fit_to_original_size(1.0)
                        .max_size(size)
                        .sense(egui::Sense::click()),
                )
                .clicked()
            {
                self.viewer_request = Some(image.image_id);
            }
        } else {
            let request = self.loader.get_or_insert_with(PreviewLoader::new).request(
                PreviewSource {
                    key,
                    image_id: image.image_id,
                    base_dir: config.effective_download_dir(),
                    thumb_dir: config.thumb_dir(),
                    local_file_path: image.local_file_path.clone(),
                    thumbnail_path: image.thumbnail_path.clone(),
                    mode,
                    max_side: (mode == ImageLoadMode::Original).then_some(COVER_TEXTURE_MAX_SIDE),
                },
                ui.ctx(),
            );
            ui.label(if request == PreviewRequestDisposition::Unavailable {
                "Image unavailable"
            } else {
                "Image preview…"
            });
        }
    }
}

fn preview_key(image: &TorrentImage, mode: ImageLoadMode) -> String {
    let kind = match mode {
        ImageLoadMode::Preview => "torrent",
        ImageLoadMode::Original => "torrent:original",
    };
    format!(
        "{kind}:{}:{}",
        image.image_id,
        image.local_file_path.as_deref().unwrap_or("")
    )
}

fn leading_covers(card: &TorrentCard) -> usize {
    let Some(directory) = &card.directory else {
        return 0;
    };
    let prefix = format!(
        "{}/images/",
        directory.replace('\\', "/").trim_end_matches('/')
    )
    .to_ascii_lowercase();
    let mut leading = 0;
    for (index, image) in card.images.iter().enumerate() {
        let Some(path) = image.local_file_path.as_deref() else {
            continue;
        };
        let normalized = path.replace('\\', "/").to_ascii_lowercase();
        if let Some(relative) = normalized
            .strip_prefix(&prefix)
            .filter(|path| !path.is_empty())
        {
            if relative.contains('/') {
                // A short ungrouped prefix before the first section can be a cover.
                return leading;
            }
            if index == leading {
                leading += 1;
                if leading > MAX_COVER_PAGES {
                    // Collections can have ungrouped screenshots before their first section.
                    return 0;
                }
            }
        }
    }
    0
}

fn downloaded_checkbox(ui: &mut egui::Ui, mut downloaded: bool, enabled: bool) -> Option<bool> {
    ui.add_enabled(enabled, egui::Checkbox::new(&mut downloaded, "Downloaded"))
        .on_hover_text("Mark whether you have downloaded the release content.")
        .changed()
        .then_some(downloaded)
}

fn folder_button(ui: &mut egui::Ui, config: &AppConfig, enabled: bool) -> bool {
    let configured = config.has_download_folder();
    let response = ui
        .add_enabled(enabled && configured, egui::Button::new("Open folder"))
        .on_hover_text("Open the folder containing this release's local files");
    if !configured {
        response
            .on_disabled_hover_text("Set the download folder in Settings → Storage.")
            .clicked()
    } else {
        response.clicked()
    }
}

fn torrent_file_button(
    ui: &mut egui::Ui,
    config: &AppConfig,
    enabled: bool,
    downloads: &DownloadStatus,
    url: &str,
) -> bool {
    let pending = downloads.is_pending(url);
    let label = if pending {
        "Download queued"
    } else {
        "Download .torrent only"
    };
    let response = ui
        .add_enabled(
            enabled && config.has_download_folder() && !pending,
            egui::Button::new(label),
        )
        .on_hover_text("Save the .torrent file in this card’s folder");
    if !config.has_download_folder() {
        response
            .on_disabled_hover_text("Set the download folder in Settings → Storage.")
            .clicked()
    } else {
        response.clicked()
    }
}

fn needs_organization(card: &TorrentCard) -> bool {
    let Some(directory) = &card.directory else {
        return true;
    };
    let prefix =
        format!("{}/", directory.replace('\\', "/").trim_end_matches('/')).to_ascii_lowercase();
    card.images
        .iter()
        .filter_map(|image| image.local_file_path.as_deref())
        .chain(
            card.attachments
                .iter()
                .map(|attachment| attachment.local_file_path.as_str()),
        )
        .filter(|path| !path.is_empty())
        .any(|path| {
            !path
                .replace('\\', "/")
                .to_ascii_lowercase()
                .starts_with(&prefix)
        })
}

fn values_editor(
    ui: &mut egui::Ui,
    label: &str,
    values: &mut Vec<String>,
    input: &mut String,
    suggestions: &[String],
) {
    ui.push_id(label, |ui| {
        ui.strong(label);
        let mut remove = None;
        ui.horizontal_wrapped(|ui| {
            for (i, value) in values.iter().enumerate() {
                if ui.button(format!("{value} ×")).clicked() {
                    remove = Some(i);
                }
            }
        });
        if let Some(i) = remove {
            values.remove(i);
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(input)
                    .hint_text(format!("Add {}", label.to_lowercase()))
                    .char_limit(256),
            );
            if ui
                .add_enabled(!input.trim().is_empty(), egui::Button::new("Add"))
                .clicked()
            {
                if !values.iter().any(|s| s.eq_ignore_ascii_case(input.trim())) {
                    values.push(input.trim().into());
                }
                input.clear();
            }
        });
        if !input.is_empty() {
            let query = input.to_lowercase();
            ui.horizontal_wrapped(|ui| {
                for s in suggestions
                    .iter()
                    .filter(|s| s.to_lowercase().contains(&query) && !values.contains(s))
                    .take(8)
                    .cloned()
                    .collect::<Vec<_>>()
                {
                    if ui.small_button(&s).clicked() {
                        values.push(s);
                        input.clear();
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{MetadataAttribute, ScrapedItem};

    #[test]
    fn torrent_filters_reuse_creator_names_across_pagination() {
        let mut filters = Filters {
            title: "  Example film ".into(),
            filename: " Clip.MKV ".into(),
            video: " 2160p AAC ".into(),
            actors: "Alice, , Bob".into(),
            tags: "Restored".into(),
            genres: "Drama, Mystery".into(),
            year: " 2018–2024 ".into(),
            offset: 40,
            site: "example-source".into(),
            ..Default::default()
        };
        filters.creators.text = "Alice Creator, Bob Author".into();
        let query = filters.query();
        assert_eq!(query.title, "Example film");
        assert_eq!(query.filename, "Clip.MKV");
        assert_eq!(query.video, "2160p AAC");
        assert_eq!(query.actors, ["Alice", "Bob"]);
        assert_eq!(query.tags, ["Restored"]);
        assert_eq!(query.genres, ["Drama", "Mystery"]);
        assert_eq!(query.year, "2018–2024");
        assert_eq!(query.creators, ["Alice Creator", "Bob Author"]);
        assert_eq!(query.offset, 40);
        assert_eq!(query.site_key, "example-source");
        assert_eq!(torrent_filter_count(&query), 11);
    }

    #[test]
    fn torrent_facet_suggestions_replace_the_typed_value_without_losing_other_tags() {
        let (_root, config, _db, mut editor, ctx) = fixture();
        editor.filters.studio = "Ex".into();
        editor.filters.tags = "Saved, ex".into();
        editor.filters.genres = "Dr".into();
        editor.set_facet_suggestions(TorrentFacet::Studio, "E", vec!["Stale studio".into()]);
        assert!(!editor
            .filters
            .facet_suggestions
            .contains_key(&TorrentFacet::Studio));
        editor.set_facet_suggestions(TorrentFacet::Studio, "Ex", vec!["Example, LLC".into()]);
        editor.set_facet_suggestions(TorrentFacet::Tag, "ex", vec!["Example tag".into()]);
        editor.set_facet_suggestions(TorrentFacet::Genre, "Dr", vec!["Drama".into()]);
        click(&mut editor, &config, &ctx, "Example tag");
        editor.filters_open = true;
        click(&mut editor, &config, &ctx, "Example, LLC");
        click(&mut editor, &config, &ctx, "Drama");
        let query = editor.filters.query();
        assert_eq!(query.studio, "Example, LLC");
        assert_eq!(query.tags, ["Saved", "Example tag"]);
        assert_eq!(query.genres, ["Drama"]);
    }

    #[test]
    fn download_status_can_be_changed_in_the_filtered_card_list() {
        let (_root, config, db, mut editor, ctx) = fixture();
        let id = editor.page.cards[0].page_id;
        editor.details_open = false;
        click(&mut editor, &config, &ctx, "Not downloaded");
        click(&mut editor, &config, &ctx, "Apply filters");
        finish(&mut editor);
        assert!(editor.applied.not_downloaded_only);
        assert_eq!(editor.page.total, 1);

        click(&mut editor, &config, &ctx, "Downloaded");
        finish(&mut editor);
        assert!(db.torrent_card(id).unwrap().is_downloaded);
        render(&mut editor, &config, &ctx, vec![]);
        finish(&mut editor);
        assert_eq!(editor.page.total, 0);

        click(&mut editor, &config, &ctx, "Status Not downloaded ×");
        finish(&mut editor);
        assert!(editor.page.cards[0].is_downloaded);
        click(&mut editor, &config, &ctx, "Downloaded");
        finish(&mut editor);
        assert!(!editor.page.cards[0].is_downloaded);
        assert!(!db.torrent_card(id).unwrap().is_downloaded);
        assert!(!editor.details_open);
    }

    #[test]
    fn missing_torrent_filter_and_file_only_action_use_the_saved_card() {
        let (_root, config, db, mut editor, ctx) = fixture();
        let saved = editor.selected.as_ref().unwrap();
        let id = saved.page_id;
        let url = saved.page_url.clone();
        click(&mut editor, &config, &ctx, "Missing .torrent");
        click(&mut editor, &config, &ctx, "Apply filters");
        finish(&mut editor);
        assert!(editor.applied.missing_torrent);
        assert_eq!(editor.page.total, 1);
        editor.details_open = false;
        click(&mut editor, &config, &ctx, "Download .torrent only");
        assert!(!editor.details_open);
        assert!(matches!(
            editor.take_command(),
            Some(crate::ui::UiCommand::DownloadTorrentFile { url: queued }) if queued == url
        ));
        let card = db.torrent_card(id).unwrap();
        let path = std::path::Path::new(card.directory.as_ref().unwrap()).join("release.torrent");
        std::fs::write(config.effective_download_dir().join(&path), b"test torrent").unwrap();
        db.save_page_attachment(
            card.page_id,
            "https://example.test/release.torrent",
            "release.torrent",
            &path.to_string_lossy(),
        )
        .unwrap();
        editor.page_download_finished(&url);
        render(&mut editor, &config, &ctx, vec![]);
        finish(&mut editor);
        assert_eq!(editor.page.total, 0);
    }

    #[test]
    fn invalid_torrent_year_keeps_the_applied_search() {
        let (_root, config, _, mut library, ctx) = fixture();
        library.applied.year = "2024".into();
        library.applied.offset = 40;
        library.filters.year = "2024–2018".into();

        assert!(!library.search_from_first_page(&ctx, &config));
        assert!(!library.busy);
        assert_eq!(library.applied.year, "2024");
        assert_eq!(library.applied.offset, 40);
        assert!(library.error.is_some());
    }

    fn fixture() -> (
        tempfile::TempDir,
        AppConfig,
        Database,
        TorrentLibraryUi,
        egui::Context,
    ) {
        let root = tempfile::tempdir().unwrap();
        let config = AppConfig {
            database_path: root.path().join("library.sqlite3").display().to_string(),
            download_folder: root.path().join("files").display().to_string(),
            clipboard_listener_enabled: false,
            ..Default::default()
        };
        let db = Database::new(&config.database_path);
        db.initialize().unwrap();
        std::fs::create_dir_all(config.effective_download_dir()).unwrap();
        let page = ScrapedItem {
            site_key: "fixture".into(),
            page_url: "https://example.test/topic?t=1".into(),
            title: "Full torrent heading [2025]".into(),
            raw_html: String::new(),
            images: vec![],
            attributes: vec![
                MetadataAttribute {
                    kind: "magnet".into(),
                    label: "Magnet".into(),
                    value: "magnet:?xt=urn:btih:0123456789012345678901234567890123456789".into(),
                    source_url: None,
                    is_female: None,
                },
                MetadataAttribute {
                    kind: "full_description".into(),
                    label: "Full description".into(),
                    value: "A complete fixture description.\nSecond line.".into(),
                    source_url: None,
                    is_female: None,
                },
                MetadataAttribute {
                    kind: "media_info".into(),
                    label: "MediaInfo".into(),
                    value: "Video\nWidth : 1152 pixels".into(),
                    source_url: None,
                    is_female: None,
                },
                MetadataAttribute {
                    kind: "actor".into(),
                    label: "Actor".into(),
                    value: "Fixture Actor".into(),
                    source_url: None,
                    is_female: None,
                },
                MetadataAttribute {
                    kind: "director".into(),
                    label: "Director".into(),
                    value: "Fixture Director".into(),
                    source_url: None,
                    is_female: None,
                },
            ],
        };
        let id = db.upsert_scraped_item(&page).unwrap().page_id;
        let card = db.torrent_card(id).unwrap();
        let path =
            std::path::Path::new(card.directory.as_ref().unwrap()).join("release.magnet.txt");
        let absolute = config.effective_download_dir().join(&path);
        std::fs::create_dir_all(absolute.parent().unwrap()).unwrap();
        std::fs::write(&absolute, b"fixture").unwrap();
        db.save_page_attachment(id, "fixture", "Magnet", &path.to_string_lossy())
            .unwrap();
        let card = db.torrent_card(id).unwrap();
        let mut editor = TorrentLibraryUi {
            loaded: true,
            ..Default::default()
        };
        editor.page = db
            .search_torrent_summaries(&TorrentQuery::default())
            .unwrap();
        editor.select(card);
        (root, config, db, editor, egui::Context::default())
    }
    fn render(
        editor: &mut TorrentLibraryUi,
        config: &AppConfig,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 1000.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    editor.render_with_downloads(
                        ui,
                        config,
                        &[],
                        &mut DownloadStatus::default(),
                        true,
                        &RegistryProvider::new(
                            crate::scraper::ScraperRegistry::with_public_scrapers(),
                        ),
                    )
                });
            },
        )
    }
    fn texts(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
        fn visit(shape: &egui::Shape, items: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(t) => {
                    items.push((t.galley.job.text.clone(), t.pos + t.galley.size() * 0.5))
                }
                egui::Shape::Vec(shapes) => {
                    for s in shapes {
                        visit(s, items)
                    }
                }
                _ => (),
            }
        }
        let mut items = vec![];
        for s in &output.shapes {
            visit(&s.shape, &mut items);
        }
        items
    }
    fn click(editor: &mut TorrentLibraryUi, config: &AppConfig, ctx: &egui::Context, label: &str) {
        render(editor, config, ctx, vec![]);
        let output = render(editor, config, ctx, vec![]);
        let position = texts(&output)
            .into_iter()
            .find(|(text, _)| text == label)
            .unwrap_or_else(|| panic!("missing {label}"))
            .1;
        click_at(editor, config, ctx, position);
    }
    fn click_at(
        editor: &mut TorrentLibraryUi,
        config: &AppConfig,
        ctx: &egui::Context,
        position: egui::Pos2,
    ) {
        for pressed in [true, false] {
            render(
                editor,
                config,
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

    fn click_main_image(
        editor: &mut TorrentLibraryUi,
        config: &AppConfig,
        ctx: &egui::Context,
        index: usize,
    ) {
        render(editor, config, ctx, vec![]);
        let output = render(editor, config, ctx, vec![]);
        let position = texts(&output)
            .into_iter()
            .filter(|(text, _)| text == "Main image")
            .nth(index)
            .expect("main image checkbox")
            .1;
        click_at(editor, config, ctx, position);
    }

    fn finish(editor: &mut TorrentLibraryUi) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut changed = false;
        while editor.busy {
            changed |= editor.poll();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        changed
    }

    #[test]
    fn agent_download_edit_refreshes_filtered_torrents_and_preserves_a_draft() {
        let (_root, config, db, mut editor, ctx) = fixture();
        let draft_id = editor.selected.as_ref().unwrap().page_id;
        let other_id = db
            .upsert_scraped_item(&ScrapedItem {
                site_key: "fixture".into(),
                page_url: "https://example.test/other-torrent".into(),
                title: "Another torrent".into(),
                raw_html: String::new(),
                images: vec![],
                attributes: vec![MetadataAttribute {
                    kind: "magnet".into(),
                    label: "Magnet".into(),
                    value: "magnet:?xt=urn:btih:0123456789012345678901234567890123456789".into(),
                    source_url: None,
                    is_female: None,
                }],
            })
            .unwrap()
            .page_id;
        editor.applied.not_downloaded_only = true;
        let old_page = db.search_torrent_summaries(&editor.applied).unwrap();
        assert_eq!(old_page.total, 2);
        editor.page = old_page.clone();
        click(&mut editor, &config, &ctx, "Edit");
        editor.edit.description = Some("Unrelated unsaved draft".into());
        editor.actor_input = "Typed actor".into();
        editor.applied.offset = 40;
        let (send, receive) = mpsc::sync_channel(1);
        editor.receiver = Some(receive);
        editor.busy = true;
        send.send(Message::Finished(
            editor.catalog_generation,
            Ok(Outcome::Loaded(
                old_page,
                Suggestions::default(),
                Some(db.torrent_card(draft_id).unwrap()),
            )),
        ))
        .unwrap();

        SearchService::new(db.clone())
            .set_torrent_downloaded(other_id, true)
            .unwrap();
        editor.apply_torrent_downloaded(other_id, true);
        editor.invalidate_agent_edits(false);
        editor.poll();
        assert!(
            editor
                .page
                .cards
                .iter()
                .find(|card| card.page_id == other_id)
                .unwrap()
                .is_downloaded
        );
        assert_eq!(editor.applied.offset, 0);
        render(&mut editor, &config, &ctx, vec![]);
        finish(&mut editor);
        assert_eq!(editor.page.total, 1);
        assert_eq!(editor.page.cards[0].page_id, draft_id);
        assert!(editor.editing);
        assert_eq!(editor.selected.as_ref().unwrap().page_id, draft_id);
        assert_eq!(
            editor.edit.description.as_deref(),
            Some("Unrelated unsaved draft")
        );
        assert_eq!(editor.actor_input, "Typed actor");
    }

    #[test]
    fn metadata_refresh_reload_preserves_an_open_editor_and_flags_revision_conflict() {
        let (_root, config, db, mut editor, ctx) = fixture();
        let card = editor.selected.as_ref().unwrap();
        let (page_id, draft_revision) = (card.page_id, card.revision);
        click(&mut editor, &config, &ctx, "Edit");
        editor.edit.description = Some("User's unsaved description".into());
        editor.actor_input = "Artist still being typed".into();
        rusqlite::Connection::open(&config.database_path)
            .unwrap()
            .execute(
                "UPDATE torrent_cards SET revision=revision+1 WHERE page_id=?1",
                [page_id],
            )
            .unwrap();
        editor.reload = true;
        editor.reload_during_edit = true;
        render(&mut editor, &config, &ctx, vec![]);
        finish(&mut editor);
        assert!(editor.editor_conflict);
        assert_eq!(editor.selected.as_ref().unwrap().revision, draft_revision);
        assert_eq!(
            editor.edit.description.as_deref(),
            Some("User's unsaved description")
        );
        assert_eq!(editor.actor_input, "Artist still being typed");
        click(&mut editor, &config, &ctx, "Review and save");
        assert!(!editor.busy);
        click(&mut editor, &config, &ctx, "Cancel edits");
        render(&mut editor, &config, &ctx, vec![]);
        finish(&mut editor);
        assert_eq!(
            editor.selected.as_ref().unwrap().revision,
            db.torrent_card(page_id).unwrap().revision
        );
        assert!(!editor.editor_conflict);
    }

    #[test]
    fn card_opens_in_read_mode_then_edits_or_opens_the_complete_description() {
        let (_root, config, _db, mut editor, ctx) = fixture();
        let output = render(&mut editor, &config, &ctx, vec![]);
        let labels = texts(&output);
        assert!(labels
            .iter()
            .any(|(text, _)| text == "Download in PeerLume"));
        assert!(!labels
            .iter()
            .any(|(text, _)| text == "Folder name" || text == "Review and save"));
        click(&mut editor, &config, &ctx, "Full description");
        assert_eq!(
            editor.take_description(),
            Some((
                "Full torrent heading [2025]".into(),
                "A complete fixture description.\nSecond line.".into()
            ))
        );
        click(&mut editor, &config, &ctx, "MediaInfo");
        assert_eq!(
            editor.take_description(),
            Some((
                "Full torrent heading [2025] · MediaInfo".into(),
                "Video\nWidth : 1152 pixels".into(),
            ))
        );
        click(&mut editor, &config, &ctx, "Edit");
        let _ = render(&mut editor, &config, &ctx, vec![]);
        let output = render(&mut editor, &config, &ctx, vec![]);
        let labels = texts(&output);
        for expected in [
            "Full torrent heading [2025]",
            "Primary studio",
            "Folder name",
            "Studios / companies",
            "Tags",
            "Categories",
            "Review and save",
            "Filters (0)",
        ] {
            assert!(
                labels.iter().any(|(text, _)| text == expected),
                "missing {expected}"
            );
        }
        editor.inputs[1] = "Custom tag".into();
        editor.inputs[2] = "My category".into();
        // Local draft changes never write to the database before confirmation.
        assert!(editor.selected.as_ref().unwrap().values("tag").is_empty());
        click(&mut editor, &config, &ctx, "Cancel edits");
        assert!(!editor.editing);
        assert!(editor.inputs.iter().all(String::is_empty));
    }

    #[test]
    fn a_card_without_images_exposes_its_folder_from_the_list_and_details() {
        let (_root, config, _db, mut editor, ctx) = fixture();
        let card = editor.selected.as_ref().unwrap();
        assert!(card.images.is_empty());
        let expected = config
            .effective_download_dir()
            .join(card.directory.as_ref().unwrap());
        for details_open in [false, true] {
            editor.details_open = details_open;
            render(&mut editor, &config, &ctx, vec![]);
            let output = render(&mut editor, &config, &ctx, vec![]);
            let labels = texts(&output);
            assert!(labels
                .iter()
                .any(|(label, _)| label == "1 attachment · No images"));
            let buttons = labels
                .into_iter()
                .filter(|(label, _)| label == "Open folder")
                .map(|(_, pos)| pos)
                .collect::<Vec<_>>();
            assert_eq!(buttons.len(), if details_open { 2 } else { 1 });
            let position = buttons
                .into_iter()
                .max_by(|first, second| first.x.total_cmp(&second.x))
                .unwrap();
            click_at(&mut editor, &config, &ctx, position);
            let message = editor
                .receiver
                .take()
                .expect("the visible Open folder button starts the folder lookup")
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert!(
                matches!(message, Message::Finished(_, Ok(Outcome::FolderLocated(path))) if path == expected)
            );
            editor.busy = false;
            editor.status = None;
        }
    }

    #[test]
    fn people_and_description_controls_edit_a_draft_until_confirmation() {
        let (_root, config, db, mut editor, ctx) = fixture();
        click(&mut editor, &config, &ctx, "Edit");
        click(&mut editor, &config, &ctx, "Descriptions and people");
        let _ = render(&mut editor, &config, &ctx, vec![]);
        click(&mut editor, &config, &ctx, "Remove Fixture Actor");
        click(&mut editor, &config, &ctx, "Remove director");
        click(&mut editor, &config, &ctx, "Add director");
        assert_eq!(editor.edit.directors.as_deref(), Some(&[String::new()][..]));
        editor.edit.directors.as_mut().unwrap()[0] = "New Director".into();
        editor.edit.full_description = Some("Edited through the card.".into());
        let id = editor.selected.as_ref().unwrap().page_id;
        assert_eq!(
            db.torrent_card(id).unwrap().values("actor"),
            ["Fixture Actor"]
        );
        click(&mut editor, &config, &ctx, "Review and save");
        finish(&mut editor);
        assert!(editor.plan.as_ref().unwrap().description_export.is_some());
        click(&mut editor, &config, &ctx, "Confirm and save");
        assert!(finish(&mut editor));
        let saved = db.torrent_card(id).unwrap();
        assert!(saved.values("actor").is_empty());
        assert_eq!(saved.values("director"), ["New Director"]);
        assert_eq!(saved.value("full_description"), "Edited through the card.");
    }

    #[test]
    fn catalog_editor_previews_the_folder_and_adds_an_actor_from_suggestions() {
        let (_root, config, _db, mut editor, ctx) = fixture();
        ctx.style_mut(|style| style.animation_time = 0.0);
        click(&mut editor, &config, &ctx, "Edit");
        click(&mut editor, &config, &ctx, "Catalog metadata");
        let output = render(&mut editor, &config, &ctx, vec![]);
        let labels = texts(&output);
        for field in TorrentField::ALL {
            assert!(labels.iter().any(|(label, _)| label == field.label()));
        }
        editor
            .edit
            .details
            .insert(TorrentField::Title, "Renamed fixture".into());
        editor
            .edit
            .details
            .insert(TorrentField::Release, "2024".into());
        click(&mut editor, &config, &ctx, "Catalog metadata");
        let output = render(&mut editor, &config, &ctx, vec![]);
        assert!(texts(&output)
            .iter()
            .any(|(label, _)| label.starts_with("Suggested folder · Renamed fixture (2024)")));
        assert!(!editor.edit.regenerate_folder);

        click(&mut editor, &config, &ctx, "Descriptions and people");
        click(&mut editor, &config, &ctx, "Find or enter an actor");
        render(
            &mut editor,
            &config,
            &ctx,
            vec![egui::Event::Text("Sug".into())],
        );
        assert!(matches!(
            editor.take_command(),
            Some(crate::ui::UiCommand::SuggestActors { query, .. }) if query == "Sug"
        ));
        editor.set_actor_suggestions("Stale", &["Unrelated Actor".into()]);
        assert!(editor.actor_suggestions.is_empty());
        editor.set_actor_suggestions("Sug", &["Suggested Actor".into()]);
        click(&mut editor, &config, &ctx, "Suggested Actor");
        assert_eq!(
            editor.edit.actors.as_ref().unwrap(),
            &["Fixture Actor", "Suggested Actor"]
        );
        assert!(editor.actor_input.is_empty());
    }

    #[test]
    fn main_image_checkboxes_are_exclusive_and_save_only_after_confirmation() {
        let (_root, config, db, mut editor, ctx) = fixture();
        let card = editor.selected.clone().unwrap();
        let page = ScrapedItem {
            site_key: card.site_key.clone(),
            page_url: card.page_url.clone(),
            title: card.title.clone(),
            raw_html: String::new(),
            attributes: card.attributes.clone(),
            images: (0..2)
                .map(|index| crate::models::ScrapedImage {
                    source_url: format!("https://example.test/image-{index}.png"),
                    preview_url: None,
                    alt_text: None,
                    width: None,
                    height: None,
                    sort_order: index,
                    local_file_path: None,
                })
                .collect(),
        };
        let persisted = db.upsert_scraped_item(&page).unwrap();
        for (index, image) in page.images.iter().enumerate() {
            let id = persisted.image_ids_by_url[&image.source_url];
            let path = std::path::Path::new(card.directory.as_ref().unwrap())
                .join(format!("images/{index}.png"));
            let absolute = config.effective_download_dir().join(&path);
            std::fs::create_dir_all(absolute.parent().unwrap()).unwrap();
            image::DynamicImage::new_rgb8(2, 2).save(&absolute).unwrap();
            db.update_image_artifacts(card.page_id, id, &path.to_string_lossy(), None)
                .unwrap();
            let key = format!("torrent:{id}:{}", path.to_string_lossy());
            let texture = ctx.load_texture(
                &key,
                egui::ColorImage::from_rgba_unmultiplied([2, 2], &[255; 16]),
                Default::default(),
            );
            editor.textures.insert(key, texture, 16);
        }
        let card = db.torrent_card(card.page_id).unwrap();
        let first = card.images[0].image_id;
        let second = card.images[1].image_id;
        editor.page = db
            .search_torrent_summaries(&TorrentQuery::default())
            .unwrap();
        editor.select(card.clone());
        click(&mut editor, &config, &ctx, "Edit");
        click_main_image(&mut editor, &config, &ctx, 1);
        assert_eq!(editor.edit.primary_image_id, Some(second));
        assert_eq!(
            db.torrent_card(card.page_id).unwrap().primary_image_id,
            None
        );
        click_main_image(&mut editor, &config, &ctx, 1);
        assert_eq!(editor.edit.primary_image_id, Some(first));
        click_main_image(&mut editor, &config, &ctx, 0);
        assert_eq!(editor.edit.primary_image_id, None);
        click_main_image(&mut editor, &config, &ctx, 1);
        assert_eq!(editor.edit.primary_image_id, Some(second));
        click(&mut editor, &config, &ctx, "Review and save");
        finish(&mut editor);
        assert_eq!(
            editor.plan.as_ref().unwrap().edit.primary_image_id,
            Some(second)
        );
        assert!(editor.plan.as_ref().unwrap().files.is_empty());
        click(&mut editor, &config, &ctx, "Cancel");
        assert_eq!(
            db.torrent_card(card.page_id).unwrap().primary_image_id,
            None
        );
        assert_eq!(editor.edit.primary_image_id, Some(second));
        click(&mut editor, &config, &ctx, "Review and save");
        finish(&mut editor);
        click(&mut editor, &config, &ctx, "Confirm and save");
        assert!(finish(&mut editor));
        assert_eq!(
            db.torrent_card(card.page_id).unwrap().primary_image_id,
            Some(second)
        );
        assert_eq!(
            editor
                .selected
                .as_ref()
                .unwrap()
                .primary_image()
                .unwrap()
                .image_id,
            second
        );
    }

    #[test]
    fn cancelling_confirmation_keeps_original_files_then_confirming_moves_them() {
        let (_root, config, db, mut editor, ctx) = fixture();
        click(&mut editor, &config, &ctx, "Edit");
        let old = editor.selected.clone().unwrap();
        editor.edit.primary_studio = "Selected studio".into();
        editor.edit.tags = vec!["Manual tag".into()];
        editor.edit.categories = vec!["Collection".into()];
        click(&mut editor, &config, &ctx, "Review and save");
        finish(&mut editor);
        assert!(editor.plan.is_some());
        click(&mut editor, &config, &ctx, "Cancel");
        assert!(editor.plan.is_none());
        assert!(config
            .effective_download_dir()
            .join(&old.attachments[0].local_file_path)
            .is_file());
        assert!(db
            .torrent_card(old.page_id)
            .unwrap()
            .primary_studio
            .is_empty());
        click(&mut editor, &config, &ctx, "Review and save");
        finish(&mut editor);
        click(&mut editor, &config, &ctx, "Confirm and move");
        assert!(editor.busy);
        assert!(finish(&mut editor));
        let saved = db.torrent_card(old.page_id).unwrap();
        assert_eq!(saved.primary_studio, "Selected studio");
        assert_eq!(saved.values("tag"), ["Manual tag"]);
        assert_eq!(saved.values("category"), ["Collection"]);
        assert!(!config
            .effective_download_dir()
            .join(&old.attachments[0].local_file_path)
            .exists());
        assert!(config
            .effective_download_dir()
            .join(&saved.attachments[0].local_file_path)
            .is_file());
    }

    #[test]
    fn selecting_a_summary_loads_only_the_chosen_full_card_in_the_background() {
        let (_root, config, db, mut editor, ctx) = fixture();
        let previous = Arc::clone(editor.selected.as_ref().unwrap());
        let page = ScrapedItem {
            site_key: "example".into(),
            page_url: "https://example.test/second".into(),
            title: "Another card".into(),
            raw_html: String::new(),
            images: vec![],
            attributes: previous.attributes.clone(),
        };
        let id = db.upsert_scraped_item(&page).unwrap().page_id;
        editor.page = db
            .search_torrent_summaries(&TorrentQuery::default())
            .unwrap();
        click(&mut editor, &config, &ctx, "Another card");
        assert!(editor.busy);
        assert!(Arc::ptr_eq(&previous, editor.selected.as_ref().unwrap()));
        finish(&mut editor);
        assert_eq!(editor.selected.as_ref().unwrap().page_id, id);
        assert_eq!(editor.selected.as_ref().unwrap().title, "Another card");
    }

    #[test]
    fn large_cards_share_their_snapshot_and_only_render_visible_thumbnail_rows() {
        let (_root, config, db, mut editor, ctx) = fixture();
        let card = editor.selected.as_ref().unwrap();
        let mut page = ScrapedItem {
            site_key: card.site_key.clone(),
            page_url: card.page_url.clone(),
            title: card.title.clone(),
            raw_html: String::new(),
            attributes: card.attributes.clone(),
            images: vec![],
        };
        page.images = (0..200)
            .map(|id| crate::models::ScrapedImage {
                source_url: format!("https://example.test/large/{id}.jpg"),
                preview_url: None,
                alt_text: None,
                width: None,
                height: None,
                sort_order: id,
                local_file_path: None,
            })
            .collect();
        let id = db.upsert_scraped_item(&page).unwrap().page_id;
        editor.page = db
            .search_torrent_summaries(&TorrentQuery::default())
            .unwrap();
        editor.select(db.torrent_card(id).unwrap());
        click(&mut editor, &config, &ctx, "Edit");
        let snapshot = Arc::clone(editor.selected.as_ref().unwrap());
        let _ = render(&mut editor, &config, &ctx, vec![]);
        let output = render(&mut editor, &config, &ctx, vec![]);
        let count = texts(&output)
            .iter()
            .filter(|(text, _)| text.as_str() == "Main image")
            .count();
        assert!(
            count > 0 && count < 30,
            "rendered {count} checkboxes for 200 images"
        );
        assert!(Arc::ptr_eq(&snapshot, editor.selected.as_ref().unwrap()));
        assert_eq!(snapshot.images.len(), 200);
    }

    #[test]
    fn large_collection_keeps_previews_stable_across_repaints() {
        let (_root, config, _, mut editor, ctx) = fixture();
        let mut card = editor.selected.as_deref().unwrap().clone();
        let directory = std::path::Path::new(card.directory.as_ref().unwrap());
        let paths = ["images/ungrouped.png", "images/01 - Scenes/grouped.png"].map(|path| {
            let path = directory.join(path);
            let absolute = config.effective_download_dir().join(&path);
            std::fs::create_dir_all(absolute.parent().unwrap()).unwrap();
            image::RgbImage::from_pixel(20, 20, image::Rgb([128, 128, 128]))
                .save(absolute)
                .unwrap();
            path.to_string_lossy().into_owned()
        });
        card.images = (0..198)
            .map(|index| TorrentImage {
                image_id: index + 1,
                source_url: format!("https://example.test/assets/{index}.png"),
                local_file_path: Some(paths[usize::from(index >= 120)].clone()),
                thumbnail_path: None,
            })
            .collect();
        editor.select(card);
        let card = editor.selected.clone().unwrap();
        let first_key = preview_key(&card.images[0], ImageLoadMode::Preview);
        let has_loading_preview = |output: &egui::FullOutput| {
            texts(output)
                .iter()
                .any(|(label, _)| label == "Image preview…")
        };

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let output = render(&mut editor, &config, &ctx, vec![]);
            if !has_loading_preview(&output) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "visible collection previews kept loading"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(editor.cover_count, 0);
        let first_texture = editor.textures.get(&first_key).unwrap().id();
        assert!(editor
            .textures
            .contains_key(&preview_key(&card.images[1], ImageLoadMode::Preview)));
        assert!(!editor
            .textures
            .contains_key(&preview_key(&card.images[197], ImageLoadMode::Preview)));
        for _ in 0..3 {
            assert!(!has_loading_preview(&render(
                &mut editor,
                &config,
                &ctx,
                vec![]
            )));
            assert_eq!(editor.textures.get(&first_key).unwrap().id(), first_texture);
        }

        editor.applied.missing_torrent = true;
        editor.page_download_finished("https://example.test/topic?t=2");
        assert!(editor.reload);
        assert_eq!(editor.textures.get(&first_key).unwrap().id(), first_texture);
        editor.page_download_finished(&card.page_url);
        assert!(!editor.textures.contains_key(&first_key));
    }

    #[test]
    fn grouped_torrent_draws_two_original_cover_pages_side_by_side_above_screenshots() {
        let (_root, config, _, mut editor, ctx) = fixture();
        let mut card = editor.selected.as_deref().unwrap().clone();
        let directory = card.directory.as_deref().unwrap();
        let fixtures = [
            ("images/001.png", [500, 695], [255u8, 0, 0]),
            ("images/002.png", [490, 695], [0, 255, 0]),
            ("images/01 - Scenes/003.png", [600, 400], [0, 0, 255]),
        ];
        card.images = fixtures
            .into_iter()
            .enumerate()
            .map(|(index, (path, [width, height], color))| {
                let relative = std::path::Path::new(directory).join(path);
                let absolute = config.effective_download_dir().join(&relative);
                std::fs::create_dir_all(absolute.parent().unwrap()).unwrap();
                image::RgbImage::from_pixel(width, height, image::Rgb(color))
                    .save(&absolute)
                    .unwrap();
                TorrentImage {
                    image_id: index as i64 + 1,
                    source_url: format!("https://example.test/assets/{index}.png"),
                    local_file_path: Some(relative.to_string_lossy().into_owned()),
                    thumbnail_path: None,
                }
            })
            .collect();
        card.primary_image_id = Some(card.images[2].image_id);
        editor.select(card);
        let card = editor.selected.clone().unwrap();
        assert_eq!(editor.cover_count, 2);

        let cover_keys = card.images[..2]
            .iter()
            .map(|image| preview_key(image, ImageLoadMode::Original))
            .collect::<Vec<_>>();
        let screenshot_key = preview_key(&card.images[2], ImageLoadMode::Preview);
        let frame = |editor: &mut TorrentLibraryUi, width, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 1000.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    editor.install_previews(ctx);
                    egui::CentralPanel::default().show(ctx, |ui| {
                        editor.render_gallery(ui, &config, &card);
                    });
                },
            )
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let output = loop {
            let output = frame(&mut editor, 1200.0, vec![]);
            if cover_keys
                .iter()
                .all(|key| editor.cover_textures.contains_key(key))
                && editor.textures.contains_key(&screenshot_key)
            {
                break output;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "cover and screenshot textures did not load"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let texture_ids = [
            editor.cover_textures.get(&cover_keys[0]).unwrap().id(),
            editor.cover_textures.get(&cover_keys[1]).unwrap().id(),
            editor.textures.get(&screenshot_key).unwrap().id(),
        ];
        fn rect_for(texture: egui::TextureId, output: &egui::FullOutput) -> egui::Rect {
            fn find(shape: &egui::Shape, texture: egui::TextureId) -> Option<egui::Rect> {
                match shape {
                    egui::Shape::Rect(rect) => rect
                        .brush
                        .as_ref()
                        .filter(|brush| brush.fill_texture_id == texture)
                        .map(|_| rect.rect),
                    egui::Shape::Vec(shapes) => {
                        shapes.iter().find_map(|shape| find(shape, texture))
                    }
                    _ => None,
                }
            }
            output
                .shapes
                .iter()
                .find_map(|shape| find(&shape.shape, texture))
                .unwrap()
        }
        let [left, right, screenshot] = texture_ids.map(|texture| rect_for(texture, &output));
        assert_eq!(left.size(), egui::vec2(500.0, 695.0));
        assert_eq!(right.size(), egui::vec2(490.0, 695.0));
        assert_eq!(left.top(), right.top());
        assert!(left.right() <= right.left());
        assert!(screenshot.top() > left.bottom().max(right.bottom()));
        assert!(screenshot.width() <= 70.0);

        for pressed in [true, false] {
            let pos = right.center();
            frame(
                &mut editor,
                1200.0,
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
        assert_eq!(
            editor.take_viewer_request(),
            Some((card.page_id, card.images[1].image_id)),
        );

        let narrow = frame(&mut editor, 480.0, vec![]);
        let [left, right, screenshot] = texture_ids.map(|texture| rect_for(texture, &narrow));
        assert_eq!(left.top(), right.top());
        assert!(left.right() <= right.left() && right.right() < 480.0);
        assert!((left.width() / left.height() - 500.0 / 695.0).abs() < 0.01);
        assert!((right.width() / right.height() - 490.0 / 695.0).abs() < 0.01);
        assert!(screenshot.top() > left.bottom().max(right.bottom()));
    }

    #[test]
    fn folder_rename_is_drafted_cancelled_and_confirmed_through_the_ui() {
        let (_root, config, db, mut editor, ctx) = fixture();
        click(&mut editor, &config, &ctx, "Edit");
        let old = editor.selected.clone().unwrap();
        assert_eq!(editor.draft_edit(&old).folder_name, None);
        editor.folder_name = "Renamed release (2025)".into();
        click(&mut editor, &config, &ctx, "Review and save");
        finish(&mut editor);
        let plan = editor.plan.as_ref().unwrap();
        let destination = config
            .effective_download_dir()
            .join(plan.to_directory.as_ref().unwrap());
        assert!(!destination.exists());
        let current = config
            .effective_download_dir()
            .join(old.directory.as_ref().unwrap());
        let _ = render(&mut editor, &config, &ctx, vec![]);
        let output = render(&mut editor, &config, &ctx, vec![]);
        let labels = texts(&output);
        for path in [&current, &destination] {
            assert!(labels
                .iter()
                .any(|(text, _)| text.as_str() == path.to_string_lossy().as_ref()));
        }
        assert_eq!(
            db.torrent_card(old.page_id).unwrap().directory,
            old.directory
        );
        click(&mut editor, &config, &ctx, "Cancel");
        assert!(editor.plan.is_none());
        assert_eq!(editor.folder_name, "Renamed release (2025)");
        assert_eq!(db.torrent_card(old.page_id).unwrap().folder_name, None);
        click(&mut editor, &config, &ctx, "Review and save");
        finish(&mut editor);
        click(&mut editor, &config, &ctx, "Confirm and move");
        assert!(finish(&mut editor));
        let saved = db.torrent_card(old.page_id).unwrap();
        assert_eq!(saved.directory_name(), Some("Renamed release (2025)"));
        assert_eq!(saved.folder_name.as_deref(), Some("Renamed release (2025)"));
        assert_eq!(saved.primary_studio, old.primary_studio);
        assert!(destination.is_dir());
        assert!(!config
            .effective_download_dir()
            .join(old.directory.as_ref().unwrap())
            .exists());
        assert!(config
            .effective_download_dir()
            .join(&saved.attachments[0].local_file_path)
            .is_file());
        assert_eq!(editor.folder_name, "Renamed release (2025)");
    }

    #[test]
    fn a_failed_initial_query_waits_for_an_explicit_retry() {
        let (_root, mut config, _db, mut editor, ctx) = fixture();
        config.database_path = std::env::temp_dir().display().to_string();
        editor.loaded = false;
        render(&mut editor, &config, &ctx, vec![]);
        finish(&mut editor);
        assert!(editor.error.is_some());
        render(&mut editor, &config, &ctx, vec![]);
        assert!(!editor.busy);
    }

    #[test]
    fn peerlume_card_and_batch_buttons_only_request_review_and_respect_the_enable_switch() {
        let (_root, mut config, _db, mut editor, ctx) = fixture();
        let id = editor.selected.as_ref().unwrap().page_id;
        click(&mut editor, &config, &ctx, "Download in PeerLume");
        assert!(editor.take_handoff().is_none());
        config.peerlume.enabled = true;
        click(&mut editor, &config, &ctx, "Download in PeerLume");
        assert_eq!(editor.take_handoff(), Some(vec![id]));
        click(&mut editor, &config, &ctx, "Select for PeerLume");
        click(&mut editor, &config, &ctx, "Download selected in PeerLume");
        assert_eq!(editor.take_handoff(), Some(vec![id]));
        click(&mut editor, &config, &ctx, "Clear selection");
        assert!(editor.checked_cards.is_empty());
        assert!(editor.receiver.is_none());
    }
}
