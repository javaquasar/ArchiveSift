use rusqlite::{params_from_iter, types::Type, Row, Transaction, TransactionBehavior};
use serde::de::DeserializeOwned;

use super::{capture_on, route_on, ArchivedTorrentCapture, ArchivedTorrentRoute, Database};
use super::{params, AppResult, Connection, OptionalExtension};
use crate::db::{refresh_page_search_index, upsert_attribute};
use crate::models::MetadataAttribute;
use crate::scraper::extensions::archived_page::ArchiveParserFingerprint;
use crate::services::metadata_refresh::{
    archive_digest, AddedMetadata, FieldStatus, MetadataField, MetadataFieldReview, MetadataJob,
    MetadataJobItem, MetadataPreview, MetadataPreviewError, MetadataSelection, MetadataValue,
    PreviewStamp, RefreshPhase, RefreshReason, METADATA_BATCH_SIZE,
};

const APPROVED_ADDITIONS: &str = "i.included=1 AND EXISTS(
    SELECT 1 FROM json_each(i.fields) f JOIN json_each(i.included_fields) selected
        ON json_extract(f.value,'$.field')=selected.value
    WHERE json_extract(f.value,'$.status')='available'
)";

const MISSING_ACTOR: &str = "NOT EXISTS(
    SELECT 1 FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
    WHERE pa.page_id=sp.id AND a.kind='actor' AND a.normalized_value<>''
)";

pub(in crate::db) fn initialize(connection: &mut Connection) -> AppResult<()> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS metadata_refresh_jobs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            fields TEXT NOT NULL,
            scope TEXT NOT NULL DEFAULT 'explicit',
            phase TEXT NOT NULL DEFAULT 'previewing'
                CHECK(phase IN ('previewing','review','applying','complete')),
            paused INTEGER NOT NULL DEFAULT 0 CHECK(paused IN (0,1)),
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );
        CREATE TABLE IF NOT EXISTS metadata_refresh_items (
            job_id INTEGER NOT NULL REFERENCES metadata_refresh_jobs(id) ON DELETE CASCADE,
            page_id INTEGER NOT NULL,
            included INTEGER NOT NULL DEFAULT 1 CHECK(included IN (0,1)),
            included_fields TEXT NOT NULL,
            state TEXT NOT NULL DEFAULT 'pending_preview'
                CHECK(state IN ('pending_preview','ready','pending_apply','changed',
                                'unchanged','skipped','failed')),
            reason TEXT CHECK(length(reason)<=24),
            stamp TEXT,
            fields TEXT NOT NULL DEFAULT '[]',
            added TEXT NOT NULL DEFAULT '{}',
            PRIMARY KEY(job_id,page_id)
        );
        CREATE INDEX IF NOT EXISTS metadata_refresh_pending
            ON metadata_refresh_items(job_id,state,page_id);",
    )?;
    let has_scope: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('metadata_refresh_jobs') WHERE name='scope')",
        [], |row| row.get(0),
    )?;
    if !has_scope {
        tx.execute_batch(
            "ALTER TABLE metadata_refresh_jobs ADD COLUMN scope TEXT NOT NULL DEFAULT 'unrecorded'",
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn decode<T: DeserializeOwned>(
    column: usize,
    result: serde_json::Result<T>,
) -> rusqlite::Result<T> {
    result.map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
    })
}

fn json<T: DeserializeOwned>(row: &Row<'_>, column: usize) -> rusqlite::Result<T> {
    let value: String = row.get(column)?;
    decode(column, serde_json::from_str(&value))
}

fn code<T: DeserializeOwned>(row: &Row<'_>, column: usize) -> rusqlite::Result<T> {
    decode(
        column,
        serde_json::from_value(row.get::<_, String>(column)?.into()),
    )
}

fn optional_reason(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<RefreshReason>> {
    let reason: Option<String> = row.get(column)?;
    reason
        .map(|name| decode(column, serde_json::from_value(name.into())))
        .transpose()
}

fn make_reason_code(reason: Option<RefreshReason>) -> AppResult<Option<String>> {
    reason
        .map(|value| Ok(serde_json::from_value(serde_json::to_value(value)?)?))
        .transpose()
}

fn work_phase(phase: RefreshPhase) -> (&'static str, &'static str, &'static str) {
    match phase {
        RefreshPhase::Previewing => ("previewing", "pending_preview", "review"),
        RefreshPhase::Applying => ("applying", "pending_apply", "complete"),
        _ => unreachable!("only worker phases have pending items"),
    }
}

fn insert_job(tx: &Transaction<'_>, fields: &str, scope: &str) -> rusqlite::Result<i64> {
    tx.query_row(
        "INSERT INTO metadata_refresh_jobs(fields,scope) VALUES (?1,?2) RETURNING id",
        [fields, scope],
        |row| row.get(0),
    )
}

fn touch_job(tx: &Transaction<'_>, id: i64) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE metadata_refresh_jobs SET updated_at=CURRENT_TIMESTAMP WHERE id=?1",
        [id],
    )?;
    Ok(())
}

fn job_on(connection: &Connection, id: i64) -> AppResult<MetadataJob> {
    Ok(connection.query_row(
        &format!(
            "SELECT j.id,j.fields,j.phase,j.paused,COUNT(i.page_id),
            COALESCE(SUM(i.state='pending_preview'),0),COALESCE(SUM(i.state='ready'),0),
            COALESCE(SUM(i.state='pending_apply'),0),COALESCE(SUM(i.state='changed'),0),
            COALESCE(SUM(i.state='unchanged'),0),COALESCE(SUM(i.state='skipped'),0),
            COALESCE(SUM(i.state='failed'),0),COALESCE(SUM(json_extract(i.added,'$.actor')),0),
            COALESCE(SUM(json_extract(i.added,'$.director')),0),
            COALESCE(SUM(json_extract(i.added,'$.tag')),0),
            COALESCE(SUM(json_extract(i.added,'$.category')),0),
            COALESCE(SUM(CASE WHEN i.state='ready' THEN ({APPROVED_ADDITIONS}) ELSE 0 END),0),j.scope
         FROM metadata_refresh_jobs j LEFT JOIN metadata_refresh_items i ON i.job_id=j.id
         WHERE j.id=?1 GROUP BY j.id"
        ),
        [id],
        |row| {
            Ok(MetadataJob {
                id: row.get(0)?,
                fields: json(row, 1)?,
                phase: code(row, 2)?,
                scope: code(row, 17)?,
                paused: row.get(3)?,
                total: row.get(4)?,
                pending_preview: row.get(5)?,
                ready: row.get(6)?,
                eligible: row.get(16)?,
                pending_apply: row.get(7)?,
                changed: row.get(8)?,
                unchanged: row.get(9)?,
                skipped: row.get(10)?,
                failed: row.get(11)?,
                added: AddedMetadata {
                    actor: row.get(12)?,
                    director: row.get(13)?,
                    tag: row.get(14)?,
                    category: row.get(15)?,
                },
            })
        },
    )?)
}

impl Database {
    pub(crate) fn create_metadata_job(
        &self,
        selection: MetadataSelection<'_>,
        fields: &[MetadataField],
        missing_actors: bool,
    ) -> AppResult<i64> {
        let fields = serde_json::to_string(fields)?;
        match selection {
            MetadataSelection::PageIds(ids) => {
                let mut connection = self.writer_connection()?;
                let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let scope = if missing_actors {
                    "explicit_missing_actors"
                } else {
                    "explicit"
                };
                let job = insert_job(&tx, &fields, scope)?;
                {
                    let insert_sql = if missing_actors {
                        format!("INSERT OR IGNORE INTO metadata_refresh_items(job_id,page_id,included_fields)
                                SELECT ?1,sp.id,?3 FROM source_pages sp JOIN torrent_cards tc ON tc.page_id=sp.id
                                WHERE sp.id=?2 AND {MISSING_ACTOR}")
                    } else {
                        "INSERT OR IGNORE INTO metadata_refresh_items(job_id,page_id,included_fields)
                         VALUES (?1,?2,?3)".into()
                    };
                    let mut insert = tx.prepare(&insert_sql)?;
                    for id in ids {
                        insert.execute(params![job, id, fields])?;
                    }
                }
                tx.commit()?;
                Ok(job)
            }
            MetadataSelection::AppliedFilters {
                query,
                storage_root,
            } => self.with_applied_torrent_filters(
                query,
                storage_root,
                |connection, filters, values| {
                    let tx =
                        connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    let scope = if missing_actors {
                        "filters_missing_actors"
                    } else {
                        "filters"
                    };
                    let job = insert_job(&tx, &fields, scope)?;
                    let preset = if missing_actors {
                        format!(" AND {MISSING_ACTOR}")
                    } else {
                        String::new()
                    };
                    tx.execute(
                        &format!(
                            "INSERT INTO metadata_refresh_items(job_id,page_id,included_fields)
                                  SELECT DISTINCT CAST(? AS INTEGER),sp.id,? {filters}{preset}"
                        ),
                        params_from_iter([job.to_string(), fields].iter().chain(values)),
                    )?;
                    tx.commit()?;
                    Ok(job)
                },
            ),
        }
    }

    pub(crate) fn metadata_job(&self, id: i64) -> AppResult<MetadataJob> {
        job_on(&self.open_archive_reader()?, id)
    }

    pub(crate) fn metadata_jobs(&self, offset: usize, limit: usize) -> AppResult<Vec<MetadataJob>> {
        let mut connection = self.open_archive_reader()?;
        let tx = connection.transaction()?;
        let ids = {
            let mut statement = tx.prepare(
                "SELECT id FROM metadata_refresh_jobs ORDER BY id DESC LIMIT ?1 OFFSET ?2",
            )?;
            let rows = statement
                .query_map(params![limit.min(METADATA_BATCH_SIZE), offset], |row| {
                    row.get(0)
                })?;
            rows.collect::<rusqlite::Result<Vec<i64>>>()?
        };
        ids.into_iter().map(|id| job_on(&tx, id)).collect()
    }

    pub(crate) fn metadata_job_items(
        &self,
        id: i64,
        offset: usize,
        limit: usize,
    ) -> AppResult<Vec<MetadataJobItem>> {
        let connection = self.open_archive_reader()?;
        let mut statement = connection.prepare(
            "SELECT i.page_id,i.state,i.reason,i.included,i.included_fields,i.fields,i.added,
                    json_extract(i.stamp,'$.parser'),sp.title
             FROM metadata_refresh_items i LEFT JOIN source_pages sp ON sp.id=i.page_id
             WHERE i.job_id=?1 ORDER BY i.page_id LIMIT ?2 OFFSET ?3",
        )?;
        let rows =
            statement.query_map(params![id, limit.min(METADATA_BATCH_SIZE), offset], |row| {
                Ok(MetadataJobItem {
                    page_id: row.get(0)?,
                    title: row.get(8)?,
                    state: code(row, 1)?,
                    reason: optional_reason(row, 2)?,
                    parser: row
                        .get::<_, Option<String>>(7)?
                        .map(|value| decode(7, serde_json::from_str(&value)))
                        .transpose()?,
                    included: row.get(3)?,
                    included_fields: json(row, 4)?,
                    fields: json(row, 5)?,
                    added: json(row, 6)?,
                })
            })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn pending_metadata_items(
        &self,
        id: i64,
        phase: RefreshPhase,
        limit: usize,
    ) -> AppResult<Vec<i64>> {
        let (phase, pending, _) = work_phase(phase);
        let connection = self.open_archive_reader()?;
        let mut statement = connection.prepare(
            "SELECT i.page_id FROM metadata_refresh_items i
             JOIN metadata_refresh_jobs j ON j.id=i.job_id
             WHERE i.job_id=?1 AND i.state=?2 AND j.phase=?3 AND j.paused=0
             ORDER BY i.page_id LIMIT ?4",
        )?;
        let rows = statement.query_map(
            params![id, pending, phase, limit.min(METADATA_BATCH_SIZE)],
            |row| row.get(0),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn metadata_running(&self, id: i64, phase: RefreshPhase) -> AppResult<bool> {
        Ok(self.open_archive_reader()?.query_row(
            "SELECT phase=?2 AND paused=0 FROM metadata_refresh_jobs WHERE id=?1",
            params![id, work_phase(phase).0],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn advance_metadata_job(&self, id: i64, phase: RefreshPhase) -> AppResult<()> {
        let (phase, pending, next) = work_phase(phase);
        self.writer_connection()?.execute(
            "UPDATE metadata_refresh_jobs SET phase=?4,updated_at=CURRENT_TIMESTAMP
             WHERE id=?1 AND phase=?2 AND paused=0
             AND NOT EXISTS(SELECT 1 FROM metadata_refresh_items WHERE job_id=?1 AND state=?3)",
            params![id, phase, pending, next],
        )?;
        Ok(())
    }

    pub(crate) fn pause_metadata_job(&self, id: i64, paused: bool) -> AppResult<()> {
        self.writer_connection()?.execute(
            "UPDATE metadata_refresh_jobs SET paused=?2,updated_at=CURRENT_TIMESTAMP
             WHERE id=?1 AND phase IN ('previewing','applying')",
            params![id, paused],
        )?;
        Ok(())
    }

    pub(crate) fn discard_metadata_job(&self, id: i64) -> AppResult<()> {
        let removed = self
            .writer_connection()?
            .execute("DELETE FROM metadata_refresh_jobs WHERE id=?1", [id])?;
        if removed == 0 {
            return Err("The metadata job no longer exists.".into());
        }
        Ok(())
    }
}

fn review_fields(
    tx: &Transaction<'_>,
    page_id: i64,
    fields: &[MetadataField],
    candidates: &[MetadataValue],
) -> AppResult<Vec<MetadataFieldReview>> {
    let mut existing = tx.prepare(
        "SELECT EXISTS(SELECT 1 FROM page_attributes pa JOIN attributes a ON pa.attribute_id=a.id
                      WHERE pa.page_id=?1 AND a.kind=?2 AND a.normalized_value<>'')
             OR EXISTS(SELECT 1 FROM page_attribute_overrides
                       WHERE page_id=?1 AND kind=?2 AND removed=0 AND normalized_value<>'')",
    )?;
    let mut removed = tx.prepare(
        "SELECT normalized_value FROM page_attribute_overrides
         WHERE page_id=?1 AND kind=?2 AND removed=1",
    )?;
    let mut review = Vec::with_capacity(fields.len());
    for &field in fields {
        let args = params![page_id, field.kind()];
        let mut view = MetadataFieldReview {
            field,
            status: FieldStatus::NoValues,
            excluded_values: 0,
            values: Vec::new(),
        };
        if existing.query_row(args, |row| row.get::<_, bool>(0))? {
            view.status = FieldStatus::Filled;
        } else {
            let excluded = removed
                .query_map(args, |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
            if excluded.contains("") {
                view.status = FieldStatus::Suppressed;
            } else {
                for value in candidates.iter().filter(|value| value.field == field) {
                    if excluded.contains(&value.normalized_value) {
                        view.excluded_values += 1;
                    } else {
                        view.values.push(value.clone());
                    }
                }
                if !view.values.is_empty() {
                    view.status = FieldStatus::Available;
                } else if view.excluded_values > 0 {
                    view.status = FieldStatus::RemovedValues;
                }
            }
        }
        review.push(view);
    }
    Ok(review)
}

fn unchanged_reason(fields: &[MetadataFieldReview]) -> RefreshReason {
    if fields.iter().any(|field| {
        matches!(
            field.status,
            FieldStatus::Suppressed | FieldStatus::RemovedValues
        )
    }) {
        RefreshReason::Protected
    } else if fields
        .iter()
        .any(|field| field.status == FieldStatus::Filled)
    {
        RefreshReason::Filled
    } else {
        RefreshReason::NoValues
    }
}

impl Database {
    pub(crate) fn save_metadata_preview(
        &self,
        id: i64,
        page_id: i64,
        selected: &[MetadataField],
        result: Result<(MetadataPreview, PreviewStamp), MetadataPreviewError>,
    ) -> AppResult<()> {
        let mut connection = self.writer_connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = match result {
            Ok((preview, stamp)) => match route_on(&tx, page_id)? {
                Some(route) if stamp.matches_route(&route) => Ok((preview, stamp)),
                Some(_) => Err(RefreshReason::Stale),
                None => Err(RefreshReason::Missing),
            },
            Err(error) => Err(error.into()),
        };
        let (state, reason, stamp, fields) = match result {
            Ok((preview, stamp)) => {
                let fields = review_fields(&tx, page_id, selected, &preview.values)?;
                let (state, reason) = if fields
                    .iter()
                    .any(|field| field.status == FieldStatus::Available)
                {
                    ("ready", None)
                } else {
                    ("unchanged", Some(unchanged_reason(&fields)))
                };
                (state, reason, Some(serde_json::to_string(&stamp)?), fields)
            }
            Err(RefreshReason::Missing) => {
                ("skipped", Some(RefreshReason::Missing), None, Vec::new())
            }
            Err(reason) => ("failed", Some(reason), None, Vec::new()),
        };
        tx.execute(
            "UPDATE metadata_refresh_items SET state=?3,reason=?4,stamp=?5,fields=?6
             WHERE job_id=?1 AND page_id=?2 AND state='pending_preview'",
            params![
                id,
                page_id,
                state,
                make_reason_code(reason)?,
                stamp,
                serde_json::to_string(&fields)?
            ],
        )?;
        touch_job(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn review_metadata_item(
        &self,
        id: i64,
        page_id: i64,
        included: bool,
        fields: &[MetadataField],
    ) -> AppResult<()> {
        let mut connection = self.writer_connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE metadata_refresh_items SET included=?3,included_fields=?4
             WHERE job_id=?1 AND page_id=?2 AND state='ready'
             AND EXISTS(SELECT 1 FROM metadata_refresh_jobs WHERE id=?1 AND phase='review')",
            params![id, page_id, included, serde_json::to_string(fields)?],
        )?;
        if updated == 0 {
            return Err("The metadata item is unavailable for review.".into());
        }
        touch_job(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn begin_metadata_apply(&self, id: i64) -> AppResult<()> {
        let mut connection = self.writer_connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let advanced = tx.execute(
            "UPDATE metadata_refresh_jobs SET phase='applying',updated_at=CURRENT_TIMESTAMP
             WHERE id=?1 AND phase='review'",
            [id],
        )?;
        if advanced == 0 {
            return Err("The metadata job is unavailable for apply.".into());
        }
        tx.execute(
            &format!(
                "UPDATE metadata_refresh_items AS i SET state='pending_apply'
                      WHERE job_id=?1 AND state='ready' AND {APPROVED_ADDITIONS}"
            ),
            [id],
        )?;
        tx.execute(
            "UPDATE metadata_refresh_items SET state='skipped',reason='deselected'
             WHERE job_id=?1 AND state='ready'",
            [id],
        )?;
        tx.execute(
            "UPDATE metadata_refresh_jobs SET phase='complete' WHERE id=?1
             AND NOT EXISTS(SELECT 1 FROM metadata_refresh_items WHERE job_id=?1 AND state='pending_apply')",
            [id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn review_all_metadata_items(&self, id: i64, included: bool) -> AppResult<()> {
        let mut connection = self.writer_connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE metadata_refresh_items SET included=?2,
                included_fields=(SELECT fields FROM metadata_refresh_jobs WHERE id=?1)
             WHERE job_id=?1 AND state='ready'
             AND EXISTS(SELECT 1 FROM metadata_refresh_jobs WHERE id=?1 AND phase='review')",
            params![id, included],
        )?;
        touch_job(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn retry_failed_metadata(&self, id: i64) -> AppResult<()> {
        let mut connection = self.writer_connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let retried = tx.execute(
            "UPDATE metadata_refresh_items SET
               state=CASE WHEN stamp IS NOT NULL AND reason IN ('busy','storage_error')
                          THEN 'pending_apply' ELSE 'pending_preview' END,
               stamp=CASE WHEN reason IN ('busy','storage_error') THEN stamp END,
               fields=CASE WHEN stamp IS NOT NULL AND reason IN ('busy','storage_error')
                           THEN fields ELSE '[]' END,reason=NULL,added='{}'
             WHERE job_id=?1 AND state='failed'
             AND EXISTS(SELECT 1 FROM metadata_refresh_jobs WHERE id=?1 AND phase='complete')",
            [id],
        )?;
        if retried == 0 {
            return Err("Finish the metadata job before retrying failed items.".into());
        }
        tx.execute(
            "UPDATE metadata_refresh_jobs SET
               phase=CASE WHEN EXISTS(SELECT 1 FROM metadata_refresh_items
                                       WHERE job_id=?1 AND state='pending_preview')
                          THEN 'previewing' ELSE 'applying' END,updated_at=CURRENT_TIMESTAMP
             WHERE id=?1",
            [id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn retry_metadata_item(&self, id: i64, page_id: i64) -> AppResult<()> {
        let mut connection = self.writer_connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (reason, has_stamp, phase) = tx
            .query_row(
                "SELECT i.reason,i.stamp IS NOT NULL,j.phase
             FROM metadata_refresh_items i JOIN metadata_refresh_jobs j ON j.id=i.job_id
             WHERE i.job_id=?1 AND i.page_id=?2 AND i.state='failed'",
                params![id, page_id],
                |row| {
                    Ok((
                        optional_reason(row, 0)?,
                        row.get::<_, bool>(1)?,
                        code::<RefreshPhase>(row, 2)?,
                    ))
                },
            )
            .optional()?
            .ok_or("The metadata item does not have a retryable failure.")?;
        let reuse_review = has_stamp
            && matches!(
                reason,
                Some(RefreshReason::Busy | RefreshReason::StorageError)
            );
        let (phase_name, pending, _) = work_phase(if reuse_review {
            RefreshPhase::Applying
        } else {
            RefreshPhase::Previewing
        });
        if phase != RefreshPhase::Complete
            && !(phase == RefreshPhase::Applying && reuse_review)
            && !(phase == RefreshPhase::Previewing && !reuse_review)
        {
            return Err("Finish the current metadata job phase before retrying this item.".into());
        }
        tx.execute(
            "UPDATE metadata_refresh_items SET state=?3,reason=NULL,
                stamp=CASE WHEN ?4 THEN stamp END,
                fields=CASE WHEN ?4 THEN fields ELSE '[]' END,added='{}'
             WHERE job_id=?1 AND page_id=?2",
            params![id, page_id, pending, reuse_review],
        )?;
        tx.execute(
            "UPDATE metadata_refresh_jobs SET phase=?2,updated_at=CURRENT_TIMESTAMP WHERE id=?1",
            params![id, phase_name],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn finish_apply(
    tx: &Transaction<'_>,
    id: i64,
    page_id: i64,
    state: &str,
    reason: Option<RefreshReason>,
    added: AddedMetadata,
    fields: Option<&[MetadataFieldReview]>,
) -> AppResult<()> {
    let updated = tx.execute(
        "UPDATE metadata_refresh_items SET state=?3,reason=?4,added=?5,fields=COALESCE(?6,fields)
         WHERE job_id=?1 AND page_id=?2 AND state='pending_apply'",
        params![
            id,
            page_id,
            state,
            make_reason_code(reason)?,
            serde_json::to_string(&added)?,
            fields.map(serde_json::to_string).transpose()?,
        ],
    )?;
    if updated != 0 {
        touch_job(tx, id)?;
    }
    Ok(())
}

fn validate_preview(
    tx: &Transaction<'_>,
    page_id: i64,
    leased: &ArchivedTorrentRoute,
    stamp: &PreviewStamp,
    current_parser: impl FnOnce(&ArchivedTorrentRoute) -> Option<ArchiveParserFingerprint>,
) -> AppResult<Option<RefreshReason>> {
    let Some(route) = route_on(tx, page_id)? else {
        return Ok(Some(RefreshReason::Missing));
    };
    if !stamp.matches_route(&route) || route.url != leased.url {
        return Ok(Some(RefreshReason::Stale));
    }
    let moving: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM torrent_moves WHERE page_id=?1)",
        [page_id],
        |row| row.get(0),
    )?;
    if moving {
        return Ok(Some(RefreshReason::Busy));
    }
    if current_parser(&route).as_ref() != Some(&stamp.parser) {
        return Ok(Some(RefreshReason::Stale));
    }
    let unchanged = matches!(
        capture_on(tx, page_id, &route, stamp.capture_bytes)?,
        ArchivedTorrentCapture::Html(html)
            if html.len() == stamp.capture_bytes && archive_digest(&html) == stamp.capture_sha256
    );
    Ok((!unchanged).then_some(RefreshReason::Stale))
}

fn add_reviewed_fields(
    tx: &Transaction<'_>,
    page_id: i64,
    fields: &[MetadataFieldReview],
) -> AppResult<AddedMetadata> {
    let mut lookup =
        tx.prepare("SELECT id FROM attributes WHERE kind=?1 AND normalized_value=?2")?;
    let mut link =
        tx.prepare("INSERT OR IGNORE INTO page_attributes(page_id,attribute_id) VALUES (?1,?2)")?;
    let mut added = AddedMetadata::default();
    for field in fields {
        for value in &field.values {
            let kind = field.field.kind();
            let attribute = match lookup
                .query_row(params![kind, value.normalized_value], |row| row.get(0))
                .optional()?
            {
                Some(id) => id,
                None => upsert_attribute(
                    tx,
                    &MetadataAttribute {
                        kind: kind.to_owned(),
                        label: match field.field {
                            MetadataField::Actor => "Actor",
                            MetadataField::Director => "Director",
                            MetadataField::Tag => "Tag",
                            MetadataField::Category => "Category",
                        }
                        .to_owned(),
                        value: value.value.clone(),
                        source_url: None,
                        is_female: None,
                    },
                )?,
            };
            if link.execute(params![page_id, attribute])? > 0 {
                added.increment(field.field);
            }
        }
    }
    if added.total() > 0 {
        tx.execute(
            "UPDATE torrent_cards SET revision=revision+1 WHERE page_id=?1",
            [page_id],
        )?;
        refresh_page_search_index(tx, page_id)?;
    }
    Ok(added)
}

impl Database {
    pub(crate) fn apply_metadata_item(
        &self,
        id: i64,
        page_id: i64,
        current_parser: impl FnOnce(&ArchivedTorrentRoute) -> Option<ArchiveParserFingerprint>,
    ) -> AppResult<()> {
        let route = self.archived_torrent_route(page_id)?;
        let lease = match &route {
            Some(route) => self.try_content_lease(&route.url)?,
            None => None,
        };
        let mut connection = self.writer_connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pending = tx
            .query_row(
                "SELECT stamp,included_fields,fields FROM metadata_refresh_items
             WHERE job_id=?1 AND page_id=?2 AND state='pending_apply'",
                params![id, page_id],
                |row| {
                    Ok((
                        json::<PreviewStamp>(row, 0)?,
                        json::<Vec<MetadataField>>(row, 1)?,
                        json::<Vec<MetadataFieldReview>>(row, 2)?,
                    ))
                },
            )
            .optional()?;
        let Some((stamp, selected, mut reviewed)) = pending else {
            return Ok(());
        };
        let reason = match &route {
            None => Some(RefreshReason::Missing),
            Some(_) if lease.is_none() => Some(RefreshReason::Busy),
            Some(route) => validate_preview(&tx, page_id, route, &stamp, current_parser)?,
        };
        if let Some(reason) = reason {
            let state = if reason == RefreshReason::Missing {
                "skipped"
            } else {
                "failed"
            };
            finish_apply(
                &tx,
                id,
                page_id,
                state,
                Some(reason),
                AddedMetadata::default(),
                None,
            )?;
        } else {
            let approved: Vec<_> = reviewed
                .iter_mut()
                .filter(|field| {
                    field.status == FieldStatus::Available && selected.contains(&field.field)
                })
                .collect();
            let kinds: Vec<_> = approved.iter().map(|field| field.field).collect();
            let candidates: Vec<_> = approved
                .iter()
                .flat_map(|field| field.values.iter().cloned())
                .collect();
            let fields = review_fields(&tx, page_id, &kinds, &candidates)?;
            let added = add_reviewed_fields(&tx, page_id, &fields)?;
            let (state, reason) = if added.total() > 0 {
                ("changed", None)
            } else {
                ("unchanged", Some(unchanged_reason(&fields)))
            };
            for (review, mut current) in approved.into_iter().zip(fields) {
                current.excluded_values += review.excluded_values;
                *review = current;
            }
            finish_apply(&tx, id, page_id, state, reason, added, Some(&reviewed))?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn fail_metadata_apply(&self, id: i64, page_id: i64) -> AppResult<()> {
        let mut connection = self.writer_connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        finish_apply(
            &tx,
            id,
            page_id,
            "failed",
            Some(RefreshReason::StorageError),
            AddedMetadata::default(),
            None,
        )?;
        tx.commit()?;
        Ok(())
    }
}
