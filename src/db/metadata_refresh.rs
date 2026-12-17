use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use super::Database;
use crate::AppResult;

mod journal;
pub(super) use journal::initialize;

pub(crate) enum ArchivedTorrentCapture {
    Changed,
    Missing,
    TooLarge { bytes: usize },
    Html(String),
}

pub(crate) struct ArchivedTorrentRoute {
    pub site: String,
    pub url: String,
    pub revision: i64,
}

fn route_on(
    connection: &Connection,
    page_id: i64,
) -> rusqlite::Result<Option<ArchivedTorrentRoute>> {
    connection
        .query_row(
            "SELECT p.site_key, p.page_url, t.revision FROM source_pages p
         JOIN torrent_cards t ON t.page_id=p.id WHERE p.id=?1",
            [page_id],
            |row| {
                Ok(ArchivedTorrentRoute {
                    site: row.get(0)?,
                    url: row.get(1)?,
                    revision: row.get(2)?,
                })
            },
        )
        .optional()
}

impl Database {
    fn open_archive_reader(&self) -> AppResult<Connection> {
        let connection = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        Ok(connection)
    }

    pub(crate) fn archived_torrent_route(
        &self,
        page_id: i64,
    ) -> AppResult<Option<ArchivedTorrentRoute>> {
        Ok(route_on(&self.open_archive_reader()?, page_id)?)
    }

    pub(crate) fn bounded_torrent_capture(
        &self,
        page_id: i64,
        route: &ArchivedTorrentRoute,
        max_bytes: usize,
    ) -> AppResult<ArchivedTorrentCapture> {
        Ok(capture_on(
            &self.open_archive_reader()?,
            page_id,
            route,
            max_bytes,
        )?)
    }
}

fn capture_on(
    connection: &Connection,
    page_id: i64,
    route: &ArchivedTorrentRoute,
    max_bytes: usize,
) -> rusqlite::Result<ArchivedTorrentCapture> {
    // octet_length reads the stored byte size before the CASE projects the
    // response. Keep the route condition and the capture in the same read.
    let capture = connection
        .query_row(
            "SELECT octet_length(a.raw_html),
                    CASE WHEN octet_length(a.raw_html) <= ?4 THEN a.raw_html END
             FROM source_pages p
             JOIN torrent_cards t ON t.page_id=p.id
             LEFT JOIN page_html_archive a ON a.page_id=p.id
             WHERE p.id=?1 AND p.site_key=?2 AND p.page_url=?3 AND t.revision=?5",
            params![page_id, route.site, route.url, max_bytes, route.revision],
            |row| {
                Ok((
                    row.get::<_, Option<usize>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()?;
    use ArchivedTorrentCapture::*;
    Ok(match capture {
        None => Changed,
        Some((None, _)) => Missing,
        Some((Some(bytes), None)) => TooLarge { bytes },
        Some((Some(_), Some(html))) if html.trim().is_empty() => Missing,
        Some((Some(_), Some(html))) => Html(html),
    })
}
