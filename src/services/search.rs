use std::path::Path;

use crate::db::{Database, QueryCancellation};
use crate::error::{LibraryError, SearchServiceError};
use crate::models::{
    DeleteMode, SearchCursor, SearchImageResult, SearchQuery, SearchResultPage, TorrentQuery,
    TorrentSummaryPage,
};
use crate::AppResult;

pub struct SearchService {
    database: Database,
}

impl SearchService {
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    /// Returns at most the first 500 image results. To read more, use
    /// [`search_images_page`](Self::search_images_page) with its cursor.
    pub fn search_images(&self, query: &SearchQuery) -> AppResult<Vec<SearchImageResult>> {
        self.ensure_database_initialized()?;
        self.database
            .search_images(query)
            .map_err(|source| self.query_failed("search_images", source))
    }

    /// Returns a page of images. The requested page size is clamped to 1–500.
    /// Reuse the query and pass `next_cursor` to continue.
    ///
    /// ```
    /// use archive_sift::{db::Database, models::SearchQuery, services::SearchService, AppResult};
    ///
    /// # fn main() -> AppResult<()> {
    /// let library = tempfile::tempdir()?;
    /// let search = SearchService::new(Database::new(library.path().join("library.sqlite3")));
    /// let query = SearchQuery::default();
    /// let mut cursor = None;
    /// loop {
    ///     let page = search.search_images_page(&query, cursor.as_ref(), 100)?;
    ///     for image in page.items {
    ///         println!("{}", image.image_id);
    ///     }
    ///     cursor = page.next_cursor;
    ///     if cursor.is_none() {
    ///         break;
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn search_images_page(
        &self,
        query: &SearchQuery,
        cursor: Option<&SearchCursor>,
        page_size: usize,
    ) -> AppResult<SearchResultPage> {
        self.ensure_database_initialized()?;
        self.database
            .search_images_page(query, cursor, page_size)
            .map_err(|source| self.query_failed("search_images_page", source))
    }

    pub fn search_images_page_lightweight(
        &self,
        query: &SearchQuery,
        cursor: Option<&SearchCursor>,
        page_size: usize,
        cancellation: &QueryCancellation,
    ) -> AppResult<SearchResultPage> {
        self.ensure_database_initialized()?;
        self.database
            .search_images_page_lightweight(query, cursor, page_size, cancellation)
            .map_err(|source| self.query_failed("search_images_page_lightweight", source))
    }

    /// Returns up to 40 torrent cards starting at `query.offset` and the total
    /// number of cards that match the filters.
    ///
    /// For `missing_torrent`, `root: None` checks saved attachment records.
    /// Passing a root checks for a usable, nonempty local torrent file. An
    /// unavailable root returns [`LibraryError::StorageUnavailable`] for this
    /// filter. A minimum rating must be between 1 and 5.
    pub fn search_torrent_summaries(
        &self,
        query: &TorrentQuery,
        root: Option<&Path>,
        cancel: Option<&QueryCancellation>,
    ) -> Result<TorrentSummaryPage, LibraryError> {
        if query
            .rating
            .minimum
            .is_some_and(|minimum| !(1..=5).contains(&minimum))
        {
            return Err(LibraryError::InvalidMinimumRating);
        }
        if cancel.is_some_and(QueryCancellation::is_cancelled) {
            return Err(LibraryError::Cancelled);
        }
        self.database
            .initialize()
            .map_err(LibraryError::from_database_error)?;
        self.database
            .search_torrent_summaries_with_storage(query, root, cancel)
            .map_err(LibraryError::from_database_error)
    }

    /// Sets the page's rating to 1–5 stars or clears it with `None`.
    /// Applying the same value again succeeds.
    pub fn set_page_rating(&self, page_id: i64, rating: Option<u8>) -> Result<(), LibraryError> {
        self.database
            .set_page_rating(page_id, rating)
            .map_err(LibraryError::from_database_error)
    }

    /// Sets a torrent's manual download flag. Applying the same value again succeeds.
    /// A page without a torrent card returns [`LibraryError::TorrentNotFound`].
    pub fn set_torrent_downloaded(
        &self,
        page_id: i64,
        is_downloaded: bool,
    ) -> Result<(), LibraryError> {
        self.database
            .set_torrent_downloaded(page_id, is_downloaded)
            .map_err(LibraryError::from_database_error)
    }

    pub fn load_images_by_ids(&self, image_ids: &[i64]) -> AppResult<Vec<SearchImageResult>> {
        self.ensure_database_initialized()?;
        self.database
            .search_images_by_ids(image_ids)
            .map_err(|source| self.query_failed("load_images_by_ids", source))
    }

    pub fn search_recent_pages(&self, limit: usize) -> AppResult<Vec<SearchImageResult>> {
        self.ensure_database_initialized()?;
        self.database
            .search_images_recent_pages(limit)
            .map_err(|source| self.query_failed("search_recent_pages", source))
    }

    pub fn search_recent_pages_cancellable(
        &self,
        limit: usize,
        cancellation: &QueryCancellation,
    ) -> AppResult<Vec<SearchImageResult>> {
        self.ensure_database_initialized()?;
        self.database
            .search_images_recent_pages_cancellable(limit, cancellation)
            .map_err(|source| self.query_failed("search_recent_pages_cancellable", source))
    }

    pub fn search_recent_pages_page_lightweight(
        &self,
        page_limit: usize,
        cursor: Option<&SearchCursor>,
        page_size: usize,
        cancellation: &QueryCancellation,
    ) -> AppResult<SearchResultPage> {
        self.ensure_database_initialized()?;
        self.database
            .search_images_recent_pages_page_lightweight(
                page_limit,
                cursor,
                page_size,
                cancellation,
            )
            .map_err(|source| self.query_failed("search_recent_pages_page_lightweight", source))
    }

    pub fn suggest_tags(&self, query: &str) -> AppResult<Vec<String>> {
        self.ensure_database_initialized()?;
        self.database
            .suggest_attribute_values("tag", query, 8)
            .map_err(|source| self.query_failed("suggest_tags", source))
    }

    pub fn suggest_actors(&self, query: &str) -> AppResult<Vec<String>> {
        self.ensure_database_initialized()?;
        self.database
            .suggest_attribute_values("actor", query, 8)
            .map_err(|source| self.query_failed("suggest_actors", source))
    }

    pub fn suggest_categories(&self, query: &str) -> AppResult<Vec<String>> {
        self.ensure_database_initialized()?;
        self.database
            .suggest_attribute_values("category", query, 8)
            .map_err(|source| self.query_failed("suggest_categories", source))
    }

    pub fn suggest_studios(&self, query: &str) -> AppResult<Vec<String>> {
        self.ensure_database_initialized()?;
        self.database
            .suggest_attribute_values("studio", query, 8)
            .map_err(|source| self.query_failed("suggest_studios", source))
    }

    pub fn suggest_creators(&self, query: &str) -> AppResult<Vec<String>> {
        self.ensure_database_initialized()?;
        self.database
            .suggest_creators(query, 8)
            .map_err(|source| self.query_failed("suggest_creators", source))
    }

    pub fn add_tags_to_images(&self, image_ids: &[i64], values: &[String]) -> AppResult<()> {
        self.ensure_database_initialized()?;
        self.database
            .add_image_attributes(image_ids, "tag", "Tag", values)
            .map_err(|source| self.query_failed("add_tags_to_images", source))
    }

    pub fn add_categories_to_images(&self, image_ids: &[i64], values: &[String]) -> AppResult<()> {
        self.ensure_database_initialized()?;
        self.database
            .add_image_attributes(image_ids, "category", "Category", values)
            .map_err(|source| self.query_failed("add_categories_to_images", source))
    }

    pub fn add_actors_to_images(&self, image_ids: &[i64], values: &[String]) -> AppResult<()> {
        self.ensure_database_initialized()?;
        self.database
            .add_image_attributes(image_ids, "actor", "Actor", values)
            .map_err(|source| self.query_failed("add_actors_to_images", source))
    }

    pub fn add_studios_to_images(&self, image_ids: &[i64], values: &[String]) -> AppResult<()> {
        self.ensure_database_initialized()?;
        self.database
            .add_image_attributes(image_ids, "studio", "Studio", values)
            .map_err(|source| self.query_failed("add_studios_to_images", source))
    }

    pub fn remove_tags_from_images(&self, image_ids: &[i64], values: &[String]) -> AppResult<()> {
        self.ensure_database_initialized()?;
        self.database
            .remove_image_attributes(image_ids, "tag", values)
            .map_err(|source| self.query_failed("remove_tags_from_images", source))
    }

    pub fn remove_categories_from_images(
        &self,
        image_ids: &[i64],
        values: &[String],
    ) -> AppResult<()> {
        self.ensure_database_initialized()?;
        self.database
            .remove_image_attributes(image_ids, "category", values)
            .map_err(|source| self.query_failed("remove_categories_from_images", source))
    }

    pub fn remove_actors_from_images(&self, image_ids: &[i64], values: &[String]) -> AppResult<()> {
        self.ensure_database_initialized()?;
        self.database
            .remove_image_attributes(image_ids, "actor", values)
            .map_err(|source| self.query_failed("remove_actors_from_images", source))
    }

    pub fn remove_studios_from_images(
        &self,
        image_ids: &[i64],
        values: &[String],
    ) -> AppResult<()> {
        self.ensure_database_initialized()?;
        self.database
            .remove_image_attributes(image_ids, "studio", values)
            .map_err(|source| self.query_failed("remove_studios_from_images", source))
    }

    pub fn toggle_favorite(&self, image_id: i64, is_favorite: bool) -> AppResult<()> {
        self.ensure_database_initialized()?;
        self.database
            .set_favorite(image_id, is_favorite)
            .map_err(|source| self.query_failed("toggle_favorite", source))
    }

    pub fn set_actor_gender_only(
        &self,
        actor_name: &str,
        is_female: Option<bool>,
    ) -> AppResult<()> {
        self.ensure_database_initialized()?;
        self.database
            .set_actor_gender(actor_name, is_female)
            .map_err(|source| self.query_failed("set_actor_gender_only", source))
    }

    pub fn delete_images_only(
        &self,
        image_ids: &[i64],
        mode: DeleteMode,
        base_dir: &str,
    ) -> AppResult<()> {
        self.ensure_database_initialized()?;

        if mode == DeleteMode::DbAndDisk {
            let paths = self
                .database
                .get_image_local_paths(image_ids)
                .map_err(|source| self.query_failed("load_image_local_paths", source))?;
            for (_image_id, stored_path) in paths {
                let full_path = resolve_path(base_dir, &stored_path);
                if full_path.exists() {
                    std::fs::remove_file(&full_path).map_err(
                        |source| -> Box<dyn std::error::Error + Send + Sync> {
                            Box::new(SearchServiceError::DeleteLocalFile {
                                path: full_path.clone(),
                                source,
                            })
                        },
                    )?;
                }
            }
        }

        self.database
            .delete_images(image_ids)
            .map_err(|source| self.query_failed("delete_images_only", source))
    }

    fn ensure_database_initialized(&self) -> AppResult<()> {
        self.database
            .initialize()
            .map_err(|source| Box::new(SearchServiceError::InitializeDatabase { source }) as _)
    }

    fn query_failed(
        &self,
        operation: &'static str,
        source: Box<dyn std::error::Error + Send + Sync>,
    ) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(SearchServiceError::QueryFailed { operation, source })
    }
}

fn resolve_path(base_dir: &str, stored: &str) -> std::path::PathBuf {
    let p = Path::new(stored);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        Path::new(base_dir).join(p)
    }
}
