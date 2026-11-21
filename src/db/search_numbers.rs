use std::borrow::Cow;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use super::Database;
use crate::knife::search::{BladeSpecifications, LENGTH_FIELD, THICKNESS_FIELD};
use crate::models::{parse_search_number, ExtensionFilterValue, SearchQuery};
use crate::AppResult;

const BATCH_SIZE: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NumberField {
    BladeLength,
    BladeThickness,
    Attribute(String),
}

impl NumberField {
    pub(crate) const BLADE_FIELDS: [Self; 2] = [Self::BladeLength, Self::BladeThickness];

    pub(crate) fn attribute(attribute: &str) -> Self {
        match attribute {
            LENGTH_FIELD => Self::BladeLength,
            THICKNESS_FIELD => Self::BladeThickness,
            _ => Self::Attribute(attribute.to_owned()),
        }
    }

    pub(crate) fn for_query(query: &SearchQuery) -> Vec<Self> {
        let mut fields = Vec::new();
        if query.knife.length.is_set() {
            fields.push(Self::BladeLength);
        }
        if query.knife.thickness.is_set() {
            fields.push(Self::BladeThickness);
        }
        fields.extend(query.extension_filters.iter().filter_map(|filter| {
            (filter.is_set() && matches!(&filter.value, ExtensionFilterValue::NumberRange { .. }))
                .then(|| Self::attribute(&filter.field.attribute))
        }));
        fields
    }

    fn id(&self) -> Cow<'_, str> {
        match self {
            Self::BladeLength => LENGTH_FIELD.into(),
            Self::BladeThickness => THICKNESS_FIELD.into(),
            Self::Attribute(kind) => format!("attribute/{kind}").into(),
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        match id {
            LENGTH_FIELD => Some(Self::BladeLength),
            THICKNESS_FIELD => Some(Self::BladeThickness),
            _ => id
                .strip_prefix("attribute/")
                .map(|kind| Self::Attribute(kind.into())),
        }
    }

    fn revision(&self) -> i64 {
        // Increase the revision of a field when its numeric conversion changes.
        match self {
            Self::BladeLength | Self::BladeThickness => 1,
            Self::Attribute(_) => 1,
        }
    }

    fn register(&self, connection: &Connection) -> AppResult<()> {
        connection.execute(
            "INSERT OR IGNORE INTO search_numeric_fields(field_id, revision) VALUES (?1, ?2)",
            params![self.id().as_ref(), self.revision()],
        )?;
        Ok(())
    }

    pub(super) fn is_ready(&self, connection: &Connection) -> AppResult<bool> {
        Ok(connection
            .query_row(
                "SELECT ready FROM search_numeric_fields WHERE field_id=?1 AND revision=?2",
                params![self.id().as_ref(), self.revision()],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    pub(super) fn append_range(
        &self,
        sql: &mut String,
        params: &mut Vec<String>,
        (min, max): (Option<f64>, Option<f64>),
    ) {
        sql.push_str(
            " AND source_pages.id IN (SELECT page_id FROM search_numeric_values
              WHERE field_id=? AND revision=CAST(? AS INTEGER)",
        );
        params.push(self.id().into_owned());
        params.push(self.revision().to_string());
        if let Some(min) = min {
            sql.push_str(" AND numeric_value >= CAST(? AS REAL)");
            params.push(min.to_string());
        }
        if let Some(max) = max {
            sql.push_str(" AND numeric_value <= CAST(? AS REAL)");
            params.push(max.to_string());
        }
        sql.push(')');
    }
}

pub(super) fn initialize(connection: &Connection) -> AppResult<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS search_numeric_fields (
            field_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            last_page_id INTEGER NOT NULL DEFAULT 0,
            ready INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(field_id, revision)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS search_numeric_values (
            page_id INTEGER NOT NULL REFERENCES source_pages(id) ON DELETE CASCADE,
            field_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            numeric_value REAL NOT NULL,
            PRIMARY KEY(page_id, field_id, revision, numeric_value),
            FOREIGN KEY(field_id, revision) REFERENCES search_numeric_fields(field_id, revision)
                ON DELETE CASCADE
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS idx_search_numeric_range
            ON search_numeric_values(field_id, revision, numeric_value, page_id);",
    )?;
    for field in NumberField::BLADE_FIELDS {
        field.register(connection)?;
    }
    Ok(())
}

pub(super) fn refresh_page(connection: &Connection, page_id: i64) -> AppResult<()> {
    let mut fields =
        connection.prepare_cached("SELECT field_id, revision FROM search_numeric_fields")?;
    let mut rows = fields.query([])?;
    let mut blade = None;
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        let revision: i64 = row.get(1)?;
        let Some(field) = NumberField::from_id(id).filter(|field| field.revision() == revision)
        else {
            continue;
        };
        refresh_field(connection, page_id, &field, &mut blade)?;
    }
    Ok(())
}

fn refresh_field(
    connection: &Connection,
    page_id: i64,
    field: &NumberField,
    blade: &mut Option<BladeSpecifications>,
) -> AppResult<()> {
    let id = field.id();
    let revision = field.revision();
    connection
        .prepare_cached(
            "DELETE FROM search_numeric_values WHERE page_id=?1 AND field_id=?2 AND revision=?3",
        )?
        .execute(params![page_id, id.as_ref(), revision])?;

    let mut insert = connection.prepare_cached(
        "INSERT OR IGNORE INTO search_numeric_values(page_id,field_id,revision,numeric_value)
         VALUES (?1,?2,?3,?4)",
    )?;
    let mut save = |value| insert.execute(params![page_id, id.as_ref(), revision, value]);
    if let NumberField::Attribute(kind) = field {
        let mut statement = connection.prepare_cached(
            "SELECT a.value FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
             WHERE pa.page_id=?1 AND a.kind=?2",
        )?;
        let mut rows = statement.query(params![page_id, kind])?;
        while let Some(row) = rows.next()? {
            if let Some(value) = parse_search_number(row.get_ref(0)?.as_str()?) {
                save(value)?;
            }
        }
        return Ok(());
    }
    if blade.is_none() {
        *blade = Some(read_blade(connection, page_id)?);
    }
    let specs = blade
        .as_ref()
        .expect("blade specifications were initialized");
    let value = match field {
        NumberField::BladeLength => specs.blade_length(),
        NumberField::BladeThickness => specs.blade_thickness(),
        NumberField::Attribute(_) => unreachable!(),
    };
    if let Some(value) = value {
        save(value)?;
    }
    Ok(())
}

fn read_blade(connection: &Connection, page_id: i64) -> AppResult<BladeSpecifications> {
    let mut statement = connection.prepare_cached(
        "SELECT a.kind, a.value FROM knife_sources ks
         JOIN page_attributes pa ON pa.page_id=ks.page_id
         JOIN attributes a ON a.id=pa.attribute_id
         WHERE ks.page_id=?1 AND a.kind IN (
             'blade_length_mm','blade_length_inches','knife.blade_length',
             'blade_thickness_mm','blade_thickness_inches','knife.blade_thickness',
             'technical_details')
         ORDER BY a.id",
    )?;
    let mut rows = statement.query([page_id])?;
    let mut specs = BladeSpecifications::default();
    while let Some(row) = rows.next()? {
        specs.record(row.get_ref(0)?.as_str()?, row.get_ref(1)?.as_str()?);
    }
    Ok(specs)
}

impl Database {
    pub(crate) fn reserve_number_backfill(
        &self,
        fields: Vec<NumberField>,
    ) -> Option<NumberBackfill> {
        let mut running = self
            .runtime
            .number_backfills
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fields: Vec<_> = fields
            .into_iter()
            .filter(|field| running.insert(field.clone()))
            .collect();
        (!fields.is_empty()).then(|| NumberBackfill {
            database: self.clone(),
            fields,
        })
    }

    /// A short write transaction reads the latest source data and commits the
    /// values and cursor together. Page writers refresh the same revision.
    fn backfill_number_batch(&self, field: &NumberField) -> AppResult<bool> {
        let mut writer = self.writer_connection()?;
        let transaction = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        field.register(&transaction)?;
        let id = field.id();
        let revision = field.revision();
        let (cursor, ready): (i64, bool) = transaction.query_row(
            "SELECT last_page_id,ready FROM search_numeric_fields WHERE field_id=?1 AND revision=?2",
            params![id.as_ref(), revision],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if ready {
            return Ok(false);
        }
        let pages: Vec<i64> = {
            let sql = match field {
                NumberField::Attribute(_) => {
                    "SELECT id FROM source_pages WHERE id>?1 ORDER BY id LIMIT ?2"
                }
                _ => "SELECT page_id FROM knife_sources WHERE page_id>?1 ORDER BY page_id LIMIT ?2",
            };
            let mut statement = transaction.prepare_cached(sql)?;
            let pages = statement
                .query_map(params![cursor, BATCH_SIZE], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            pages
        };
        for &page_id in &pages {
            refresh_field(&transaction, page_id, field, &mut None)?;
        }
        let more = pages.len() == BATCH_SIZE;
        transaction.execute(
            "UPDATE search_numeric_fields SET last_page_id=?3, ready=?4
             WHERE field_id=?1 AND revision=?2",
            params![
                id.as_ref(),
                revision,
                pages.last().copied().unwrap_or(cursor),
                !more
            ],
        )?;
        transaction.commit()?;
        Ok(more)
    }
}

pub(crate) struct NumberBackfill {
    database: Database,
    fields: Vec<NumberField>,
}

impl NumberBackfill {
    pub(crate) fn run(self) -> AppResult<()> {
        self.database.initialize()?;
        for field in &self.fields {
            if field.is_ready(&*self.database.connect()?)? {
                continue;
            }
            while self.database.backfill_number_batch(field)? {
                std::thread::yield_now();
            }
        }
        Ok(())
    }
}

impl Drop for NumberBackfill {
    fn drop(&mut self) {
        let mut running = self
            .database
            .runtime
            .number_backfills
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for field in &self.fields {
            running.remove(field);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use archive_sift_scraper_api::search_filters::{FieldType, SearchField};

    use super::*;
    use crate::knife::search::{LENGTH, LENGTH_INCHES, THICKNESS, THICKNESS_INCHES};
    use crate::models::{
        BladeRange, ExtensionSearchFilter, KnifeFilters, MetadataAttribute, ScrapedImage,
        ScrapedItem,
    };

    fn save_page(
        database: &Database,
        model: &str,
        knife: bool,
        dimensions: &[(&str, &str)],
    ) -> i64 {
        let mut attributes = Vec::new();
        if knife {
            attributes.extend([
                ("catalog_profile", "knife"),
                ("manufacturer", "Example"),
                ("model", model),
            ]);
        }
        attributes.extend_from_slice(dimensions);
        let url = format!("https://example.test/products/{model}");
        database
            .upsert_scraped_item(&ScrapedItem {
                page_url: url.clone(),
                title: model.into(),
                site_key: "demo".into(),
                raw_html: String::new(),
                attributes: attributes
                    .into_iter()
                    .map(|(kind, value)| MetadataAttribute {
                        kind: kind.into(),
                        label: kind.into(),
                        value: value.into(),
                        source_url: None,
                        is_female: None,
                    })
                    .collect(),
                images: vec![ScrapedImage {
                    source_url: format!("{url}.jpg"),
                    preview_url: None,
                    alt_text: None,
                    width: None,
                    height: None,
                    sort_order: 0,
                    local_file_path: None,
                }],
            })
            .unwrap()
            .page_id
    }

    fn matching_images(database: &Database, query: &SearchQuery) -> BTreeSet<i64> {
        database
            .search_images(query)
            .unwrap()
            .iter()
            .map(|image| image.page_id())
            .collect()
    }

    #[test]
    fn legacy_knife_ranges_match_before_and_after_background_indexing() {
        let root = tempfile::tempdir().unwrap();
        let database = Database::new(root.path().join("library.sqlite3"));
        database.initialize().unwrap();
        let old = save_page(
            &database,
            "old",
            true,
            &[(
                "technical_details",
                "Blade Length: 2.7 in (69 mm); Толщина клинка: 4,0 мм",
            )],
        );
        let metric = save_page(
            &database,
            "metric",
            true,
            &[
                (LENGTH, "69"),
                (THICKNESS, "4"),
                (LENGTH_INCHES, "2"),
                (
                    "technical_details",
                    "Blade Length: 60 mm; Blade Thickness: 3 mm",
                ),
            ],
        );
        let inches = save_page(
            &database,
            "inches",
            true,
            &[(LENGTH_INCHES, "3.5"), (THICKNESS_INCHES, "0.15")],
        );
        save_page(&database, "unknown", true, &[(LENGTH, "unknown")]);
        save_page(
            &database,
            "other",
            false,
            &[(LENGTH_FIELD, "69"), (THICKNESS_FIELD, "4")],
        );
        // Model the first startup after upgrading a populated library.
        database
            .writer_connection()
            .unwrap()
            .execute("DELETE FROM search_numeric_values", [])
            .unwrap();

        let exact = |value: &str| BladeRange {
            min: value.into(),
            max: value.into(),
        };
        let dimensions = SearchQuery {
            knife: KnifeFilters {
                length: exact("69"),
                thickness: exact("4,0"),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut descriptor = SearchQuery {
            site_key: Some("demo".into()),
            extension_filters: vec![ExtensionSearchFilter {
                field: SearchField {
                    attribute: LENGTH_FIELD.into(),
                    label: "Blade length".into(),
                    kind: FieldType::NumberRange,
                    unit: Some("mm".into()),
                },
                value: ExtensionFilterValue::NumberRange {
                    min: "88,9".into(),
                    max: "88.9".into(),
                },
            }],
            knife: KnifeFilters {
                thickness: exact("3,81"),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            matching_images(&database, &dimensions),
            [old, metric].into()
        );
        assert_eq!(matching_images(&database, &descriptor), [inches].into());

        let field = NumberField::BladeLength;
        assert!(!field.is_ready(&database.connect().unwrap()).unwrap());
        let job = database
            .reserve_number_backfill(NumberField::BLADE_FIELDS.into())
            .unwrap();
        assert!(database
            .reserve_number_backfill(vec![field.clone()])
            .is_none());
        job.run().unwrap();
        assert!(field.is_ready(&database.connect().unwrap()).unwrap());
        assert_eq!(
            matching_images(&database, &dimensions),
            [old, metric].into()
        );
        assert_eq!(matching_images(&database, &descriptor), [inches].into());

        let mut sql = "EXPLAIN QUERY PLAN SELECT id FROM source_pages WHERE 1".to_owned();
        let mut arguments = Vec::new();
        field.append_range(&mut sql, &mut arguments, (Some(60.0), Some(70.0)));
        let connection = database.connect().unwrap();
        let mut statement = connection.prepare(&sql).unwrap();
        let plan = statement
            .query_map(rusqlite::params_from_iter(arguments), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n");
        assert!(plan.contains("idx_search_numeric_range"), "{plan}");

        descriptor.extension_filters[0].value = ExtensionFilterValue::NumberRange {
            min: "-1".into(),
            max: "90".into(),
        };
        assert!(database.search_images(&descriptor).is_err());
    }

    #[test]
    fn partial_backfill_resumes_and_keeps_edits_made_between_batches() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("library.sqlite3");
        let database = Database::new(&path);
        database.initialize().unwrap();
        let first = save_page(&database, "first", true, &[(LENGTH, "70")]);
        for index in 0..BATCH_SIZE {
            save_page(
                &database,
                &format!("legacy-{index}"),
                true,
                &[(LENGTH, "80")],
            );
        }
        database
            .writer_connection()
            .unwrap()
            .execute("DELETE FROM search_numeric_values", [])
            .unwrap();

        let field = NumberField::BladeLength;
        assert!(database.backfill_number_batch(&field).unwrap());
        let progress: (i64, bool) = database
            .connect()
            .unwrap()
            .query_row(
                "SELECT last_page_id, ready FROM search_numeric_fields WHERE field_id = ?1",
                [LENGTH_FIELD],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(progress, (BATCH_SIZE as i64, false));

        assert_eq!(
            save_page(&database, "first", true, &[(LENGTH, "69")]),
            first
        );
        let late = save_page(&database, "late", true, &[(LENGTH_FIELD, "69")]);
        let resumed = Database::new(&path);
        resumed
            .reserve_number_backfill(vec![field.clone()])
            .unwrap()
            .run()
            .unwrap();

        let query = SearchQuery {
            knife: KnifeFilters {
                length: BladeRange {
                    min: "69".into(),
                    max: "69".into(),
                },
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(field.is_ready(&resumed.connect().unwrap()).unwrap());
        assert_eq!(matching_images(&resumed, &query), [first, late].into());
        assert_eq!(save_page(&database, "first", true, &[]), first);
        assert_eq!(matching_images(&resumed, &query), [late].into());

        let writer = database.writer_connection().unwrap();
        writer
            .execute("DELETE FROM source_pages WHERE id=?1", [late])
            .unwrap();
        let values: i64 = writer
            .query_row(
                "SELECT count(*) FROM search_numeric_values WHERE page_id IN (?1, ?2)",
                [first, late],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(values, 0);
    }
}
