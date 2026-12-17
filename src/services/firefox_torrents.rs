//! Local Firefox requests and import receipts. The browser owns its session.
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::app::AppConfig;
use crate::db::{Database, FileDownloadStore};
use crate::fs::StructuredDirectoryStrategy;
use crate::models::PageKind;
use crate::scraper::ScraperRegistry;
use crate::services::torrent_library::{checked_path, TorrentLibrary};
use crate::services::ContentDownloadService;
use crate::ui::ConsoleUi;
use crate::AppResult;

pub const EXTENSION_ID: &str = "firefox-bridge@archivesift";
const CONFIG_FILE: &str = "firefox-native-config.json";
const REQUEST_LIFETIME: i64 = 60 * 60;
const MAX_CONFIG: usize = 64 * 1024;
const MAX_HTML: usize = 4 * 1024 * 1024;
const MAX_FRAME: usize = 8 * 1024 * 1024;
const DOWNLOAD_FILENAME: &str = "download.torrent";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    archive_root: PathBuf,
    downloads_root: PathBuf,
    routes: Vec<Route>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    origin: String,
    topic_path: String,
    download_path: String,
    topic_parameter: String,
    #[serde(default)]
    page_selector: Option<String>,
}

#[derive(Debug, Serialize)]
struct Request {
    id: String,
    topic: String,
    attachment: String,
    topic_parameter: String,
    expires_at: i64,
    torrent_saved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_selector: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Incoming {
    Offer {
        topic: String,
        #[serde(default)]
        capture_page: bool,
    },
    Complete {
        id: String,
        attachment: String,
        filename: PathBuf,
    },
    Page {
        id: String,
        html: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Outgoing {
    Job { job: Request },
    Imported { page_id: i64 },
    PageImported { images: usize, incomplete: bool },
    Error { message: &'static str },
}

struct Bridge {
    settings: Settings,
    connection: Connection,
}

impl Route {
    fn urls(&self, source: &Url) -> Option<(Url, Url)> {
        let origin = Url::parse(&self.origin).ok()?;
        if origin.path() != "/"
            || !ordinary_https(&origin)
            || origin.query().is_some()
            || !ordinary_https(source)
            || source.origin() != origin.origin()
            || source.path() != self.topic_path
            || !self.download_path.starts_with('/')
            || self.download_path.starts_with("//")
            || self.download_path.contains(['\\', '?', '#'])
            || !valid_identifier(&self.topic_parameter)
            || self
                .page_selector
                .as_ref()
                .is_some_and(|selector| selector.trim().is_empty() || selector.len() > 512)
        {
            return None;
        }
        let mut values = source
            .query_pairs()
            .filter_map(|(key, value)| (key == self.topic_parameter).then_some(value));
        let identifier = values.next().filter(|value| valid_identifier(value))?;
        if values.next().is_some() {
            return None;
        }
        let mut attachment = origin.join(&self.download_path).ok()?;
        if attachment.origin() != source.origin() || attachment.path() != self.download_path {
            return None;
        }
        attachment
            .query_pairs_mut()
            .append_pair(&self.topic_parameter, &identifier);
        let mut topic = source.clone();
        topic.set_query(None);
        topic
            .query_pairs_mut()
            .append_pair(&self.topic_parameter, &identifier);
        Some((topic, attachment))
    }
}

fn ordinary_https(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn now() -> AppResult<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64)
}

impl Settings {
    fn load(file: &Path) -> AppResult<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(file)
            .map_err(|_| "Register the Firefox bridge for this profile first.")?
            .take((MAX_CONFIG + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_CONFIG {
            return Err("Firefox bridge configuration exceeds its size limit.".into());
        }
        let settings: Self = serde_json::from_slice(&bytes)?;
        if !settings.archive_root.is_absolute()
            || !settings.downloads_root.is_absolute()
            || settings.routes.is_empty()
        {
            return Err("Configure absolute ArchiveSift and Firefox download folders and at least one route.".into());
        }
        Ok(settings)
    }

    fn route(&self, source: &str) -> AppResult<(Url, Url, &Route)> {
        if source.len() > 4096 {
            return Err("Firefox source URL exceeds its size limit.".into());
        }
        let mut source = Url::parse(source)?;
        source.set_fragment(None);
        self.routes
            .iter()
            .find_map(|route| {
                let (topic, attachment) = route.urls(&source)?;
                Some((topic, attachment, route))
            })
            .ok_or_else(|| "This source has no matching Firefox download route.".into())
    }

    fn archive_config(&self) -> AppResult<(PathBuf, PathBuf)> {
        let app = self.load_app_config()?;
        if !app.has_download_folder() {
            return Err("Set the ArchiveSift library download folder first.".into());
        }
        Ok((
            self.archive_root.join(&app.database_path),
            self.archive_root.join(app.effective_download_dir()),
        ))
    }

    fn load_app_config(&self) -> AppResult<AppConfig> {
        AppConfig::load_from(&self.archive_root.join(AppConfig::config_path()))
    }

    fn checked_download(&self, id: &str, filename: &Path) -> AppResult<PathBuf> {
        if id.len() != 32
            || !id.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !filename.is_absolute()
        {
            return Err("Invalid Firefox download receipt.".into());
        }
        let root = self.downloads_root.canonicalize()?;
        // The add-on always asks Firefox for this exact job-owned filename.
        let relative = format!("ArchiveSift/{id}/{DOWNLOAD_FILENAME}");
        let expected = checked_path(&root, &relative)?;
        if filename.canonicalize()? != expected || !expected.is_file() {
            return Err(
                "Firefox saved the file outside its configured ArchiveSift download folder.".into(),
            );
        }
        Ok(expected)
    }
}

impl Bridge {
    fn open(settings: Settings) -> AppResult<Self> {
        let data = settings.archive_root.join("data");
        std::fs::create_dir_all(&data)?;
        let connection = Connection::open(data.join("firefox-downloads.sqlite3"))?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS requests (
                id TEXT PRIMARY KEY, topic TEXT NOT NULL UNIQUE, expires INTEGER NOT NULL,
                database_path TEXT NOT NULL, library_path TEXT NOT NULL, page_id INTEGER
            );",
        )?;
        Ok(Self {
            settings,
            connection,
        })
    }

    fn enqueue(
        &mut self,
        topic: &str,
        registry: &ScraperRegistry,
        capture_page: bool,
    ) -> AppResult<Outgoing> {
        let (topic, attachment, route) = self.settings.route(topic)?;
        if registry.classify_url(topic.as_str()) != PageKind::Content {
            return Err("Enable the ArchiveSift extension for this source first.".into());
        }
        let (database, library) = self.settings.archive_config()?;
        let saved_page_id = if capture_page {
            let catalog = Database::new(&database);
            catalog.initialize()?;
            match catalog.saved_page_location(topic.as_str())? {
                Some((id, true, _))
                    if catalog.torrent_card(id)?.has_downloaded_torrent(&library) =>
                {
                    Some(id)
                }
                _ => None,
            }
        } else {
            None
        };
        let timestamp = now()?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM requests WHERE expires <= ?1", [timestamp])?;
        tx.execute(
            "INSERT INTO requests (id, topic, expires, database_path, library_path, page_id)
             VALUES (lower(hex(randomblob(16))), ?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (topic) DO NOTHING",
            params![
                topic.as_str(),
                timestamp + REQUEST_LIFETIME,
                database.to_string_lossy(),
                library.to_string_lossy(),
                saved_page_id
            ],
        )?;
        let (id, expires_at, page_id): (String, i64, Option<i64>) = tx.query_row(
            "SELECT id, expires, page_id FROM requests WHERE topic = ?1",
            [topic.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if capture_page && saved_page_id != page_id {
            tx.execute(
                "UPDATE requests SET page_id = ?2 WHERE id = ?1",
                params![id, saved_page_id],
            )?;
        }
        tx.commit()?;
        if let (false, Some(page_id)) = (capture_page, page_id) {
            return Ok(Outgoing::Imported { page_id });
        }
        Ok(Outgoing::Job {
            job: Request {
                id,
                topic: topic.into(),
                attachment: attachment.into(),
                topic_parameter: route.topic_parameter.clone(),
                expires_at,
                torrent_saved: saved_page_id.is_some(),
                page_selector: route.page_selector.clone(),
            },
        })
    }

    fn finish(
        &mut self,
        id: &str,
        attachment: &str,
        filename: &Path,
        registry: &ScraperRegistry,
    ) -> AppResult<i64> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (topic, database, library, completed): (String, String, String, Option<i64>) = tx
            .query_row(
                "SELECT topic, database_path, library_path, page_id FROM requests
                 WHERE id = ?1 AND expires > ?2",
                params![id, now()?],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .ok_or("Firefox download request is unknown or has expired.")?;
        let (_, expected, _) = self.settings.route(&topic)?;
        if attachment != expected.as_str() {
            return Err("Firefox download URL does not match the queued topic.".into());
        }
        if let Some(page_id) = completed {
            return Ok(page_id);
        }
        let current = self.settings.archive_config()?;
        if current != (PathBuf::from(&database), PathBuf::from(&library)) {
            return Err("ArchiveSift storage changed after the browser request was queued.".into());
        }
        let path = self.settings.checked_download(id, filename)?;
        let page_id = TorrentLibrary::new(Database::new(database), library)
            .import_torrent(registry, &topic, &path)?;
        tx.execute(
            "UPDATE requests SET page_id = ?2 WHERE id = ?1",
            params![id, page_id],
        )?;
        tx.commit()?;
        Ok(page_id)
    }

    fn import_page(&self, id: &str, html: &str, registry: &ScraperRegistry) -> AppResult<Outgoing> {
        if html.trim().is_empty() || html.len() > MAX_HTML {
            return Err("Invalid browser page size.".into());
        }
        let (topic, database, library, page_id): (String, String, String, i64) = self
            .connection
            .query_row(
                "SELECT topic, database_path, library_path, page_id FROM requests
                 WHERE id = ?1 AND expires > ?2 AND page_id IS NOT NULL",
                params![id, now()?],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .ok_or("An imported torrent is required for this browser page.")?;
        self.settings.route(&topic)?;
        let (current_database, base_dir) = self.settings.archive_config()?;
        if current_database != Path::new(&database) || base_dir != Path::new(&library) {
            return Err("ArchiveSift storage changed after the browser request was queued.".into());
        }
        let config = self.settings.load_app_config()?;
        let database = Database::new(current_database);
        let card = database.torrent_card(page_id)?;
        if card.page_url != topic || !card.has_downloaded_torrent(&base_dir) {
            return Err("The saved torrent does not match this browser page.".into());
        }
        let service = ContentDownloadService::new(
            registry.clone(),
            database.clone(),
            FileDownloadStore::new(),
            ConsoleUi::new(),
            StructuredDirectoryStrategy,
            base_dir.clone(),
            self.settings.archive_root.join(config.thumb_dir()),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(service.import_browser_page(&config, &topic, html));
        let card = database.torrent_card(page_id)?;
        let images = card
            .images
            .iter()
            .filter(|image| {
                image
                    .local_file_path
                    .as_ref()
                    .is_some_and(|path| base_dir.join(path).is_file())
            })
            .count();
        if images == 0 {
            result?;
            return Ok(Outgoing::PageImported {
                images,
                incomplete: false,
            });
        }
        Ok(Outgoing::PageImported {
            images,
            incomplete: result.is_err(),
        })
    }
}

fn read_message(input: &mut impl Read) -> AppResult<Option<Incoming>> {
    let mut size = [0; 4];
    if input.read(&mut size[..1])? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut size[1..])?;
    let size = u32::from_ne_bytes(size) as usize;
    if size == 0 || size > MAX_FRAME {
        return Err("Invalid Firefox native message length.".into());
    }
    let mut data = vec![0; size];
    input.read_exact(&mut data)?;
    Ok(Some(serde_json::from_slice(&data)?))
}

fn write_message(output: &mut impl Write, reply: &Outgoing) -> AppResult<()> {
    let bytes = serde_json::to_vec(reply)?;
    output.write_all(&(bytes.len() as u32).to_ne_bytes())?;
    output.write_all(&bytes)?;
    output.flush()?;
    Ok(())
}

pub fn run_native(manifest: &Path, extension_id: &str) -> AppResult<()> {
    if extension_id != EXTENSION_ID {
        return Err("Unexpected Firefox extension ID.".into());
    }
    let settings = Settings::load(&manifest.with_file_name(CONFIG_FILE))?;
    std::env::set_current_dir(&settings.archive_root)?;
    let mut bridge = Bridge::open(settings)?;
    let registry = ScraperRegistry::with_all_scrapers();
    serve(
        &mut bridge,
        &registry,
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
    )
}

fn serve(
    bridge: &mut Bridge,
    registry: &ScraperRegistry,
    input: &mut impl Read,
    output: &mut impl Write,
) -> AppResult<()> {
    while let Some(message) = read_message(input)? {
        let reply = match message {
            Incoming::Offer { topic, capture_page } => bridge.enqueue(&topic, registry, capture_page)
                .unwrap_or(Outgoing::Error { message: "ArchiveSift has no enabled Firefox download route for this page, or the library is unavailable." }),
            Incoming::Complete { id, attachment, filename } => {
                bridge.finish(&id, &attachment, &filename, registry)
                    .map(|page_id| Outgoing::Imported { page_id })
                    .unwrap_or(Outgoing::Error { message: "ArchiveSift could not validate or import this download. Check the Firefox download folder or use Import .torrent." })
            }
            Incoming::Page { id, html } => bridge.import_page(&id, &html, registry)
                .unwrap_or(Outgoing::Error { message: "Torrent saved. ArchiveSift could not import images from the open page." }),
        };
        write_message(output, &reply)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
