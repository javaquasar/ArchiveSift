//! Offline previews and durable metadata updates for archived torrent pages.
use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::app::AppConfig;
use crate::db::{
    normalized_attribute_value, ArchivedTorrentCapture, ArchivedTorrentRoute, Database,
};
use crate::models::PageKind;
use crate::scraper::extensions::archived_page::{
    ArchiveParserFingerprint, ArchiveReplayError, ArchiveReplayLimit, ArchivedPageParser,
};
use crate::scraper::{RegistryProvider, ScraperRegistry};

mod batch;
pub use batch::*;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataField {
    Actor,
    Director,
    Tag,
    Category,
}

pub const DEFAULT_METADATA_FIELDS: &[MetadataField] = &[MetadataField::Actor];

impl MetadataField {
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Actor => "actor",
            Self::Director => "director",
            Self::Tag => "tag",
            Self::Category => "category",
        }
    }

    fn from_kind(kind: &str) -> Option<Self> {
        match kind {
            "actor" => Some(Self::Actor),
            "director" => Some(Self::Director),
            "tag" => Some(Self::Tag),
            "category" => Some(Self::Category),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MetadataValue {
    pub field: MetadataField,
    pub value: String,
    pub normalized_value: String,
}

#[derive(Debug, Eq, PartialEq)]
pub struct MetadataPreview {
    pub page_id: i64,
    pub parser: ArchiveParserFingerprint,
    pub values: Vec<MetadataValue>,
}

#[derive(Debug)]
pub enum MetadataPreviewError {
    CardUnavailable,
    ParserUnavailable,
    SiteMismatch,
    UnsupportedParser,
    MissingHtml,
    CaptureTooLarge { bytes: usize, limit: usize },
    PageChanged,
    Replay(ArchiveReplayError),
    Library(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for MetadataPreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CardUnavailable => f.write_str("The torrent card is unavailable."),
            Self::ParserUnavailable => {
                f.write_str("No enabled extension handles the saved page URL.")
            }
            Self::SiteMismatch => {
                f.write_str("The saved source does not match the current parser route.")
            }
            Self::UnsupportedParser => {
                f.write_str("The current parser cannot replay archived pages.")
            }
            Self::MissingHtml => f.write_str("The torrent card has no saved HTML."),
            Self::CaptureTooLarge { bytes, limit } => {
                write!(
                    f,
                    "Saved HTML contains {bytes} bytes and exceeds the {limit}-byte parser limit."
                )
            }
            Self::PageChanged => f.write_str("The stored page changed while opening its capture."),
            Self::Replay(error) => fmt::Display::fmt(error, f),
            Self::Library(_) => f.write_str("Could not read the archived page from the library."),
        }
    }
}

impl std::error::Error for MetadataPreviewError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Library(source) => Some(source.as_ref()),
            Self::Replay(source) => Some(source),
            _ => None,
        }
    }
}

/// Offline replay and review for one library.
pub struct MetadataRefresh {
    database: Database,
    provider: RegistryProvider,
    registry: ScraperRegistry,
    settings: BTreeMap<String, Value>,
    fallback_settings: BTreeMap<String, Value>,
}

impl MetadataRefresh {
    pub fn new(database: Database, provider: &RegistryProvider, config: &AppConfig) -> Self {
        let fallback_settings = config.extension_settings.clone();
        let mut config = config.clone();
        let registry = provider.for_job(&mut config);
        Self {
            database,
            provider: provider.clone(),
            registry,
            settings: config.extension_settings,
            fallback_settings,
        }
    }

    /// Returns extracted values without updating the page or its associated files.
    pub async fn preview_page(
        &self,
        page_id: i64,
        fields: &[MetadataField],
    ) -> Result<MetadataPreview, MetadataPreviewError> {
        self.preview_with_stamp(page_id, fields)
            .await
            .map(|(preview, _)| preview)
    }

    async fn preview_with_stamp(
        &self,
        page_id: i64,
        fields: &[MetadataField],
    ) -> Result<(MetadataPreview, PreviewStamp), MetadataPreviewError> {
        use MetadataPreviewError as Error;
        let route = self
            .database
            .archived_torrent_route(page_id)
            .map_err(Error::Library)?
            .ok_or(Error::CardUnavailable)?;
        let (extension, parser) = archive_parser(&self.registry, &route)?;
        let limit = parser.max_html_bytes();
        let html = match self
            .database
            .bounded_torrent_capture(page_id, &route, limit)
            .map_err(Error::Library)?
        {
            ArchivedTorrentCapture::Changed => return Err(Error::PageChanged),
            ArchivedTorrentCapture::Missing => return Err(Error::MissingHtml),
            ArchivedTorrentCapture::TooLarge { bytes } => {
                return Err(Error::CaptureTooLarge { bytes, limit });
            }
            ArchivedTorrentCapture::Html(html) => html,
        };
        let capture_bytes = html.len();
        let capture_sha256 = archive_digest(&html);
        let parsed = parser
            .parse(&route.url, html, self.settings.get(extension))
            .await
            .map_err(Error::Replay)?;
        let mut values = Vec::new();
        let mut seen = HashSet::new();
        for attribute in parsed.attributes {
            let Some(field) =
                MetadataField::from_kind(&attribute.kind).filter(|field| fields.contains(field))
            else {
                continue;
            };
            if attribute.value.len() > 128 * 1024 {
                return Err(Error::Replay(ArchiveReplayError::Limit(
                    ArchiveReplayLimit::Metadata,
                )));
            }
            let value = attribute.value.trim();
            if value.is_empty() {
                continue;
            }
            let normalized_value = normalized_attribute_value(value);
            if seen.insert((field, normalized_value.clone())) {
                values.push(MetadataValue {
                    field,
                    value: value.to_owned(),
                    normalized_value,
                });
            }
        }
        let stamp = PreviewStamp {
            url_sha256: archive_digest(&route.url),
            site: route.site,
            revision: route.revision,
            capture_bytes,
            capture_sha256,
            parser: parsed.fingerprint.clone(),
        };
        Ok((
            MetadataPreview {
                page_id,
                parser: parsed.fingerprint,
                values,
            },
            stamp,
        ))
    }
}

fn archive_parser<'a>(
    registry: &'a ScraperRegistry,
    route: &ArchivedTorrentRoute,
) -> Result<(&'a str, ArchivedPageParser<'a>), MetadataPreviewError> {
    use MetadataPreviewError as Error;
    let scraper = registry
        .scraper_for_url(&route.url)
        .ok_or(Error::ParserUnavailable)?;
    let extension = scraper.extension_id().ok_or(Error::ParserUnavailable)?;
    if scraper.site_key() != route.site {
        return Err(Error::SiteMismatch);
    }
    if scraper.classify_url(&route.url) != PageKind::Content {
        return Err(Error::Replay(ArchiveReplayError::WrongOperation));
    }
    Ok((
        extension,
        scraper
            .archived_page_parser()
            .ok_or(Error::UnsupportedParser)?,
    ))
}

pub(crate) fn archive_digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
