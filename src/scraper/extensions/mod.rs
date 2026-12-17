//! Manifest discovery, permission enforcement, and adapters for both runtimes.
pub mod accounts;
pub mod archived_page;
mod broker;
mod compilation_cache;
mod credentials;
mod disk_cache;
pub mod manager;
pub mod manifest;
mod process;
pub mod settings;
mod wasm;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use archive_sift_scraper_api::{
    check_json_size, Action, Content, HttpMethod, HttpResponse, Listing, Operation, Request,
    API_VERSION,
};

use crate::image_access::{is_granted, ImageAccessIssue, ImagePermissionRequired, VIEWER_HEADER};
use crate::models::{
    ListingFetchBehavior, ListingPage, ListingPaginationBehavior, ListingUrl, MetadataAttribute,
    PageKind, ScrapedImage, ScrapedItem, ScraperCapabilities,
};
use crate::scraper::{ContentScraper, ScraperRegistry};
use crate::AppResult;
use archived_page::ArchivedPageParser;
use broker::HttpBroker;
use manifest::{PluginManifest, RuntimeKind};
use process::{ProcessBackend, ProcessSession};
use wasm::WasmBackend;

const MAX_CONTINUATION_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct ExtensionStatus {
    pub directory: PathBuf,
    pub id: String,
    pub version: String,
    pub identity: Option<manifest::PluginIdentity>,
    pub runtime: Option<RuntimeKind>,
    pub loaded: bool,
    pub message: String,
}

enum Backend {
    Wasm(Arc<WasmBackend>),
    Process(ProcessBackend),
}

pub struct ExtensionScraper {
    manifest: PluginManifest,
    backend: Backend,
    broker: HttpBroker,
    settings: settings::PluginSettings,
}

enum Output {
    Content(ScrapedItem),
    Listing(ListingPage),
}

impl ExtensionScraper {
    pub fn load(directory: &Path) -> AppResult<Self> {
        let manifest = read_manifest(directory)?;
        Self::from_manifest(directory, manifest)
    }

    fn from_manifest(directory: &Path, manifest: PluginManifest) -> AppResult<Self> {
        manifest.validate()?;
        if !manifest.enabled {
            return Err("extension is disabled".into());
        }
        let settings = settings::PluginSettings::from_directory(directory, &manifest)?;
        let backend = match manifest.runtime {
            RuntimeKind::Wasm => {
                let (_, bytes) = manifest.verified_entry(directory)?;
                let backend = WasmBackend::new(&bytes, manifest.limits.clone())?;
                backend.check_offline_test(directory)?;
                Backend::Wasm(Arc::new(backend))
            }
            RuntimeKind::Process => {
                if !manifest.trusted {
                    return Err("native process extension requires trusted=true".into());
                }
                manifest.verified_process_entry(directory)?;
                Backend::Process(ProcessBackend {
                    directory: directory.canonicalize()?,
                })
            }
        };
        let account = accounts::AccountProvider::for_manifest(directory, &manifest)?;
        let bindings_path = directory.join("credential-bindings.json");
        let bindings = if bindings_path.exists() {
            Some(manager::bounded_read(&bindings_path, 64 * 1024)?)
        } else {
            None
        };
        let broker = HttpBroker::with_package(&manifest, account.as_ref(), bindings.as_deref())?;
        Ok(Self {
            manifest,
            backend,
            broker,
            settings,
        })
    }

    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn run(&self, operation: Operation, url: &str) -> AppResult<Output> {
        self.run_configured(operation, url, None, &[], None).await
    }

    async fn run_configured(
        &self,
        operation: Operation,
        url: &str,
        values: Option<&serde_json::Value>,
        image_origins: &[String],
        browser_html: Option<&str>,
    ) -> AppResult<Output> {
        let values = self.settings.effective(values)?;
        let values = self.settings.guest_settings(&values);
        let expected = match operation {
            Operation::Content => PageKind::Content,
            Operation::Listing => PageKind::Listing,
        };
        if self.classify_url(url) != expected {
            return Err("extension does not support this operation for the URL".into());
        }
        tokio::time::timeout(
            Duration::from_millis(self.manifest.limits.timeout_ms),
            self.run_steps(operation, url, &values, image_origins, browser_html),
        )
        .await
        .map_err(|_| "extension execution timed out")?
    }

    async fn run_steps(
        &self,
        operation: Operation,
        url: &str,
        settings: &serde_json::Value,
        image_origins: &[String],
        browser_html: Option<&str>,
    ) -> AppResult<Output> {
        let mut process = match &self.backend {
            Backend::Process(process) => {
                Some(ProcessSession::spawn(&self.manifest, &process.directory).await?)
            }
            _ => None,
        };
        let mut input = Request {
            api_version: API_VERSION,
            operation: operation.clone(),
            url: url.to_string(),
            response: None,
            state: self.configured_state(settings, None, image_origins)?,
        };
        let mut raw_html = String::new();
        let mut total_response_bytes = 0;
        let mut fetched_first_response = false;
        let from_browser = browser_html.is_some();
        let mut browser_html = browser_html;
        let mut image_issues = Vec::new();
        for _ in 0..self.manifest.limits.max_steps {
            let action = match &self.backend {
                Backend::Wasm(wasm) => wasm.execute(input).await?,
                Backend::Process(_) => process.as_mut().unwrap().execute(input).await?,
            };
            check_json_size(&action, self.manifest.limits.max_output_bytes)
                .map_err(|_| "extension result exceeds its output limit")?;
            match action {
                Action::Fetch(mut request) => {
                    if request
                        .state
                        .as_ref()
                        .is_some_and(|state| state.len() > MAX_CONTINUATION_BYTES)
                    {
                        return Err("extension continuation state exceeds its limit".into());
                    }
                    let mut viewer = false;
                    request.headers.retain(|h| {
                        let marker = h.name.eq_ignore_ascii_case(VIEWER_HEADER);
                        viewer |= marker && h.value == "1";
                        !marker
                    });
                    let response = if let Some(html) = browser_html.take() {
                        self.manifest.allowed_url(&request.url)?;
                        if operation != Operation::Content
                            || viewer
                            || request.method != HttpMethod::Get
                            || request.body.is_some()
                            || request.url != url
                            || html.len() > self.manifest.limits.max_response_bytes
                        {
                            return Err(
                                "Browser HTML does not match the extension page request.".into()
                            );
                        }
                        HttpResponse {
                            url: url.to_owned(),
                            status: 200,
                            content_type: Some("text/html; charset=utf-8".into()),
                            body: html.to_owned(),
                        }
                    } else if viewer
                        && operation == Operation::Content
                        && fetched_first_response
                        && request.method == HttpMethod::Get
                        && request.body.is_none()
                        && self.manifest.allowed_url(&request.url).is_err()
                    {
                        let target = reqwest::Url::parse(&request.url)?;
                        let result = if is_granted(&target, image_origins) {
                            self.broker
                                .fetch_public_viewer(&request.url, image_origins)
                                .await
                        } else {
                            Err("Image viewer origin has no grant".into())
                        };
                        match result {
                            Ok(response) => response,
                            Err(error) => {
                                let issue = error
                                    .downcast_ref::<ImagePermissionRequired>()
                                    .map(|e| e.0.clone())
                                    .or_else(|| ImageAccessIssue::for_url(target, "viewer"))
                                    .ok_or(error)?;
                                image_issues.push(issue);
                                HttpResponse {
                                    url: request.url.clone(),
                                    status: 403,
                                    content_type: None,
                                    body: String::new(),
                                }
                            }
                        }
                    } else {
                        self.broker.fetch(&request).await?
                    };
                    total_response_bytes += response.body.len();
                    if total_response_bytes > 8 * 1024 * 1024 {
                        return Err("extension exceeded total HTTP response budget".into());
                    }
                    if !fetched_first_response && operation == Operation::Content && !from_browser {
                        raw_html = response.body.clone();
                    }
                    fetched_first_response = true;
                    input = Request {
                        api_version: API_VERSION,
                        operation: operation.clone(),
                        url: url.to_string(),
                        response: Some(response),
                        state: self.configured_state(settings, request.state, image_origins)?,
                    };
                }
                Action::Content(content) if operation == Operation::Content => {
                    if browser_html.is_some() {
                        return Err("The extension did not use the browser page.".into());
                    }
                    return self
                        .convert_content(content, url, raw_html, image_origins, image_issues)
                        .map(Output::Content);
                }
                Action::Listing(listing) if operation == Operation::Listing => {
                    return self.convert_listing(listing, url).map(Output::Listing)
                }
                _ => return Err("extension returned the wrong result kind".into()),
            }
        }
        Err("extension exceeded its step budget".into())
    }

    fn configured_state(
        &self,
        settings: &serde_json::Value,
        state: Option<String>,
        image_origins: &[String],
    ) -> AppResult<Option<String>> {
        if self.settings.schema.value()["x-archivesift-delivery"] == "state-v1" {
            Ok(Some(
                archive_sift_scraper_api::settings_schema::settings_state_with_host_features(
                    settings,
                    state,
                    image_origins,
                    &["deferred_image_viewers"],
                )?,
            ))
        } else {
            Ok(state)
        }
    }

    fn resolve_url(&self, base: &str, value: &str) -> AppResult<String> {
        let url = reqwest::Url::parse(base)?.join(value)?;
        self.manifest.allowed_url(url.as_str())?;
        Ok(url.into())
    }

    fn convert_content(
        &self,
        content: Content,
        url: &str,
        raw_html: String,
        image_origins: &[String],
        mut image_issues: Vec<ImageAccessIssue>,
    ) -> AppResult<ScrapedItem> {
        if content.title.trim().is_empty()
            || content.title.len() > 4096
            || content.images.len() > 5000
            || content.attributes.len() > 1000
        {
            return Err("extension returned invalid title or too many images/attributes".into());
        }
        let base = reqwest::Url::parse(url)?;
        let permitted = |target: &reqwest::Url| {
            self.manifest.allowed_url(target.as_str()).is_ok() || is_granted(target, image_origins)
        };
        let mut images = Vec::new();
        for (index, image) in content.images.into_iter().enumerate() {
            let target = base.join(&image.url)?;
            if !permitted(&target) {
                image_issues.push(
                    ImageAccessIssue::for_url(target, "discovered")
                        .ok_or("extension returned an invalid image URL")?,
                );
                continue;
            }
            images.push(ScrapedImage {
                source_url: target.into(),
                preview_url: image
                    .preview_url
                    .and_then(|value| base.join(&value).ok())
                    .filter(permitted)
                    .map(Into::into),
                alt_text: image.alt_text,
                width: image.width.map(i64::from),
                height: image.height.map(i64::from),
                sort_order: index as i64,
                local_file_path: None,
            });
        }
        let mut attributes = content
            .attributes
            .into_iter()
            .map(|attribute| {
                if attribute.kind.is_empty()
                    || attribute.kind.len() > 128
                    || attribute.value.len() > 128 * 1024
                {
                    return Err("extension returned invalid metadata".into());
                }
                if attribute.kind == "attachment" {
                    let target = attribute
                        .source_url
                        .as_deref()
                        .ok_or("attachment has no download URL")?;
                    self.resolve_url(url, target)?;
                }
                if attribute.kind == "magnet"
                    && !crate::services::attachments::valid_magnet(&attribute.value)
                {
                    return Err("extension returned an invalid magnet reference".into());
                }
                Ok(MetadataAttribute {
                    kind: attribute.kind,
                    label: attribute.label,
                    value: attribute.value,
                    source_url: attribute
                        .source_url
                        .map(|value| resolve_reference_url(url, &value))
                        .transpose()?,
                    is_female: attribute.is_female,
                })
            })
            .collect::<AppResult<Vec<_>>>()?;
        attributes.extend(
            image_issues
                .into_iter()
                .map(ImageAccessIssue::into_metadata),
        );
        Ok(ScrapedItem {
            site_key: self.manifest.source_key.clone(),
            page_url: url.to_string(),
            title: content.title,
            raw_html,
            images,
            attributes,
        })
    }

    fn convert_listing(&self, listing: Listing, base: &str) -> AppResult<ListingPage> {
        if listing.urls.len() > 5000 {
            return Err("extension returned too many listing URLs".into());
        }
        let discovered_urls = listing
            .urls
            .into_iter()
            .map(|entry| {
                let url = self.resolve_url(base, &entry.url)?;
                let expected = match entry.operation {
                    Operation::Content => PageKind::Content,
                    Operation::Listing => PageKind::Listing,
                };
                if self.classify_url(&url) != expected {
                    return Err("extension listing URL does not match its declared route".into());
                }
                Ok(match entry.operation {
                    Operation::Content => ListingUrl::content(url),
                    Operation::Listing => ListingUrl::listing(url),
                })
            })
            .collect::<AppResult<Vec<_>>>()?;
        let next_page_url = listing
            .next_page_url
            .map(|value| -> AppResult<String> {
                let url = self.resolve_url(base, &value)?;
                if self.classify_url(&url) != PageKind::Listing {
                    return Err("extension next page is not a listing route".into());
                }
                Ok(url)
            })
            .transpose()?;
        Ok(ListingPage {
            discovered_urls,
            next_page_url,
            total_pages: None,
            pagination_behavior: ListingPaginationBehavior::FollowNextPage,
            fetch_behavior: ListingFetchBehavior::StaticHtml,
            diagnostics: Vec::new(),
        })
    }
}

fn resolve_reference_url(base: &str, value: &str) -> AppResult<String> {
    let url = reqwest::Url::parse(base)?.join(value)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("metadata reference must be an HTTP URL without credentials".into());
    }
    Ok(url.into())
}

impl ContentScraper for ExtensionScraper {
    fn archived_page_parser(&self) -> Option<ArchivedPageParser<'_>> {
        match &self.backend {
            Backend::Wasm(wasm) => Some(ArchivedPageParser::new(self, wasm)),
            Backend::Process(_) => None,
        }
    }

    fn search_filter_schema(
        &self,
    ) -> Option<&archive_sift_scraper_api::search_filters::SearchFilterSchema> {
        self.manifest.search_filters.as_ref()
    }

    fn extension_id(&self) -> Option<&str> {
        Some(&self.manifest.id)
    }
    fn scrape_content_configured<'a>(
        &'a self,
        url: &'a str,
        settings: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = AppResult<ScrapedItem>> + Send + 'a>> {
        self.scrape_content_with_image_origins(url, settings, &[])
    }

    fn scrape_content_with_image_origins<'a>(
        &'a self,
        url: &'a str,
        settings: Option<&'a serde_json::Value>,
        image_origins: &'a [String],
    ) -> Pin<Box<dyn Future<Output = AppResult<ScrapedItem>> + Send + 'a>> {
        Box::pin(async move {
            match self
                .run_configured(Operation::Content, url, settings, image_origins, None)
                .await?
            {
                Output::Content(content) => Ok(content),
                _ => unreachable!(),
            }
        })
    }
    fn scrape_browser_content<'a>(
        &'a self,
        url: &'a str,
        html: &'a str,
        settings: Option<&'a serde_json::Value>,
        image_origins: &'a [String],
    ) -> Pin<Box<dyn Future<Output = AppResult<ScrapedItem>> + Send + 'a>> {
        Box::pin(async move {
            match self
                .run_configured(Operation::Content, url, settings, image_origins, Some(html))
                .await?
            {
                Output::Content(content) => Ok(content),
                _ => unreachable!(),
            }
        })
    }
    fn scrape_listing_configured<'a>(
        &'a self,
        url: &'a str,
        settings: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = AppResult<ListingPage>> + Send + 'a>> {
        Box::pin(async move {
            match self
                .run_configured(Operation::Listing, url, settings, &[], None)
                .await?
            {
                Output::Listing(listing) => Ok(listing),
                _ => unreachable!(),
            }
        })
    }
    fn site_key(&self) -> &str {
        &self.manifest.source_key
    }
    fn supports_url(&self, url: &str) -> bool {
        self.classify_url(url) != PageKind::Unknown
    }
    fn classify_url(&self, url: &str) -> PageKind {
        self.manifest.classify(url)
    }
    fn capabilities(&self) -> ScraperCapabilities {
        self.manifest.capabilities()
    }
    fn routing_priority(&self) -> u32 {
        1
    }
    fn asset_origins(&self) -> Option<&[String]> {
        Some(&self.manifest.network_origins)
    }

    fn fetch_attachment<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = AppResult<crate::models::AttachmentData>> + Send + 'a>> {
        Box::pin(async move { self.broker.attachment(url).await })
    }

    fn scrape_content<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = AppResult<ScrapedItem>> + Send + 'a>> {
        Box::pin(async move {
            match self.run(Operation::Content, url).await? {
                Output::Content(content) => Ok(content),
                _ => unreachable!(),
            }
        })
    }
    fn scrape_listing<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = AppResult<ListingPage>> + Send + 'a>> {
        Box::pin(async move {
            match self.run(Operation::Listing, url).await? {
                Output::Listing(listing) => Ok(listing),
                _ => unreachable!(),
            }
        })
    }
}

pub fn default_plugin_directory() -> PathBuf {
    plugin_directory_from_env(|name| std::env::var_os(name))
}

fn plugin_directory_from_env(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    let app_data = if cfg!(windows) { env("APPDATA") } else { None };
    let directory = env("ARCHIVESIFT_PLUGIN_DIR")
        .map(PathBuf::from)
        .or_else(|| app_data.map(|root| PathBuf::from(root).join("ArchiveSift").join("plugins")))
        .or_else(|| {
            env("XDG_DATA_HOME").map(|root| PathBuf::from(root).join("ArchiveSift").join("plugins"))
        })
        .or_else(|| {
            env("HOME").map(|root| {
                PathBuf::from(root)
                    .join(".local")
                    .join("share")
                    .join("ArchiveSift")
                    .join("plugins")
            })
        })
        .unwrap_or_else(|| PathBuf::from("plugins-local"));
    // Rebuild components so Windows also normalizes separators in overrides.
    // On Unix a backslash can be part of a filename and must be preserved.
    directory.components().collect()
}

fn read_manifest(directory: &Path) -> AppResult<PluginManifest> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(directory.join("plugin.json"))?
        .take(64 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 64 * 1024 {
        return Err("plugin manifest exceeds 64 KiB".into());
    }
    let manifest: PluginManifest = serde_json::from_slice(&bytes)?;
    manifest.validate()?;
    Ok(manifest)
}

/// A bad package is reported without preventing the other packages from loading.
pub fn discover(registry: &mut ScraperRegistry, root: &Path) -> Vec<ExtensionStatus> {
    let entries = match manager::package_entries(root) {
        Ok(entries) => entries,
        Err(error) => {
            return vec![ExtensionStatus {
                directory: root.into(),
                id: String::new(),
                version: String::new(),
                identity: None,
                runtime: None,
                loaded: false,
                message: error.to_string(),
            }]
        }
    };
    discover_entries(registry, entries)
}

fn discover_entries(
    registry: &mut ScraperRegistry,
    entries: Vec<(PathBuf, AppResult<PluginManifest>)>,
) -> Vec<ExtensionStatus> {
    let mut statuses = Vec::new();
    let mut ids = std::collections::HashSet::new();
    let mut claimed_routes: Vec<(String, String)> = Vec::new();
    for (directory, manifest) in entries {
        let mut status = ExtensionStatus {
            directory: directory.clone(),
            id: String::new(),
            version: String::new(),
            identity: None,
            runtime: None,
            loaded: false,
            message: String::new(),
        };
        // A corrupt payload must still be identifiable and disableable using
        // its local installation identity, independent of publisher bytes.
        if directory
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "packages")
        {
            status.id = directory
                .parent()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            status.version = directory
                .file_name()
                .map(|s| {
                    s.to_string_lossy()
                        .split("--")
                        .next()
                        .unwrap_or_default()
                        .to_owned()
                })
                .unwrap_or_default();
        }
        let result = (|| -> AppResult<()> {
            let manifest = manifest?;
            status.id = manifest.id.clone();
            status.version = manifest.version.clone();
            status.identity = Some(manifest.identity());
            status.runtime = Some(manifest.runtime);
            if !manifest.enabled {
                status.message = "Disabled".into();
                return Ok(());
            }
            if ids.contains(&manifest.id)
                || registry
                    .list_site_keys()
                    .contains(&manifest.source_key.as_str())
            {
                return Err("duplicate extension ID or source key".into());
            }
            for route in &manifest.routes {
                if claimed_routes.iter().any(|(host, path)| {
                    host == &route.host
                        && (manifest::path_matches(path, &route.path_prefix)
                            || manifest::path_matches(&route.path_prefix, path))
                }) {
                    return Err("extension route conflicts with an already loaded extension".into());
                }
            }
            let extension = ExtensionScraper::from_manifest(&directory, manifest.clone())?;
            ids.insert(manifest.id);
            claimed_routes.extend(
                manifest
                    .routes
                    .into_iter()
                    .map(|route| (route.host, route.path_prefix)),
            );
            registry.register(Box::new(extension));
            status.loaded = true;
            status.message = "Loaded".into();
            Ok(())
        })();
        if let Err(error) = result {
            status.message = error.to_string();
        }
        statuses.push(status);
    }
    statuses
}

#[cfg(test)]
mod tests;
