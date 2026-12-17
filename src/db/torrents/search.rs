use rusqlite::ToSql;

use super::*;

const PAGE_SIZE: usize = 40;

pub(super) fn uses_shared_text_matches(query: &TorrentQuery) -> bool {
    query.text.trim().chars().take(3).count() == 3
}

pub(super) fn check_search_cancellation(cancellation: Option<&QueryCancellation>) -> AppResult<()> {
    if cancellation.is_some_and(QueryCancellation::is_cancelled) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "database query was superseded",
        )
        .into());
    }
    Ok(())
}

pub(super) struct TorrentSelection {
    // The simple path can use the order index and stop after one page.
    // Longer text searches materialize their matches for the count and slice.
    count_sql: Option<String>,
    page_sql: String,
    offset: i64,
}

impl TorrentSelection {
    pub(super) fn new(query: &TorrentQuery, filter: &str) -> AppResult<Self> {
        let offset = i64::try_from(query.offset).map_err(|_| LibraryError::InvalidOffset)?;
        if uses_shared_text_matches(query) {
            let matches_rating = crate::db::page_rating_order("matches", query.rating.sort);
            let page_rating = crate::db::page_rating_order("page", query.rating.sort);
            let page_sql = format!(
                "WITH matches AS MATERIALIZED (
                    SELECT sp.id, sp.scraped_at, sp.user_rating {filter}
                ), page AS (
                    SELECT id, scraped_at, user_rating FROM matches
                    ORDER BY {matches_rating} matches.scraped_at DESC, matches.id DESC
                    LIMIT {PAGE_SIZE} OFFSET ?
                ), total AS (
                    SELECT COUNT(*) AS found FROM matches
                )
                SELECT page.id, total.found FROM total LEFT JOIN page ON 1
                ORDER BY {page_rating} page.scraped_at DESC, page.id DESC"
            );
            Ok(Self {
                count_sql: None,
                page_sql,
                offset,
            })
        } else {
            let rating = crate::db::page_rating_order("sp", query.rating.sort);
            Ok(Self {
                count_sql: Some(format!("SELECT COUNT(*) {filter}")),
                page_sql: format!(
                    "SELECT sp.id {filter} ORDER BY {rating} sp.scraped_at DESC, sp.id DESC
                    LIMIT {PAGE_SIZE} OFFSET ?"
                ),
                offset,
            })
        }
    }

    fn page_params<'a>(&'a self, values: &'a [String]) -> impl Iterator<Item = &'a dyn ToSql> {
        values
            .iter()
            .map(|value| value as &dyn ToSql)
            .chain(std::iter::once(&self.offset as &dyn ToSql))
    }

    pub(super) fn execute(
        &self,
        connection: &Connection,
        values: &[String],
        cancellation: Option<&QueryCancellation>,
    ) -> AppResult<(Vec<i64>, usize)> {
        check_search_cancellation(cancellation)?;
        let total = if let Some(count) = &self.count_sql {
            let total = connection
                .prepare_cached(count)?
                .query_row(params_from_iter(values), |row| row.get(0))?;
            check_search_cancellation(cancellation)?;
            Some(total)
        } else {
            None
        };
        let mut statement = connection.prepare_cached(&self.page_sql)?;
        let mut rows = statement.query(params_from_iter(self.page_params(values)))?;
        let mut ids = Vec::with_capacity(PAGE_SIZE);
        if let Some(total) = total {
            while let Some(row) = rows.next()? {
                ids.push(row.get(0)?);
            }
            return Ok((ids, total));
        }

        // The left join supplies a total even when the requested page is empty.
        let first = rows
            .next()?
            .ok_or("torrent search did not return a total")?;
        let total = first.get(1)?;
        if let Some(id) = first.get::<_, Option<i64>>(0)? {
            ids.push(id);
            while let Some(row) = rows.next()? {
                ids.push(row.get(0)?);
            }
        }
        Ok((ids, total))
    }

    #[cfg(feature = "search-benchmark")]
    pub(super) fn explain(
        &self,
        connection: &Connection,
        values: &[String],
    ) -> AppResult<std::collections::BTreeMap<&'static str, Vec<String>>> {
        fn explain_statement(
            connection: &Connection,
            sql: &str,
            params: impl rusqlite::Params,
        ) -> AppResult<Vec<String>> {
            let mut statement = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let rows = statement.query_map(params, |row| row.get(3))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        }

        let page = explain_statement(
            connection,
            &self.page_sql,
            params_from_iter(self.page_params(values)),
        )?;
        if let Some(count) = &self.count_sql {
            let total = explain_statement(connection, count, params_from_iter(values))?;
            Ok(std::collections::BTreeMap::from([
                ("count", total),
                ("ids", page),
            ]))
        } else {
            Ok(std::collections::BTreeMap::from([("total_and_ids", page)]))
        }
    }
}

pub(super) fn read_summaries(
    connection: &Connection,
    ids: Vec<i64>,
    total: usize,
) -> AppResult<TorrentSummaryPage> {
    if ids.is_empty() {
        return Ok(TorrentSummaryPage {
            cards: Vec::new(),
            total,
        });
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    let mut statement = connection.prepare_cached(&format!(
        "SELECT sp.id,sp.site_key,tc.primary_studio,
         COALESCE((SELECT value FROM page_attribute_overrides
           WHERE page_id=sp.id AND kind='content_title' AND removed=0 LIMIT 1),
           (SELECT a.value FROM page_attributes pa JOIN attributes a ON a.id=pa.attribute_id
           WHERE pa.page_id=sp.id AND a.kind='content_title' AND trim(a.value)<>'' ORDER BY a.id LIMIT 1),sp.title),
         (SELECT COUNT(*) FROM page_images pi WHERE pi.page_id=sp.id),
         (SELECT COUNT(*) FROM page_attachments f WHERE f.page_id=sp.id),
         sp.page_url, sp.user_rating, tc.is_downloaded
         FROM torrent_cards tc JOIN source_pages sp ON sp.id=tc.page_id WHERE sp.id IN ({placeholders})"))?;
    let mut summaries = statement
        .query_map(params_from_iter(&ids), |r| {
            let summary = TorrentSummary {
                page_id: r.get(0)?,
                site_key: r.get(1)?,
                primary_studio: r.get(2)?,
                content_title: r.get(3)?,
                image_count: r.get(4)?,
                attachment_count: r.get(5)?,
                page_url: r.get(6)?,
                rating: r.get(7)?,
                is_downloaded: r.get(8)?,
            };
            Ok((summary.page_id, summary))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    let cards = ids
        .into_iter()
        .map(|id| {
            summaries
                .remove(&id)
                .ok_or("torrent summary disappeared from its read snapshot")
        })
        .collect::<Result<_, _>>()?;
    Ok(TorrentSummaryPage { cards, total })
}
