use super::*;
use crate::error::LibraryError;
use crate::fs::torrent::{valid_year, RELEASE_DATE_KINDS};
use crate::fs::torrent_metainfo::TorrentMetainfo;
use crate::models::{
    torrent_year_bounds, TorrentAttachment, TorrentCard, TorrentEdit, TorrentFacet, TorrentField,
    TorrentImage, TorrentPage, TorrentQuery, TorrentSummary, TorrentSummaryPage,
    TORRENT_UNAVAILABLE_NOTICE, TORRENT_VIDEO_FIELDS,
};
use rusqlite::functions::FunctionFlags;
use std::io::Read;
use std::time::{Duration, Instant};

#[cfg(feature = "search-benchmark")]
pub mod benchmark;
#[cfg(test)]
mod discovery_tests;
mod search;
#[cfg(test)]
mod search_tests;

use search::{check_search_cancellation, uses_shared_text_matches, TorrentSelection};

const SAVED_TORRENT: &str =
    "length(f.filename)>8 AND lower(substr(f.filename,-8))='.torrent' AND trim(f.local_file_path)<>''";
const TORRENT_PRESENCE_TTL: Duration = Duration::from_secs(15);
const MAX_TORRENT_PRESENCE_ENTRIES: usize = 8_192;
const TORRENT_CANDIDATE_BATCH: usize = 64;
const TORRENT_DISCOVERY_MIGRATION: &str = "torrent-discovery-v2";

#[derive(Default)]
pub(super) struct TorrentPresence {
    entries: HashMap<PathBuf, HashMap<String, (Instant, bool)>>,
    generation: u64,
}

impl TorrentPresence {
    fn exists(cache: &Mutex<Self>, root: &Path, path: &str) -> bool {
        let path = path.replace('\\', "/");
        let generation = {
            let cache = cache.lock().unwrap();
            if let Some((checked, exists)) =
                cache.entries.get(root).and_then(|files| files.get(&path))
            {
                if checked.elapsed() < TORRENT_PRESENCE_TTL {
                    return *exists;
                }
            }
            cache.generation
        };
        let exists = crate::fs::torrent::local_torrent_file_exists(root, &path);
        let mut cache = cache.lock().unwrap();
        if cache.generation == generation {
            if cache.entries.len() >= 4 && !cache.entries.contains_key(root) {
                cache.entries.clear();
            }
            let files = cache.entries.entry(root.to_owned()).or_default();
            if files.len() == MAX_TORRENT_PRESENCE_ENTRIES && !files.contains_key(&path) {
                files.retain(|_, (checked, _)| checked.elapsed() < TORRENT_PRESENCE_TTL);
                if files.len() == MAX_TORRENT_PRESENCE_ENTRIES {
                    files.clear();
                }
            }
            files.insert(path, (Instant::now(), exists));
        }
        exists
    }
}

fn fold(value: &str) -> String {
    value.trim().to_lowercase()
}

fn fold_video(value: &str) -> String {
    fold(value).replace('.', "").replace('×', "x")
}

fn read_torrent_names(root: &Path, relative: &str) -> Option<Vec<String>> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let portable = relative.replace('\\', "/");
    let path = Path::new(&portable);
    if !crate::fs::torrent::is_torrent_file(&portable)
        || !path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    let path = root.join(path).canonicalize().ok()?;
    if !path.starts_with(root) {
        return None;
    }
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    Some(TorrentMetainfo::parse(&bytes).ok()?.file_names())
}

pub(super) fn initialize(connection: &mut Connection) -> AppResult<()> {
    // Take the writer lock before checking the marker so another process cannot
    // decide to run the same migration while we are backfilling the library.
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let cards_existed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='torrent_cards')",
        [],
        |row| row.get(0),
    )?;
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS torrent_cards (
            page_id INTEGER PRIMARY KEY REFERENCES source_pages(id) ON DELETE CASCADE,
            primary_studio TEXT NOT NULL DEFAULT '', directory TEXT,
            folder_name TEXT,
            primary_image_id INTEGER REFERENCES images(id) ON DELETE SET NULL,
            is_downloaded INTEGER NOT NULL DEFAULT 0 CHECK (is_downloaded IN (0, 1)),
            revision INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS page_attribute_overrides (
            page_id INTEGER NOT NULL REFERENCES source_pages(id) ON DELETE CASCADE,
            kind TEXT NOT NULL, normalized_value TEXT NOT NULL, value TEXT NOT NULL,
            removed INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(page_id,kind,normalized_value)
        );
        CREATE TABLE IF NOT EXISTS torrent_moves (
            page_id INTEGER PRIMARY KEY REFERENCES source_pages(id) ON DELETE CASCADE,
            payload TEXT NOT NULL, committed INTEGER NOT NULL DEFAULT 0
        );
        INSERT OR IGNORE INTO app_schema_migrations(migration_key) VALUES('torrent-library-v1');
    "#,
    )?;
    let card_columns = tx
        .prepare("PRAGMA table_info(torrent_cards)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !card_columns.iter().any(|name| name == "primary_image_id") {
        tx.execute_batch("ALTER TABLE torrent_cards ADD COLUMN primary_image_id INTEGER REFERENCES images(id) ON DELETE SET NULL;")?;
    }
    if !card_columns.iter().any(|name| name == "folder_name") {
        tx.execute_batch("ALTER TABLE torrent_cards ADD COLUMN folder_name TEXT;")?;
    }
    if !card_columns.iter().any(|name| name == "is_downloaded") {
        tx.execute_batch(
            "ALTER TABLE torrent_cards ADD COLUMN is_downloaded INTEGER NOT NULL DEFAULT 0
             CHECK (is_downloaded IN (0, 1));",
        )?;
    }
    let attachment_columns = tx
        .prepare("PRAGMA table_info(page_attachments)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !attachment_columns
        .iter()
        .any(|name| name == "torrent_file_names")
    {
        tx.execute_batch("ALTER TABLE page_attachments ADD COLUMN torrent_file_names TEXT;")?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_torrent_cards_primary_image ON torrent_cards(primary_image_id) WHERE primary_image_id IS NOT NULL;
         INSERT OR IGNORE INTO app_schema_migrations(migration_key) VALUES('torrent-primary-image-v1');",
    )?;
    let discovered: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM app_schema_migrations WHERE migration_key=?1)",
        [TORRENT_DISCOVERY_MIGRATION],
        |row| row.get(0),
    )?;
    if !cards_existed || !discovered {
        discover_legacy_cards(&tx)?;
        tx.execute(
            "INSERT INTO app_schema_migrations(migration_key) VALUES(?1)
             ON CONFLICT(migration_key) DO UPDATE SET applied_at=excluded.applied_at",
            [TORRENT_DISCOVERY_MIGRATION],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn discover_legacy_cards(tx: &Transaction<'_>) -> AppResult<()> {
    tx.execute_batch(
        "INSERT OR IGNORE INTO torrent_cards(page_id,primary_studio)
         SELECT sp.id, COALESCE((
             SELECT a.value FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
             WHERE pa.page_id=sp.id AND a.kind='studio' ORDER BY a.id LIMIT 1
         ), '') FROM source_pages sp WHERE
             EXISTS(SELECT 1 FROM page_attachments f WHERE f.page_id=sp.id) OR
             EXISTS(SELECT 1 FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
                 WHERE pa.page_id=sp.id AND a.kind IN ('attachment','magnet'));",
    )?;
    // Earlier builds stored these releases as ordinary image pages. Give
    // them a studio destination without touching already downloaded files.
    let missing = {
        let mut query = tx.prepare(
            "SELECT DISTINCT sp.id, sp.site_key, sp.page_url, sp.title
             FROM attributes a JOIN page_attributes pa ON pa.attribute_id=a.id
             JOIN source_pages sp ON sp.id=pa.page_id
             LEFT JOIN torrent_cards tc ON tc.page_id=sp.id
             WHERE a.kind='notice' AND a.label=?1 AND tc.page_id IS NULL",
        )?;
        let rows = query
            .query_map([TORRENT_UNAVAILABLE_NOTICE], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let ids = missing.iter().map(|(id, _, _, _)| *id).collect::<Vec<_>>();
    let mut metadata = batch_load_page_attributes(tx, &ids)?;
    for (page_id, site, url, title) in missing {
        register_studio_card(
            tx,
            page_id,
            &site,
            &url,
            &title,
            &metadata.remove(&page_id).unwrap_or_default(),
        )?;
        apply_overrides(tx, page_id)?;
        refresh_page_search_index(tx, page_id)?;
    }
    Ok(())
}

pub(super) fn register_attachment_card(tx: &Transaction<'_>, page_id: i64) -> AppResult<()> {
    // An attachment alone qualifies a page. Keep existing card fields and
    // leave the directory unset for a page with no studio layout yet.
    tx.execute(
        "INSERT INTO torrent_cards(page_id, primary_studio)
         SELECT ?1, COALESCE((
             SELECT a.value FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
             WHERE pa.page_id=?1 AND a.kind='studio' ORDER BY a.id LIMIT 1
         ), '')
         WHERE NOT EXISTS(SELECT 1 FROM torrent_cards WHERE page_id=?1)",
        [page_id],
    )?;
    Ok(())
}

pub(super) fn after_scrape(
    tx: &Transaction<'_>,
    page: &ScrapedItem,
    page_id: i64,
) -> AppResult<()> {
    if page.attributes.iter().any(|a| {
        matches!(a.kind.as_str(), "attachment" | "magnet")
            || (a.kind == "notice" && a.label == TORRENT_UNAVAILABLE_NOTICE)
    }) {
        register_studio_card(
            tx,
            page_id,
            &page.site_key,
            &page.page_url,
            &page.title,
            &page.attributes,
        )?;
    }
    tx.execute(
        "UPDATE torrent_cards SET revision=revision+1 WHERE page_id=?1",
        [page_id],
    )?;
    apply_overrides(tx, page_id)
}

fn register_studio_card(
    tx: &Transaction<'_>,
    page_id: i64,
    site: &str,
    url: &str,
    title: &str,
    attributes: &[MetadataAttribute],
) -> AppResult<()> {
    let value = |kind: &str| {
        attributes
            .iter()
            .find(|a| a.kind == kind && !a.value.trim().is_empty())
            .map(|a| a.value.as_str())
    };
    let studio = value("studio").unwrap_or_default();
    let directory = crate::fs::torrent::torrent_directory_with_year(
        site,
        studio,
        value("content_title").unwrap_or(title),
        url,
        page_id,
        crate::fs::torrent::production_year(attributes),
    );
    tx.execute(
        "INSERT OR IGNORE INTO torrent_cards(page_id,primary_studio,directory) VALUES(?1,?2,?3)",
        params![page_id, studio, directory.to_string_lossy()],
    )?;
    Ok(())
}

fn apply_overrides(tx: &Transaction<'_>, page_id: i64) -> AppResult<()> {
    tx.execute(
        "DELETE FROM page_attributes WHERE page_id=?1 AND attribute_id IN (
        SELECT a.id FROM attributes a JOIN page_attribute_overrides o
        ON o.kind=a.kind AND (o.normalized_value=a.normalized_value OR o.normalized_value='')
        WHERE o.page_id=?1 AND o.removed=1)",
        [page_id],
    )?;
    let mut q = tx.prepare(
        "SELECT kind,value FROM page_attribute_overrides WHERE page_id=?1 AND removed=0",
    )?;
    let additions = q
        .query_map([page_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(q);
    for (kind, value) in additions {
        let existing = tx
            .query_row(
                "SELECT id FROM attributes WHERE kind=?1 AND normalized_value=?2",
                params![kind, value.trim().to_ascii_lowercase()],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let id = match existing {
            Some(id) => id,
            None => upsert_attribute(
                tx,
                &MetadataAttribute {
                    label: kind.clone(),
                    kind,
                    value,
                    source_url: None,
                    is_female: None,
                },
            )?,
        };
        tx.execute(
            "INSERT OR IGNORE INTO page_attributes(page_id,attribute_id) VALUES(?1,?2)",
            params![page_id, id],
        )?;
    }
    tx.execute("DELETE FROM page_attributes WHERE page_id=?1 AND attribute_id IN (SELECT id FROM attributes WHERE kind='primary_studio')", [page_id])?;
    let studio: Option<String> = tx
        .query_row(
            "SELECT primary_studio FROM torrent_cards WHERE page_id=?1",
            [page_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(value) = studio.filter(|s| !s.is_empty()) {
        let id = upsert_attribute(
            tx,
            &MetadataAttribute {
                kind: "primary_studio".into(),
                label: "Primary studio".into(),
                value,
                source_url: None,
                is_female: None,
            },
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO page_attributes(page_id,attribute_id) VALUES(?1,?2)",
            params![page_id, id],
        )?;
    }
    Ok(())
}

fn replace_field(
    tx: &Transaction<'_>,
    page_id: i64,
    kind: &str,
    values: &[String],
) -> AppResult<()> {
    tx.execute(
        "DELETE FROM page_attribute_overrides WHERE page_id=?1 AND kind=?2",
        params![page_id, kind],
    )?;
    // An empty key with removed=1 suppresses the entire scraped field.
    tx.execute(
        "INSERT INTO page_attribute_overrides(page_id,kind,normalized_value,value,removed)
                VALUES(?1,?2,'','',1)",
        params![page_id, kind],
    )?;
    for value in values.iter().filter(|value| !value.trim().is_empty()) {
        tx.execute(
            "INSERT INTO page_attribute_overrides(page_id,kind,normalized_value,value,removed)
                    VALUES(?1,?2,?3,?4,0)",
            params![page_id, kind, value.trim().to_ascii_lowercase(), value],
        )?;
    }
    Ok(())
}

fn read_attachment(row: &rusqlite::Row<'_>, start: usize) -> rusqlite::Result<TorrentAttachment> {
    let contents = row
        .get::<_, Option<String>>(start + 3)?
        .map(|json| {
            serde_json::from_str(&json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    start + 3,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()?
        .unwrap_or_default();
    Ok(TorrentAttachment {
        source_url: row.get(start)?,
        filename: row.get(start + 1)?,
        local_file_path: row.get(start + 2)?,
        contents,
    })
}

fn read_cards(connection: &Connection, ids: &[i64]) -> AppResult<Vec<TorrentCard>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    let mut statement = connection.prepare(&format!("SELECT sp.id,sp.site_key,sp.page_url,sp.title,tc.primary_studio,tc.directory,tc.revision,tc.primary_image_id,tc.folder_name,sp.user_rating,tc.is_downloaded FROM torrent_cards tc JOIN source_pages sp ON sp.id=tc.page_id WHERE tc.page_id IN ({placeholders})"))?;
    let headers = statement
        .query_map(params_from_iter(ids), |r| {
            Ok(TorrentCard {
                page_id: r.get(0)?,
                site_key: r.get(1)?,
                page_url: r.get(2)?,
                title: r.get(3)?,
                primary_studio: r.get(4)?,
                directory: r.get(5)?,
                revision: r.get(6)?,
                primary_image_id: r.get(7)?,
                folder_name: r.get(8)?,
                rating: r.get(9)?,
                is_downloaded: r.get(10)?,
                attributes: vec![],
                images: vec![],
                attachments: vec![],
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut cards = headers
        .into_iter()
        .map(|card| (card.page_id, card))
        .collect::<HashMap<_, _>>();
    for (id, attributes) in batch_load_page_attributes(connection, ids)? {
        if let Some(card) = cards.get_mut(&id) {
            card.attributes = attributes;
        }
    }
    let mut statement = connection.prepare(&format!("SELECT pi.page_id,pi.image_id,i.source_url,pi.local_file_path,pi.thumbnail_path FROM page_images pi JOIN images i ON i.id=pi.image_id WHERE pi.page_id IN ({placeholders}) ORDER BY pi.page_id,pi.sort_order,pi.image_id"))?;
    let rows = statement.query_map(params_from_iter(ids), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            TorrentImage {
                image_id: r.get(1)?,
                source_url: r.get(2)?,
                local_file_path: r.get(3)?,
                thumbnail_path: r.get(4)?,
            },
        ))
    })?;
    for row in rows {
        let (id, image) = row?;
        if let Some(card) = cards.get_mut(&id) {
            card.images.push(image);
        }
    }
    let mut statement = connection.prepare(&format!("SELECT page_id,source_url,filename,local_file_path,torrent_file_names FROM page_attachments WHERE page_id IN ({placeholders}) ORDER BY page_id,filename,source_url"))?;
    let rows = statement.query_map(params_from_iter(ids), |r| {
        Ok((r.get::<_, i64>(0)?, read_attachment(r, 1)?))
    })?;
    for row in rows {
        let (id, attachment) = row?;
        if let Some(card) = cards.get_mut(&id) {
            card.attachments.push(attachment);
        }
    }
    ids.iter()
        .map(|id| {
            cards
                .remove(id)
                .ok_or_else(|| "card changed; reload results".into())
        })
        .collect()
}

fn read_card(connection: &Connection, page_id: i64) -> AppResult<TorrentCard> {
    let mut card = connection.query_row("SELECT sp.id,sp.site_key,sp.page_url,sp.title,tc.primary_studio,tc.directory,tc.revision,tc.primary_image_id,tc.folder_name,sp.user_rating,tc.is_downloaded FROM torrent_cards tc JOIN source_pages sp ON sp.id=tc.page_id WHERE tc.page_id=?1", [page_id], |r| Ok(TorrentCard {
        page_id:r.get(0)?,site_key:r.get(1)?,page_url:r.get(2)?,title:r.get(3)?,primary_studio:r.get(4)?,directory:r.get(5)?,revision:r.get(6)?,primary_image_id:r.get(7)?,folder_name:r.get(8)?,rating:r.get(9)?,is_downloaded:r.get(10)?,attributes:vec![],images:vec![],attachments:vec![]
    }))?;
    card.attributes = batch_load_page_attributes(connection, &[page_id])?
        .remove(&page_id)
        .unwrap_or_default();
    let mut q = connection.prepare("SELECT pi.image_id,i.source_url,pi.local_file_path,pi.thumbnail_path FROM page_images pi JOIN images i ON i.id=pi.image_id WHERE pi.page_id=?1 ORDER BY pi.sort_order,pi.image_id")?;
    card.images = q
        .query_map([page_id], |r| {
            Ok(TorrentImage {
                image_id: r.get(0)?,
                source_url: r.get(1)?,
                local_file_path: r.get(2)?,
                thumbnail_path: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut q = connection.prepare("SELECT source_url,filename,local_file_path,torrent_file_names FROM page_attachments WHERE page_id=?1 ORDER BY filename,source_url")?;
    card.attachments = q
        .query_map([page_id], |r| read_attachment(r, 0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(card)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn searchable_page(db: &Database, id: usize, fields: &[(&str, &str)]) -> i64 {
        let page = ScrapedItem {
            site_key: "example-source".into(),
            page_url: format!("https://example.test/release/{id}"),
            title: format!("Example release {id}"),
            raw_html: String::new(),
            images: vec![],
            attributes: fields
                .iter()
                .chain([("notice", "unavailable")].iter())
                .map(|&(kind, value)| MetadataAttribute {
                    kind: kind.into(),
                    label: if kind == "notice" {
                        TORRENT_UNAVAILABLE_NOTICE
                    } else {
                        kind
                    }
                    .into(),
                    value: value.into(),
                    source_url: None,
                    is_female: None,
                })
                .collect(),
        };
        db.upsert_scraped_item(&page).unwrap().page_id
    }

    #[test]
    fn torrent_rating_sort_and_minimum_apply_before_pagination() {
        use crate::models::RatingOptions;

        let directory = tempfile::tempdir().unwrap();
        let database = Database::new(directory.path().join("library.sqlite3"));
        database.initialize().unwrap();
        let ids: Vec<_> = (1..=42)
            .map(|id| searchable_page(&database, id, &[]))
            .collect();
        database.set_page_rating(ids[0], Some(5)).unwrap();
        database.set_page_rating(ids[41], Some(1)).unwrap();

        let mut query = TorrentQuery {
            rating: RatingOptions {
                sort: RatingSort::Highest,
                minimum: None,
            },
            ..Default::default()
        };
        let first = database.search_torrent_summaries(&query).unwrap();
        assert_eq!(first.total, 42);
        assert_eq!(first.cards.len(), 40);
        assert_eq!(first.cards[0].page_id, ids[0]);
        assert_eq!(first.cards[1].page_id, ids[41]);
        query.offset = 40;
        let second = database.search_torrent_summaries(&query).unwrap();
        assert_eq!(
            second
                .cards
                .iter()
                .map(|card| card.page_id)
                .collect::<Vec<_>>(),
            [ids[2], ids[1]]
        );

        query.offset = 0;
        query.rating.sort = RatingSort::Lowest;
        assert_eq!(
            database.search_torrents(&query).unwrap().cards[0].page_id,
            ids[41]
        );
        query.rating.minimum = Some(2);
        let filtered = database.search_torrent_summaries(&query).unwrap();
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.cards[0].rating, Some(5));
    }

    #[test]
    fn torrent_download_status_survives_rescraping_and_filters_independently_of_files() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::new(directory.path().join("library.sqlite3"));
        database.initialize().unwrap();
        let marked = searchable_page(&database, 1, &[]);
        let with_file = searchable_page(&database, 2, &[]);
        {
            let mut connection = database.writer_connection().unwrap();
            connection
                .execute_batch("ALTER TABLE torrent_cards DROP COLUMN is_downloaded;")
                .unwrap();
            initialize(&mut connection).unwrap();
        }
        assert!(!database.torrent_card(marked).unwrap().is_downloaded);
        assert!(!database.torrent_card(with_file).unwrap().is_downloaded);
        database
            .save_page_attachment(
                with_file,
                "https://example.test/release.torrent",
                "release.torrent",
                "release.torrent",
            )
            .unwrap();
        database.set_torrent_downloaded(marked, true).unwrap();
        assert_eq!(searchable_page(&database, 1, &[]), marked);
        assert!(database.torrent_card(marked).unwrap().is_downloaded);

        let mut query = TorrentQuery {
            not_downloaded_only: true,
            ..Default::default()
        };
        let page = database.search_torrent_summaries(&query).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.cards[0].page_id, with_file);
        assert!(!page.cards[0].is_downloaded);

        query.missing_torrent = true;
        assert_eq!(database.search_torrents(&query).unwrap().total, 0);
        database.set_torrent_downloaded(marked, false).unwrap();
        let page = database.search_torrents(&query).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.cards[0].page_id, marked);
    }

    #[test]
    fn torrent_file_presence_and_manual_download_mark_are_independent() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let path = root.join("library.sqlite3");
        let db = Database::new(&path);
        db.initialize().unwrap();
        let set_file = |page, name: &str| {
            db.save_page_attachment(
                page,
                &format!("https://example.test/{page}/{name}"),
                name,
                name,
            )
            .unwrap();
        };
        let mut cells = Vec::new();
        for (index, (marked, with_file)) in
            [(false, false), (false, true), (true, false), (true, true)]
                .into_iter()
                .enumerate()
        {
            let page = searchable_page(&db, index, &[]);
            if with_file {
                let name = format!("fixture-{index}.torrent");
                fs::write(
                    root.join(&name),
                    b"d4:infod6:lengthi1e4:name11:example.mp412:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee",
                )
                .unwrap();
                set_file(page, &name);
            }
            db.set_torrent_downloaded(page, marked).unwrap();
            cells.push((page, marked, with_file));
        }
        let search = |database: &Database, missing, unmarked| {
            let query = TorrentQuery {
                missing_torrent: missing,
                not_downloaded_only: unmarked,
                ..Default::default()
            };
            let page = database
                .search_torrent_summaries_with_storage(&query, Some(root), None)
                .unwrap();
            let mut ids: Vec<_> = page.cards.iter().map(|card| card.page_id).collect();
            ids.sort_unstable();
            assert_eq!(page.total, ids.len());
            ids
        };
        for (missing, unmarked, expected) in [
            (false, false, 4),
            (true, false, 2),
            (false, true, 2),
            (true, true, 1),
        ] {
            let matching: Vec<_> = cells
                .iter()
                .filter(|(_, marked, with_file)| (!missing || !with_file) && (!unmarked || !marked))
                .map(|(id, _, _)| *id)
                .collect();
            assert_eq!(matching.len(), expected);
            assert_eq!(search(&db, missing, unmarked), matching);
        }

        let empty = searchable_page(&db, 4, &[]);
        let missing = searchable_page(&db, 5, &[]);
        let description = searchable_page(&db, 6, &[]);
        fs::write(root.join("empty.torrent"), b"").unwrap();
        fs::write(root.join("description.txt"), b"fixture description").unwrap();
        set_file(empty, "empty.torrent");
        set_file(missing, "missing.torrent");
        set_file(description, "description.txt");
        assert_eq!(
            search(&db, true, true),
            [cells[0].0, empty, missing, description]
        );

        let marked_with_file = cells[3].0;
        // A reparse updates the page and retains the user-owned mark.
        assert_eq!(
            searchable_page(&db, 3, &[("tag", "New tag")]),
            marked_with_file
        );
        let restarted = Database {
            runtime: Arc::new(DatabaseRuntime::new(path.clone())),
            path,
        };
        assert!(
            restarted
                .torrent_card(marked_with_file)
                .unwrap()
                .is_downloaded
        );
        assert_eq!(
            search(&restarted, true, false),
            [cells[0].0, cells[2].0, empty, missing, description]
        );
    }

    #[test]
    fn missing_torrent_search_caches_checks_and_refreshes_when_an_attachment_is_saved() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let database = Database::new(root.join("library.sqlite3"));
        database.initialize().unwrap();
        let page = searchable_page(&database, 1, &[]);
        let path = "movie.torrent";
        let url = "https://example.test/attachment";
        let query = TorrentQuery {
            missing_torrent: true,
            ..Default::default()
        };
        let search = || {
            database
                .search_torrent_summaries_with_storage(&query, Some(root), None)
                .unwrap()
                .total
        };
        database
            .save_page_attachment(page, url, path, path)
            .unwrap();
        assert_eq!(search(), 1);
        fs::write(root.join(path), b"saved file").unwrap();
        assert_eq!(search(), 1); // The earlier presence check is still fresh.
        database
            .save_page_attachment(page, url, path, path)
            .unwrap();
        assert_eq!(search(), 0);

        fs::remove_file(root.join(path)).unwrap();
        assert_eq!(search(), 0);
        database
            .runtime
            .torrent_presence
            .lock()
            .unwrap()
            .entries
            .get_mut(root)
            .unwrap()
            .get_mut(path)
            .unwrap()
            .0 = Instant::now() - TORRENT_PRESENCE_TTL;
        assert_eq!(search(), 1);
    }

    #[test]
    fn missing_torrent_batch_can_skip_a_whole_page_and_stop_early() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let database = Database::new(root.join("library.sqlite3"));
        database.initialize().unwrap();
        for id in 1..=TORRENT_CANDIDATE_BATCH * 3 {
            searchable_page(&database, id, &[]);
        }
        let mut batches = 0;
        database
            .visit_missing_torrent_batches(TorrentQuery::default(), root, |urls| {
                assert_eq!(urls.len(), TORRENT_CANDIDATE_BATCH);
                batches += 1;
                let first = TORRENT_CANDIDATE_BATCH * (4 - batches);
                assert_eq!(urls[0], format!("https://example.test/release/{first}"));
                Ok(batches == 1)
            })
            .unwrap();
        assert_eq!(batches, 2);
    }

    #[test]
    fn legacy_payload_file_search_indexes_only_files_inside_the_library() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("search.sqlite3"));
        db.initialize().unwrap();
        let base = root.path().join("library");
        fs::create_dir_all(base.join("nested")).unwrap();
        let inside = searchable_page(&db, 1, &[("quality", "WEB-DL"), ("audio_codec", "AAC")]);
        let outside = searchable_page(&db, 2, &[("quality", "WEB-DL"), ("audio_codec", "AAC")]);
        for file in [
            base.join("nested/legacy.torrent"),
            root.path().join("outside.torrent"),
        ] {
            fs::write(file, b"d4:infod6:lengthi1e4:name16:feature-clip.mp4ee").unwrap();
        }
        db.save_page_attachment(
            inside,
            "https://example.test/1",
            "legacy.torrent",
            r"nested\legacy.torrent",
        )
        .unwrap();
        db.save_page_attachment(
            outside,
            "https://example.test/2",
            "outside.torrent",
            "../outside.torrent",
        )
        .unwrap();
        let query = TorrentQuery {
            filename: "CLIP.MP4".into(),
            video: "web-dl aac".into(),
            ..Default::default()
        };
        assert!(db.torrent_card(inside).unwrap().attachments[0]
            .contents
            .is_empty());
        let result = db
            .search_torrent_summaries_with_storage(&query, Some(&base), None)
            .unwrap();
        assert_eq!(result.total, 1);
        assert_eq!(result.cards[0].page_id, inside);
        assert_eq!(
            db.torrent_card(inside).unwrap().attachments[0].contents,
            ["feature-clip.mp4"]
        );
        assert!(db.torrent_card(outside).unwrap().attachments[0]
            .contents
            .is_empty());
        assert_eq!(db.search_torrents(&query).unwrap().total, 1);
    }

    #[test]
    fn torrent_video_terms_match_structured_data_and_older_full_descriptions() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("search.sqlite3"));
        db.initialize().unwrap();
        let modern = searchable_page(
            &db,
            1,
            &[
                ("resolution", "3840×2160"),
                ("video_codec", "H.264/AVC"),
                ("audio_codec", "AAC"),
                ("video_filename", "Proper Cut.mkv"),
            ],
        );
        searchable_page(
            &db,
            2,
            &[("full_description", "Video: 3840x2160 H.264\nAudio: AAC")],
        );
        searchable_page(
            &db,
            3,
            &[
                ("resolution", "3840x2160"),
                ("video_codec", "H.264"),
                ("audio_codec", "FLAC"),
            ],
        );
        let mut query = TorrentQuery {
            video: "3840x2160 H264 aac".into(),
            ..Default::default()
        };
        assert_eq!(db.search_torrents(&query).unwrap().total, 2);
        query.filename = "per cut.MKV".into();
        let result = db.search_torrents(&query).unwrap();
        assert_eq!(result.total, 1);
        assert_eq!(result.cards[0].page_id, modern);
    }

    #[test]
    fn torrent_facet_suggestions_match_effective_studios_tags_and_genres() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("search.sqlite3"));
        db.initialize().unwrap();
        searchable_page(
            &db,
            1,
            &[
                ("studio", "Primary Studio"),
                ("tag", "Drama Camera"),
                ("genre", "Drama"),
            ],
        );
        searchable_page(&db, 2, &[("tag", "Drama Legacy")]);
        let choices = |facet, prefix| db.suggest_torrent_facet(facet, prefix, 8).unwrap();
        assert_eq!(choices(TorrentFacet::Studio, "ARY st"), ["Primary Studio"]);
        assert_eq!(
            choices(TorrentFacet::Tag, "dram"),
            ["Drama Camera", "Drama Legacy"]
        );
        assert_eq!(
            choices(TorrentFacet::Genre, "dram"),
            ["Drama", "Drama Legacy"]
        );
    }

    #[test]
    fn previously_unclassified_releases_can_be_organized_into_their_recorded_studio() {
        use crate::services::torrent_library::TorrentLibrary;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("legacy.sqlite3");
        let base = root.path().join("downloads");
        let db = Database::new(&path);
        db.initialize().unwrap();
        let mut page = ScrapedItem {
            site_key: "example-source".into(),
            page_url: "https://example.test/release/42".into(),
            title: "Legacy release".into(),
            raw_html: String::new(),
            images: vec![ScrapedImage {
                source_url: "https://example.test/image.jpg".into(),
                preview_url: None,
                alt_text: None,
                width: None,
                height: None,
                sort_order: 0,
                local_file_path: None,
            }],
            attributes: [
                ("studio", "Studio", "Archive Studio"),
                ("actor", "Actor", "Example Actor"),
                (
                    "notice",
                    TORRENT_UNAVAILABLE_NOTICE,
                    "The release has no visible download link.",
                ),
            ]
            .into_iter()
            .map(|(kind, label, value)| MetadataAttribute {
                kind: kind.into(),
                label: label.into(),
                value: value.into(),
                source_url: None,
                is_female: None,
            })
            .collect(),
        };
        let persisted = db.upsert_scraped_item(&page).unwrap();
        let mut connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "DELETE FROM torrent_cards WHERE page_id=?1",
                [persisted.page_id],
            )
            .unwrap();
        // Model an unavailable release saved before the discovery migration.
        connection
            .execute(
                "DELETE FROM app_schema_migrations WHERE migration_key=?1",
                [TORRENT_DISCOVERY_MIGRATION],
            )
            .unwrap();
        let legacy = PathBuf::from("example-source/example_actor/legacy/001.jpg");
        std::fs::create_dir_all(base.join(legacy.parent().unwrap())).unwrap();
        std::fs::write(base.join(&legacy), b"legacy image").unwrap();
        db.update_image_file_location(
            persisted.page_id,
            persisted.image_ids_by_url[&page.images[0].source_url],
            &legacy.to_string_lossy(),
        )
        .unwrap();

        page.page_url = "https://example.test/gallery/1".into();
        page.attributes.last_mut().unwrap().label = "Image preview fallback".into();
        page.attributes.last_mut().unwrap().value = "The preview was retained.".into();
        let gallery_id = db.upsert_scraped_item(&page).unwrap().page_id;
        initialize(&mut connection).unwrap();
        initialize(&mut connection).unwrap();
        assert!(!db.is_torrent_page(gallery_id).unwrap());
        let card = db.torrent_card(persisted.page_id).unwrap();
        assert_eq!(card.primary_studio, "Archive Studio");
        assert_eq!(
            card.images[0].local_file_path.as_deref(),
            Some(legacy.to_string_lossy().as_ref())
        );
        assert!(base.join(&legacy).is_file());

        let directory = base.join(card.directory.as_ref().unwrap());
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("description.txt"),
            b"Already in the studio directory",
        )
        .unwrap();
        let library = TorrentLibrary::new(db.clone(), base.clone());
        let plan = library
            .prepare(card.page_id, card.revision, TorrentEdit::from(&card), true)
            .unwrap();
        assert_eq!(plan.to_directory, card.directory);
        assert_eq!(plan.files.len(), 1);
        let saved = library.apply(plan, |_| {}).unwrap();
        let saved_path = base.join(saved.images[0].local_file_path.as_ref().unwrap());
        assert!(saved_path.starts_with(directory.join("images")));
        assert_eq!(std::fs::read(saved_path).unwrap(), b"legacy image");
        assert_eq!(
            std::fs::read(directory.join("description.txt")).unwrap(),
            b"Already in the studio directory"
        );
        assert!(!base.join(legacy).exists());
    }

    #[test]
    fn primary_image_migration_preserves_existing_cards_and_is_repeatable() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("legacy.sqlite3");
        let db = Database::new(&path);
        db.initialize().unwrap();
        let mut connection = Connection::open(&path).unwrap();
        connection.execute_batch("DROP TABLE torrent_cards;
            CREATE TABLE torrent_cards(page_id INTEGER PRIMARY KEY REFERENCES source_pages(id) ON DELETE CASCADE, primary_studio TEXT NOT NULL DEFAULT '', directory TEXT, revision INTEGER NOT NULL DEFAULT 0);
            INSERT INTO source_pages(id,site_key,page_url,title,raw_html) VALUES(7,'example','https://example.test/7','Legacy','');
            INSERT INTO torrent_cards(page_id,primary_studio,directory,revision) VALUES(7,'Selected studio','old/release',9);").unwrap();
        initialize(&mut connection).unwrap();
        initialize(&mut connection).unwrap();
        let card = db.torrent_card(7).unwrap();
        assert_eq!(card.primary_studio, "Selected studio");
        assert_eq!(card.directory.as_deref(), Some("old/release"));
        assert_eq!(card.revision, 9);
        assert_eq!(card.primary_image_id, None);
        assert_eq!(card.folder_name, None);
        assert!(card.primary_image().is_none());
    }

    #[test]
    fn migration_discovers_legacy_attachment_only_pages_without_touching_their_paths() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("legacy.sqlite3");
        let db = Database::new(&path);
        db.initialize().unwrap();
        let mut connection = Connection::open(&path).unwrap();
        connection.execute_batch("DROP TABLE torrent_moves; DROP TABLE page_attribute_overrides; DROP TABLE torrent_cards;
            INSERT INTO source_pages(id,site_key,page_url,title,raw_html) VALUES(7,'example','https://example.test/7','Legacy','');
            INSERT INTO page_attachments(page_id,source_url,filename,local_file_path) VALUES(7,'https://example.test/file','release.torrent','old/location/release.torrent');").unwrap();
        initialize(&mut connection).unwrap();
        initialize(&mut connection).unwrap();
        let card = db.torrent_card(7).unwrap();
        assert!(card.directory.is_none());
        assert!(card.images.is_empty());
        assert_eq!(
            card.attachments[0].local_file_path,
            "old/location/release.torrent"
        );
        assert_eq!(
            db.search_torrents(&TorrentQuery::default()).unwrap().total,
            1
        );
    }
}

impl Database {
    pub(crate) fn suggest_torrent_facet(
        &self,
        facet: TorrentFacet,
        query: &str,
        limit: usize,
    ) -> AppResult<Vec<String>> {
        let connection = self.connect()?;
        connection.create_scalar_function(
            "torrent_fold",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| Ok(fold(ctx.get_raw(0).as_str()?)),
        )?;
        let mut sql = String::from(
            "WITH facets(value) AS (
             SELECT a.value FROM attributes a WHERE a.kind=?1 AND EXISTS(
                 SELECT 1 FROM page_attributes pa JOIN torrent_cards tc ON tc.page_id=pa.page_id
                 WHERE pa.attribute_id=a.id)",
        );
        match facet {
            TorrentFacet::Studio => {
                sql.push_str(" UNION ALL SELECT primary_studio FROM torrent_cards")
            }
            TorrentFacet::Tag => {}
            TorrentFacet::Genre => sql.push_str(
                " UNION ALL SELECT a.value FROM attributes a WHERE a.kind='tag' AND EXISTS(
                    SELECT 1 FROM page_attributes pa JOIN torrent_cards tc ON tc.page_id=pa.page_id
                    WHERE pa.attribute_id=a.id AND NOT EXISTS(
                        SELECT 1 FROM page_attributes pg JOIN attributes g ON g.id=pg.attribute_id
                        WHERE pg.page_id=pa.page_id AND g.kind='genre' AND trim(g.value)<>''))",
            ),
        }
        sql.push_str(
            ") SELECT min(value) FROM facets
             WHERE trim(value)<>'' AND instr(torrent_fold(value),?2)>0
             GROUP BY torrent_fold(value)
             ORDER BY instr(torrent_fold(value),?2)=1 DESC, torrent_fold(value) LIMIT ?3",
        );
        let mut statement = connection.prepare(&sql)?;
        let values = statement
            .query_map(params![facet.kind(), fold(query), limit as i64], |row| {
                row.get(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(values)
    }

    fn index_legacy_torrent_names(
        &self,
        root: &Path,
        site: &str,
        cancellation: Option<&QueryCancellation>,
    ) -> AppResult<()> {
        let Ok(root) = root.canonicalize() else {
            return Ok(());
        };
        let connection = self.connect()?;
        let guard = cancellation
            .map(|token| token.register(&connection))
            .transpose()?;
        let paths = {
            let mut statement = connection.prepare(
                "SELECT f.page_id, f.source_url, f.local_file_path
                 FROM page_attachments f JOIN source_pages sp ON sp.id=f.page_id
                 WHERE f.torrent_file_names IS NULL AND lower(substr(f.filename,-8))='.torrent'
                   AND (?1='' OR sp.site_key=?1)",
            )?;
            let paths = statement
                .query_map([site], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            paths
        };
        drop(guard);
        drop(connection);
        let mut indexed = Vec::new();
        for (id, source, path) in paths {
            if cancellation.is_some_and(QueryCancellation::is_cancelled) {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
                    None,
                )
                .into());
            }
            if let Some(names) = read_torrent_names(&root, &path) {
                indexed.push((id, source, path, serde_json::to_string(&names)?));
            }
        }
        if !indexed.is_empty() {
            let mut writer = self.writer_connection()?;
            let tx = writer.transaction()?;
            {
                let mut update = tx.prepare(
                    "UPDATE page_attachments SET torrent_file_names=?4
                     WHERE page_id=?1 AND source_url=?2 AND local_file_path=?3
                       AND torrent_file_names IS NULL",
                )?;
                for (id, source, path, names) in indexed {
                    update.execute(params![id, source, path, names])?;
                }
            }
            tx.commit()?;
        }
        Ok(())
    }

    pub(crate) fn is_torrent_page(&self, page_id: i64) -> AppResult<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM torrent_cards WHERE page_id=?1)",
            [page_id],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn archive_path_is_shared(&self, page_id: i64, path: &str) -> AppResult<bool> {
        Ok(self.connect()?.query_row("SELECT EXISTS(SELECT 1 FROM page_images WHERE page_id<>?1 AND replace(local_file_path,char(92),'/')=?2 UNION ALL SELECT 1 FROM page_attachments WHERE page_id<>?1 AND replace(local_file_path,char(92),'/')=?2)", params![page_id,path.replace('\\',"/")], |r| r.get(0))?)
    }

    pub fn torrent_card(&self, page_id: i64) -> AppResult<TorrentCard> {
        let connection = self.connect()?;
        read_card(&connection, page_id)
    }

    pub(crate) fn set_torrent_downloaded(&self, page_id: i64, downloaded: bool) -> AppResult<()> {
        self.initialize()?;
        let changed = self.writer_connection()?.execute(
            "UPDATE torrent_cards SET is_downloaded = ?2 WHERE page_id = ?1",
            params![page_id, downloaded],
        )?;
        if changed == 0 {
            return Err(LibraryError::TorrentNotFound.into());
        }
        Ok(())
    }

    pub fn torrent_card_cancellable(
        &self,
        page_id: i64,
        cancellation: &QueryCancellation,
    ) -> AppResult<TorrentCard> {
        let connection = self.connect()?;
        let _guard = cancellation.register(&connection)?;
        read_card(&connection, page_id)
    }

    pub fn search_torrents(&self, query: &TorrentQuery) -> AppResult<TorrentPage> {
        self.read_torrent_page(query, None, None, |connection, ids, total| {
            Ok(TorrentPage {
                cards: read_cards(connection, &ids)?,
                total,
            })
        })
    }

    pub fn search_torrent_summaries(&self, query: &TorrentQuery) -> AppResult<TorrentSummaryPage> {
        self.search_torrent_summaries_with_storage(query, None, None)
    }

    pub fn search_torrent_summaries_cancellable(
        &self,
        query: &TorrentQuery,
        cancellation: &QueryCancellation,
    ) -> AppResult<TorrentSummaryPage> {
        self.search_torrent_summaries_with_storage(query, None, Some(cancellation))
    }

    pub(crate) fn search_torrent_summaries_with_storage(
        &self,
        query: &TorrentQuery,
        root: Option<&Path>,
        cancellation: Option<&QueryCancellation>,
    ) -> AppResult<TorrentSummaryPage> {
        self.read_torrent_page(query, root, cancellation, search::read_summaries)
    }

    fn read_torrent_page<T>(
        &self,
        query: &TorrentQuery,
        root: Option<&Path>,
        cancellation: Option<&QueryCancellation>,
        read: impl FnOnce(&Connection, Vec<i64>, usize) -> AppResult<T>,
    ) -> AppResult<T> {
        self.with_torrent_search(query, root, cancellation, |connection, sql, values| {
            let selection = TorrentSelection::new(query, sql)?;
            // IDs, exact total and hydrated fields describe the same committed view.
            let snapshot = connection.transaction()?;
            let (ids, total) = selection.execute(&snapshot, values, cancellation)?;
            check_search_cancellation(cancellation)?;
            let result = read(&snapshot, ids, total)?;
            check_search_cancellation(cancellation)?;
            snapshot.commit()?;
            Ok(result)
        })
    }

    pub(crate) fn visit_missing_torrent_batches(
        &self,
        mut query: TorrentQuery,
        root: &Path,
        mut submit: impl FnMut(&[String]) -> AppResult<bool>,
    ) -> AppResult<()> {
        if !root.is_dir() {
            return Err("Library storage unavailable.".into());
        }
        // Check the disk only for a bounded, ordered page of candidates at a time.
        query.missing_torrent = false;
        self.with_torrent_search(&query, Some(root), None, |connection, sql, values| {
            let mut cursor: Option<(String, i64)> = None;
            loop {
                let mut arguments = values.to_vec();
                let boundary = if let Some((date, id)) = &cursor {
                    arguments.extend([date.clone(), id.to_string()]);
                    " AND (sp.scraped_at, sp.id) < (?, CAST(? AS INTEGER))"
                } else {
                    ""
                };
                let mut statement = connection.prepare_cached(&format!(
                    "SELECT sp.scraped_at, sp.id, sp.page_url,
                        (SELECT json_group_array(f.local_file_path) FROM page_attachments f
                         WHERE f.page_id=sp.id AND {SAVED_TORRENT})
                     {sql}{boundary} ORDER BY sp.scraped_at DESC, sp.id DESC
                     LIMIT {TORRENT_CANDIDATE_BATCH}"
                ))?;
                let rows = statement
                    .query_map(params_from_iter(&arguments), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let Some((date, id, ..)) = rows.last() else {
                    break;
                };
                cursor = Some((date.clone(), *id));
                let finished = rows.len() < TORRENT_CANDIDATE_BATCH;
                let mut missing = Vec::new();
                for (_, _, url, paths) in rows {
                    let paths: Vec<String> = serde_json::from_str(&paths)?;
                    if !paths
                        .iter()
                        .any(|path| crate::fs::torrent::local_torrent_file_exists(root, path))
                    {
                        missing.push(url);
                    }
                }
                if (!missing.is_empty() && !submit(&missing)?) || finished {
                    break;
                }
            }
            Ok(())
        })
    }

    pub(super) fn invalidate_torrent_presence(&self, path: &str) {
        let path = path.replace('\\', "/");
        let mut cache = self.runtime.torrent_presence.lock().unwrap();
        cache.generation = cache.generation.wrapping_add(1);
        for files in cache.entries.values_mut() {
            files.remove(&path);
        }
    }

    fn with_torrent_search<T>(
        &self,
        query: &TorrentQuery,
        root: Option<&Path>,
        cancellation: Option<&QueryCancellation>,
        select: impl FnOnce(&mut Connection, &str, &[String]) -> AppResult<T>,
    ) -> AppResult<T> {
        self.with_torrent_filter(query, root, cancellation, true, select)
    }

    pub(super) fn with_applied_torrent_filters<T>(
        &self,
        query: &TorrentQuery,
        root: Option<&Path>,
        select: impl FnOnce(&mut Connection, &str, &[String]) -> AppResult<T>,
    ) -> AppResult<T> {
        self.with_torrent_filter(query, root, None, false, select)
    }

    fn with_torrent_filter<T>(
        &self,
        query: &TorrentQuery,
        root: Option<&Path>,
        cancellation: Option<&QueryCancellation>,
        persist_filename_index: bool,
        select: impl FnOnce(&mut Connection, &str, &[String]) -> AppResult<T>,
    ) -> AppResult<T> {
        let year_bounds = torrent_year_bounds(&query.year).map_err(LibraryError::InvalidYear)?;
        let filename = fold(&query.filename);
        let legacy_root = root.filter(|_| !filename.is_empty());
        if let Some(root) = legacy_root.filter(|_| persist_filename_index) {
            self.index_legacy_torrent_names(root, query.site_key.trim(), cancellation)?;
        }
        let mut connection = self.connect()?;
        let _guard = cancellation
            .map(|token| token.register(&connection))
            .transpose()?;
        let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
        connection.create_scalar_function("torrent_fold", 1, flags, |ctx| {
            Ok(fold(ctx.get_raw(0).as_str()?))
        })?;
        let mut sql = String::from(
            " FROM torrent_cards tc JOIN source_pages sp ON sp.id=tc.page_id WHERE 1=1",
        );
        let mut values = Vec::<String>::new();
        super::append_minimum_rating(&mut sql, &mut values, "sp", query.rating.minimum);
        if query.not_downloaded_only {
            sql.push_str(" AND tc.is_downloaded = 0");
        }
        let text = query.text.trim();
        if !text.is_empty() {
            let metadata_match = if uses_shared_text_matches(query) {
                "sp.id IN (
                    SELECT pa.page_id FROM attributes a
                    CROSS JOIN page_attributes pa INDEXED BY idx_page_attributes_attribute_id
                        ON pa.attribute_id = a.id
                    WHERE instr(a.normalized_value, lower(?)) > 0
                )"
            } else {
                "EXISTS (
                    SELECT 1 FROM page_attributes pa JOIN attributes a ON a.id = pa.attribute_id
                    WHERE pa.page_id = sp.id AND instr(a.normalized_value, lower(?)) > 0
                )"
            };
            sql.push_str(&format!(
                " AND (instr(lower(sp.title), lower(?)) > 0 OR {metadata_match})"
            ));
            values.extend([text.into(), text.into()]);
        }
        let title = query.title.trim();
        if !title.is_empty() {
            sql.push_str(
                " AND (instr(torrent_fold(sp.title),?)>0 OR EXISTS(
                    SELECT 1 FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
                    WHERE pa.page_id=sp.id AND a.kind='content_title'
                      AND instr(torrent_fold(a.value),?)>0))",
            );
            let title = title.to_lowercase();
            values.extend([title.clone(), title]);
        }
        if !filename.is_empty() {
            // Applied-filter snapshots write only the job journal. Resolve uncached
            // legacy filenames on demand with the same bounded torrent-file reader.
            let file_names = if let Some(root) = legacy_root
                .filter(|_| !persist_filename_index)
                .and_then(|root| root.canonicalize().ok())
            {
                connection.create_scalar_function(
                    "legacy_torrent_names",
                    1,
                    FunctionFlags::SQLITE_UTF8,
                    move |ctx| {
                        let names = read_torrent_names(&root, ctx.get_raw(0).as_str()?);
                        names
                            .map(|names| serde_json::to_string(&names))
                            .transpose()
                            .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))
                    },
                )?;
                "COALESCE(f.torrent_file_names,CASE WHEN lower(substr(f.filename,-8))='.torrent'
                    THEN legacy_torrent_names(f.local_file_path) END)"
            } else {
                "f.torrent_file_names"
            };
            sql.push_str(&format!(
                " AND (EXISTS(SELECT 1 FROM page_attachments f WHERE f.page_id=sp.id
                    AND (instr(torrent_fold(f.filename),?)>0 OR EXISTS(
                      SELECT 1 FROM json_each({file_names}) n
                      WHERE instr(torrent_fold(n.value),?)>0)))
                    OR EXISTS(SELECT 1 FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
                      WHERE pa.page_id=sp.id AND a.kind='video_filename' AND instr(torrent_fold(a.value),?)>0))",
            ));
            values.extend([filename.clone(), filename.clone(), filename]);
        }
        let mut video_terms = query
            .video
            .split_whitespace()
            .map(fold_video)
            .filter(|term| !term.is_empty())
            .peekable();
        if video_terms.peek().is_some() {
            connection.create_scalar_function("torrent_video_fold", 1, flags, |ctx| {
                Ok(fold_video(ctx.get_raw(0).as_str()?))
            })?;
            let kinds = TORRENT_VIDEO_FIELDS
                .map(|(kind, _)| format!("'{kind}'"))
                .join(",");
            for term in video_terms {
                sql.push_str(&format!(
                    " AND EXISTS(SELECT 1 FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
                      WHERE pa.page_id=sp.id AND a.kind IN ({kinds}, 'full_description')
                        AND instr(torrent_video_fold(a.value),?)>0)"
                ));
                values.push(term);
            }
        }
        if !query.site_key.trim().is_empty() {
            sql.push_str(" AND sp.site_key=?");
            values.push(query.site_key.trim().into());
        }
        if !query.studio.trim().is_empty() {
            sql.push_str(" AND (lower(tc.primary_studio)=lower(?) OR EXISTS(SELECT 1 FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id WHERE pa.page_id=sp.id AND a.kind='studio' AND a.normalized_value=lower(?)))");
            values.extend([query.studio.trim().into(), query.studio.trim().into()]);
        }
        super::creators::append_filter(
            self,
            &mut sql,
            &mut values,
            "sp.id",
            None,
            &query.creators,
        )?;
        for actor in query
            .actors
            .iter()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
        {
            sql.push_str(
                " AND sp.id IN (
                    SELECT pa.page_id FROM attributes a
                    CROSS JOIN page_attributes pa INDEXED BY idx_page_attributes_attribute_id
                        ON pa.attribute_id = a.id
                    WHERE a.kind = 'actor' AND instr(torrent_fold(a.value), ?) > 0
                )",
            );
            values.push(actor.to_lowercase());
        }
        for (kind, entries) in [("tag", &query.tags), ("category", &query.categories)] {
            for entry in entries.iter().filter(|s| !s.trim().is_empty()) {
                sql.push_str(" AND EXISTS(SELECT 1 FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id WHERE pa.page_id=sp.id AND a.kind=? AND torrent_fold(a.value)=?)");
                values.extend([kind.into(), entry.trim().to_lowercase()]);
            }
        }
        for genre in query
            .genres
            .iter()
            .map(|genre| genre.trim())
            .filter(|genre| !genre.is_empty())
        {
            // Older parsers stored genres as tags. Prefer explicit genres whenever present.
            sql.push_str(
                " AND EXISTS(SELECT 1 FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
                    WHERE pa.page_id=sp.id AND torrent_fold(a.value)=? AND (
                        a.kind='genre' OR (a.kind='tag' AND NOT EXISTS(
                            SELECT 1 FROM page_attributes pg JOIN attributes g ON g.id=pg.attribute_id
                            WHERE pg.page_id=sp.id AND g.kind='genre' AND trim(g.value)<>''
                        ))
                    ))",
            );
            values.push(genre.to_lowercase());
        }
        if let Some((from, to)) = year_bounds {
            connection.create_scalar_function("torrent_year", 1, flags, |ctx| {
                Ok(valid_year(ctx.get_raw(0).as_str()?).map(str::to_owned))
            })?;
            let kinds = RELEASE_DATE_KINDS.map(|kind| format!("'{kind}'")).join(",");
            let priority = RELEASE_DATE_KINDS
                .iter()
                .enumerate()
                .map(|(index, kind)| format!(" WHEN '{kind}' THEN {index}"))
                .collect::<String>();
            sql.push_str(&format!(
                " AND (SELECT torrent_year(a.value) AS release_year
                    FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
                    WHERE pa.page_id=sp.id AND a.kind IN ({kinds}) AND release_year IS NOT NULL
                    ORDER BY CASE a.kind{priority} END, a.id LIMIT 1) BETWEEN ? AND ?"
            ));
            values.extend([from.into(), to.into()]);
        }
        if query.missing_torrent {
            sql.push_str(&format!(
                " AND NOT EXISTS(SELECT 1 FROM page_attachments f WHERE f.page_id=sp.id AND {SAVED_TORRENT}"
            ));
            if let Some(root) = root {
                if !root.is_dir() {
                    return Err(LibraryError::StorageUnavailable.into());
                }
                let root = root.to_path_buf();
                let checked = std::cell::RefCell::new(HashMap::<String, bool>::new());
                let cache = Arc::clone(&self.runtime.torrent_presence);
                connection.create_scalar_function(
                    "torrent_exists",
                    1,
                    FunctionFlags::SQLITE_UTF8,
                    move |ctx| {
                        let path = ctx.get_raw(0).as_str()?;
                        let mut checked = checked.borrow_mut();
                        Ok(*checked
                            .entry(path.to_owned())
                            .or_insert_with(|| TorrentPresence::exists(&cache, &root, path)))
                    },
                )?;
                sql.push_str(" AND torrent_exists(f.local_file_path)");
            }
            sql.push(')');
        }
        select(&mut connection, &sql, &values)
    }

    pub(crate) fn update_torrent_primary_image(
        &self,
        page_id: i64,
        revision: i64,
        image_id: Option<i64>,
    ) -> AppResult<()> {
        let connection = self.writer_connection()?;
        let updated = connection.execute(
            "UPDATE torrent_cards SET primary_image_id = ?3, revision = revision + 1
             WHERE page_id = ?1 AND revision = ?2
             AND NOT EXISTS (SELECT 1 FROM torrent_moves WHERE page_id = ?1)
             AND (?3 IS NULL OR EXISTS (
                 SELECT 1 FROM page_images WHERE page_id = ?1 AND image_id = ?3
             ))",
            params![page_id, revision, image_id],
        )?;
        if updated != 1 {
            return Err(
                "The card or its images changed. Reopen the card before choosing its main image."
                    .into(),
            );
        }
        Ok(())
    }

    pub(crate) fn torrent_directory(&self, page_id: i64) -> AppResult<Option<PathBuf>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT directory FROM torrent_cards WHERE page_id=?1",
                [page_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .map(PathBuf::from))
    }
    pub(crate) fn attachment_path(
        &self,
        page_id: i64,
        source_url: &str,
    ) -> AppResult<Option<PathBuf>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT local_file_path FROM page_attachments WHERE page_id=?1 AND source_url=?2",
                params![page_id, source_url],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(PathBuf::from))
    }
    pub(crate) fn torrent_journals(&self) -> AppResult<Vec<(i64, String, bool)>> {
        let connection = self.connect()?;
        let mut q = connection
            .prepare("SELECT page_id,payload,committed FROM torrent_moves ORDER BY page_id")?;
        let result = q
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(result)
    }
    pub(crate) fn begin_torrent_move(
        &self,
        page_id: i64,
        revision: i64,
        payload: &str,
    ) -> AppResult<()> {
        let mut connection = self.writer_connection()?;
        let tx = connection.transaction()?;
        let current: i64 = tx.query_row(
            "SELECT revision FROM torrent_cards WHERE page_id=?1",
            [page_id],
            |r| r.get(0),
        )?;
        if current != revision {
            return Err("card changed; reopen the editor and confirm the updated plan".into());
        }
        tx.execute(
            "INSERT INTO torrent_moves(page_id,payload) VALUES(?1,?2)",
            params![page_id, payload],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn finish_torrent_move(
        &self,
        page_id: i64,
        directory: Option<&str>,
        edit: &TorrentEdit,
        image_paths: &[(i64, String)],
        attachment_paths: &[(String, String)],
    ) -> AppResult<()> {
        let mut connection = self.writer_connection()?;
        let tx = connection.transaction()?;
        let card = read_card(&tx, page_id)?;
        if edit
            .primary_image_id
            .is_some_and(|id| !card.images.iter().any(|image| image.image_id == id))
        {
            return Err("primary image must belong to this torrent card".into());
        }
        for (kind, new) in [
            ("studio", &edit.studios),
            ("tag", &edit.tags),
            ("category", &edit.categories),
        ]
        .into_iter()
        .chain(edit.actors.iter().map(|actors| ("actor", actors)))
        {
            let old = card.values(kind);
            let normalize = |s: &str| s.trim().to_ascii_lowercase();
            for value in old.iter().filter(|v| {
                !normalize(v).is_empty() && !new.iter().any(|n| normalize(n) == normalize(v))
            }) {
                tx.execute("INSERT INTO page_attribute_overrides(page_id,kind,normalized_value,value,removed) VALUES(?1,?2,?3,?4,1) ON CONFLICT(page_id,kind,normalized_value) DO UPDATE SET removed=1,value=excluded.value", params![page_id,kind,normalize(value),value])?;
            }
            for value in new.iter().filter(|v| {
                !old.iter().any(|o| {
                    if kind == "actor" {
                        o == *v
                    } else {
                        normalize(o) == normalize(v)
                    }
                })
            }) {
                tx.execute("INSERT INTO page_attribute_overrides(page_id,kind,normalized_value,value,removed) VALUES(?1,?2,?3,?4,0) ON CONFLICT(page_id,kind,normalized_value) DO UPDATE SET removed=0,value=excluded.value", params![page_id,kind,normalize(value),value])?;
            }
        }
        if let Some(directors) = edit
            .directors
            .as_ref()
            .filter(|values| **values != card.values("director"))
        {
            replace_field(&tx, page_id, "director", directors)?;
        }
        for (kind, value) in [
            ("description", &edit.description),
            ("full_description", &edit.full_description),
        ] {
            if let Some(value) = value
                .as_ref()
                .filter(|value| value.as_str() != card.value(kind))
            {
                replace_field(&tx, page_id, kind, std::slice::from_ref(value))?;
            }
        }
        for (&field, value) in &edit.details {
            if field.value(&card) == value {
                continue;
            }
            let values = std::slice::from_ref(value);
            if field == TorrentField::Release {
                let active_kind = if value.len() == 4 { "year" } else { "date" };
                for kind in crate::fs::torrent::RELEASE_DATE_KINDS {
                    replace_field(
                        &tx,
                        page_id,
                        kind,
                        if kind == active_kind { values } else { &[] },
                    )?;
                }
            } else {
                replace_field(&tx, page_id, field.kind(), values)?;
            }
        }
        tx.execute("UPDATE torrent_cards SET primary_studio=?2,directory=?3,primary_image_id=?4,folder_name=?5,revision=revision+1 WHERE page_id=?1", params![page_id,edit.primary_studio,directory,edit.primary_image_id,edit.folder_name])?;
        apply_overrides(&tx, page_id)?;
        for (id, path) in image_paths {
            tx.execute("UPDATE page_images SET local_file_path=?3,updated_at=CURRENT_TIMESTAMP WHERE page_id=?1 AND image_id=?2", params![page_id,id,path])?;
        }
        for (source, path) in attachment_paths {
            tx.execute(
                "UPDATE page_attachments SET local_file_path=?3 WHERE page_id=?1 AND source_url=?2",
                params![page_id, source, path],
            )?;
        }
        refresh_page_search_index(&tx, page_id)?;
        tx.execute(
            "UPDATE torrent_moves SET committed=1 WHERE page_id=?1",
            [page_id],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn clear_torrent_journal(&self, page_id: i64) -> AppResult<()> {
        self.writer_connection()?
            .execute("DELETE FROM torrent_moves WHERE page_id=?1", [page_id])?;
        Ok(())
    }
}
