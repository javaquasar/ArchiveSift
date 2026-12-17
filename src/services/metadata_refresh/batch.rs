use std::path::Path;

use serde::{Deserialize, Serialize};

use super::*;
use crate::{models::TorrentQuery, AppResult};

pub const METADATA_BATCH_SIZE: usize = 32;

pub enum MetadataSelection<'a> {
    PageIds(&'a [i64]),
    AppliedFilters {
        query: &'a TorrentQuery,
        storage_root: Option<&'a Path>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshPhase {
    Previewing,
    Review,
    Applying,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshItemState {
    PendingPreview,
    Ready,
    PendingApply,
    Changed,
    Unchanged,
    Skipped,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataJobScope {
    Unrecorded,
    Explicit,
    ExplicitMissingActors,
    Filters,
    FiltersMissingActors,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshReason {
    Missing,
    Stale,
    Busy,
    Filled,
    Protected,
    NoValues,
    Deselected,
    ParserUnavailable,
    Unsupported,
    MissingHtml,
    NeedsLiveFetch,
    Limit,
    ParseError,
    StorageError,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldStatus {
    Available,
    Filled,
    Suppressed,
    RemovedValues,
    NoValues,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MetadataFieldReview {
    pub field: MetadataField,
    pub status: FieldStatus,
    pub excluded_values: usize,
    pub values: Vec<MetadataValue>,
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AddedMetadata {
    pub actor: usize,
    pub director: usize,
    pub tag: usize,
    pub category: usize,
}

impl AddedMetadata {
    pub(crate) fn increment(&mut self, field: MetadataField) {
        match field {
            MetadataField::Actor => self.actor += 1,
            MetadataField::Director => self.director += 1,
            MetadataField::Tag => self.tag += 1,
            MetadataField::Category => self.category += 1,
        }
    }

    pub fn total(&self) -> usize {
        self.actor + self.director + self.tag + self.category
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct MetadataJob {
    pub id: i64,
    pub fields: Vec<MetadataField>,
    pub phase: RefreshPhase,
    pub scope: MetadataJobScope,
    pub paused: bool,
    pub total: usize,
    pub pending_preview: usize,
    pub ready: usize,
    pub eligible: usize,
    pub pending_apply: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub skipped: usize,
    pub failed: usize,
    pub added: AddedMetadata,
}

#[derive(Debug, Eq, PartialEq)]
pub struct MetadataJobItem {
    pub page_id: i64,
    pub title: Option<String>,
    pub state: RefreshItemState,
    pub reason: Option<RefreshReason>,
    pub parser: Option<ArchiveParserFingerprint>,
    pub included: bool,
    pub included_fields: Vec<MetadataField>,
    pub fields: Vec<MetadataFieldReview>,
    pub added: AddedMetadata,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PreviewStamp {
    pub site: String,
    pub url_sha256: String,
    pub revision: i64,
    pub capture_sha256: String,
    pub capture_bytes: usize,
    pub parser: ArchiveParserFingerprint,
}

impl PreviewStamp {
    pub(crate) fn matches_route(&self, route: &ArchivedTorrentRoute) -> bool {
        self.site == route.site
            && self.revision == route.revision
            && self.url_sha256 == archive_digest(&route.url)
    }
}

impl From<MetadataPreviewError> for RefreshReason {
    fn from(error: MetadataPreviewError) -> Self {
        use MetadataPreviewError as Error;
        match error {
            Error::CardUnavailable => Self::Missing,
            Error::PageChanged => Self::Stale,
            Error::MissingHtml => Self::MissingHtml,
            Error::ParserUnavailable => Self::ParserUnavailable,
            Error::SiteMismatch | Error::UnsupportedParser => Self::Unsupported,
            Error::Replay(ArchiveReplayError::NeedsLiveFetch) => Self::NeedsLiveFetch,
            Error::CaptureTooLarge { .. } | Error::Replay(ArchiveReplayError::Limit(_)) => {
                Self::Limit
            }
            Error::Replay(_) => Self::ParseError,
            Error::Library(_) => Self::StorageError,
        }
    }
}

impl MetadataRefresh {
    /// Capture the selection once. Search pagination is independent of the job.
    pub fn create_job(
        &self,
        selection: MetadataSelection<'_>,
        fields: &[MetadataField],
    ) -> AppResult<MetadataJob> {
        self.create_selected_job(selection, fields, false)
    }

    pub(crate) fn create_selected_job(
        &self,
        selection: MetadataSelection<'_>,
        fields: &[MetadataField],
        missing_actors: bool,
    ) -> AppResult<MetadataJob> {
        let mut selected = Vec::new();
        for &field in fields {
            if !selected.contains(&field) {
                selected.push(field);
            }
        }
        if selected.is_empty() {
            return Err("Choose at least one metadata field.".into());
        }
        self.database.initialize()?;
        let id = self
            .database
            .create_metadata_job(selection, &selected, missing_actors)?;
        self.job(id)
    }

    pub fn job(&self, id: i64) -> AppResult<MetadataJob> {
        self.database.metadata_job(id)
    }

    pub fn jobs(&self, offset: usize, limit: usize) -> AppResult<Vec<MetadataJob>> {
        self.database.metadata_jobs(offset, limit)
    }

    pub fn items(&self, id: i64, offset: usize, limit: usize) -> AppResult<Vec<MetadataJobItem>> {
        self.database.metadata_job_items(id, offset, limit)
    }

    /// Process at most 32 cards. Awaiting a parser never holds a database reader.
    pub async fn preview_batch(&self, id: i64, limit: usize) -> AppResult<MetadataJob> {
        self.preview_batch_until(id, limit, || false).await
    }

    pub(crate) async fn preview_batch_until(
        &self,
        id: i64,
        limit: usize,
        stop: impl Fn() -> bool,
    ) -> AppResult<MetadataJob> {
        let _worker = self.metadata_worker_lease(id)?;
        let job = self.job(id)?;
        let snapshot = self.provider.with_current(|registry, settings| Self {
            database: self.database.clone(),
            provider: self.provider.clone(),
            registry: registry.clone(),
            settings: settings.unwrap_or(&self.fallback_settings).clone(),
            fallback_settings: self.fallback_settings.clone(),
        });
        for page_id in self
            .database
            .pending_metadata_items(id, RefreshPhase::Previewing, limit)?
        {
            if stop()
                || !self
                    .database
                    .metadata_running(id, RefreshPhase::Previewing)?
            {
                break;
            }
            let result = snapshot.preview_with_stamp(page_id, &job.fields).await;
            self.database
                .save_metadata_preview(id, page_id, &job.fields, result)?;
        }
        if stop() {
            return self.pause_job(id);
        }
        self.database
            .advance_metadata_job(id, RefreshPhase::Previewing)?;
        self.job(id)
    }

    pub fn set_review(
        &self,
        id: i64,
        page_id: i64,
        included: bool,
        fields: &[MetadataField],
    ) -> AppResult<()> {
        let _worker = self.metadata_worker_lease(id)?;
        let job = self.job(id)?;
        if fields.iter().any(|field| !job.fields.contains(field)) {
            return Err("The review includes a field outside the original selection.".into());
        }
        let fields: Vec<_> = job
            .fields
            .into_iter()
            .filter(|field| fields.contains(field))
            .collect();
        self.database
            .review_metadata_item(id, page_id, included, &fields)
    }

    pub fn begin_apply(&self, id: i64) -> AppResult<MetadataJob> {
        let _worker = self.metadata_worker_lease(id)?;
        self.database.begin_metadata_apply(id)?;
        self.job(id)
    }

    pub(crate) fn set_all_reviews(&self, id: i64, included: bool) -> AppResult<()> {
        let _worker = self.metadata_worker_lease(id)?;
        self.database.review_all_metadata_items(id, included)
    }

    pub fn apply_batch(&self, id: i64, limit: usize) -> AppResult<MetadataJob> {
        self.apply_batch_until(id, limit, || false)
    }

    pub(crate) fn apply_batch_until(
        &self,
        id: i64,
        limit: usize,
        stop: impl Fn() -> bool,
    ) -> AppResult<MetadataJob> {
        let _worker = self.metadata_worker_lease(id)?;
        for page_id in self
            .database
            .pending_metadata_items(id, RefreshPhase::Applying, limit)?
        {
            if stop() || !self.database.metadata_running(id, RefreshPhase::Applying)? {
                break;
            }
            let outcome = self.provider.with_current(|registry, settings| {
                self.database.apply_metadata_item(id, page_id, |route| {
                    let (extension, parser) = archive_parser(registry, route).ok()?;
                    parser
                        .fingerprint(settings.unwrap_or(&self.fallback_settings).get(extension))
                        .ok()
                })
            });
            if let Err(error) = outcome {
                // A failed transaction leaves the original reviewed row pending.
                // If this status write also fails, the same item remains retryable.
                self.database
                    .fail_metadata_apply(id, page_id)
                    .map_err(|_| error)?;
            }
        }
        if stop() {
            return self.pause_job(id);
        }
        self.database
            .advance_metadata_job(id, RefreshPhase::Applying)?;
        self.job(id)
    }

    /// The worker stops at the next card boundary. A completed card stays committed.
    pub fn pause_job(&self, id: i64) -> AppResult<MetadataJob> {
        self.database.pause_metadata_job(id, true)?;
        self.job(id)
    }

    pub fn resume_job(&self, id: i64) -> AppResult<MetadataJob> {
        let _worker = self.metadata_worker_lease(id)?;
        self.database.pause_metadata_job(id, false)?;
        self.job(id)
    }

    /// A busy card can reuse its review. A stale card returns to preview.
    pub fn retry_item(&self, id: i64, page_id: i64) -> AppResult<MetadataJob> {
        let _worker = self.metadata_worker_lease(id)?;
        self.database.retry_metadata_item(id, page_id)?;
        self.job(id)
    }

    pub(crate) fn retry_failed(&self, id: i64) -> AppResult<MetadataJob> {
        let _worker = self.metadata_worker_lease(id)?;
        self.database.retry_failed_metadata(id)?;
        self.job(id)
    }

    /// Remove the job and its review records. Completed edits stay committed.
    pub fn discard_job(&self, id: i64) -> AppResult<()> {
        let _worker = self.metadata_worker_lease(id)?;
        self.database.discard_metadata_job(id)
    }

    fn metadata_worker_lease(&self, id: i64) -> AppResult<std::fs::File> {
        self.database
            .try_content_lease(&format!("metadata-refresh-job:{id}"))?
            .ok_or_else(|| "This metadata job already has an active worker.".into())
    }
}
