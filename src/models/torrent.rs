use super::{MetadataAttribute, RatingOptions};
use std::collections::BTreeMap;

pub(crate) const TORRENT_UNAVAILABLE_NOTICE: &str = "Torrent unavailable";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TorrentQuery {
    pub text: String,
    pub title: String,
    pub filename: String,
    pub video: String,
    pub site_key: String,
    pub studio: String,
    pub actors: Vec<String>,
    pub creators: Vec<String>,
    pub tags: Vec<String>,
    pub genres: Vec<String>,
    pub categories: Vec<String>,
    pub year: String,
    pub missing_torrent: bool,
    pub not_downloaded_only: bool,
    pub rating: RatingOptions,
    pub offset: usize,
}

pub(crate) const TORRENT_VIDEO_FIELDS: [(&str, &str); 7] = [
    ("resolution", "Resolution"),
    ("quality", "Video quality"),
    ("video_format", "Container"),
    ("video_codec", "Video codec"),
    ("audio_codec", "Audio codec"),
    ("video_details", "Video"),
    ("audio_details", "Audio"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TorrentFacet {
    Studio,
    Tag,
    Genre,
}

impl TorrentFacet {
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Studio => "studio",
            Self::Tag => "tag",
            Self::Genre => "genre",
        }
    }
}

pub(crate) fn torrent_year_bounds(value: &str) -> Result<Option<(&str, &str)>, &'static str> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let (from, to) = value.split_once(['-', '–', '—']).unwrap_or((value, value));
    let (from, to) = (from.trim(), to.trim());
    let valid = |year: &str| {
        year.len() == 4 && !year.starts_with('0') && year.bytes().all(|byte| byte.is_ascii_digit())
    };
    if !valid(from) || !valid(to) {
        return Err("Enter a four-digit year or range, for example 2020–2025.");
    }
    if from > to {
        return Err("The first year must be earlier than or equal to the last year.");
    }
    Ok(Some((from, to)))
}

#[derive(Clone, Debug)]
pub struct TorrentImage {
    pub image_id: i64,
    pub source_url: String,
    pub local_file_path: Option<String>,
    pub thumbnail_path: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TorrentAttachment {
    pub source_url: String,
    pub filename: String,
    pub local_file_path: String,
    pub contents: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct TorrentCard {
    pub page_id: i64,
    pub rating: Option<u8>,
    pub is_downloaded: bool,
    pub site_key: String,
    pub page_url: String,
    pub title: String,
    pub primary_studio: String,
    pub primary_image_id: Option<i64>,
    pub directory: Option<String>,
    pub folder_name: Option<String>,
    pub revision: i64,
    pub attributes: Vec<MetadataAttribute>,
    pub images: Vec<TorrentImage>,
    pub attachments: Vec<TorrentAttachment>,
}

impl TorrentCard {
    pub(crate) fn has_downloaded_torrent(&self, root: &std::path::Path) -> bool {
        self.attachments.iter().any(|attachment| {
            crate::fs::torrent::is_torrent_file(&attachment.filename)
                && crate::fs::torrent::local_torrent_file_exists(root, &attachment.local_file_path)
        })
    }

    pub fn directory_name(&self) -> Option<&str> {
        self.directory.as_deref()?.rsplit(['/', '\\']).next()
    }

    pub fn primary_image(&self) -> Option<&TorrentImage> {
        self.images
            .iter()
            .find(|image| Some(image.image_id) == self.primary_image_id)
            .or_else(|| self.images.first())
    }

    pub fn values(&self, kind: &str) -> Vec<String> {
        self.attributes
            .iter()
            .filter(|a| a.kind == kind)
            .map(|a| a.value.clone())
            .collect()
    }

    pub fn value(&self, kind: &str) -> &str {
        self.attributes
            .iter()
            .find(|a| a.kind == kind && !a.value.trim().is_empty())
            .map_or("", |attribute| attribute.value.as_str())
    }

    pub fn content_title(&self) -> &str {
        match self.value("content_title") {
            "" => &self.title,
            title => title,
        }
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TorrentField {
    Title,
    Release,
    Duration,
    OriginalLanguage,
    TranslationLanguage,
    Series,
    Episode,
    StudioCode,
}

impl TorrentField {
    pub const ALL: [Self; 8] = [
        Self::Title,
        Self::Release,
        Self::Duration,
        Self::OriginalLanguage,
        Self::TranslationLanguage,
        Self::Series,
        Self::Episode,
        Self::StudioCode,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Title => "Catalog title",
            Self::Release => "Release date / year",
            Self::Duration => "Duration",
            Self::OriginalLanguage => "Original language",
            Self::TranslationLanguage => "Translation language",
            Self::Series => "Series",
            Self::Episode => "Part / episode",
            Self::StudioCode => "Studio code",
        }
    }

    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Title => "content_title",
            Self::Release => "date",
            Self::Duration => "duration",
            Self::OriginalLanguage => "language",
            Self::TranslationLanguage => "translation_language",
            Self::Series => "series",
            Self::Episode => "episode",
            Self::StudioCode => "studio_code",
        }
    }

    pub fn value(self, card: &TorrentCard) -> &str {
        match self {
            Self::Release => crate::fs::torrent::production_date(&card.attributes)
                .or_else(|| {
                    crate::fs::torrent::RELEASE_DATE_KINDS
                        .into_iter()
                        .map(|kind| card.value(kind))
                        .find(|value| !value.is_empty())
                })
                .unwrap_or_default(),
            _ => card.value(self.kind()),
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct TorrentEdit {
    pub primary_studio: String,
    #[serde(default)]
    pub folder_name: Option<String>,
    #[serde(default)]
    pub primary_image_id: Option<i64>,
    pub studios: Vec<String>,
    pub tags: Vec<String>,
    pub categories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actors: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directors: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_description: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<TorrentField, String>,
    #[serde(default)]
    pub regenerate_folder: bool,
}

impl From<&TorrentCard> for TorrentEdit {
    fn from(card: &TorrentCard) -> Self {
        Self {
            primary_studio: card.primary_studio.clone(),
            folder_name: card.folder_name.clone(),
            primary_image_id: card.primary_image_id,
            studios: card.values("studio"),
            tags: card.values("tag"),
            categories: card.values("category"),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug)]
pub struct TorrentPage {
    pub cards: Vec<TorrentCard>,
    pub total: usize,
}

#[derive(Clone, Debug)]
pub struct TorrentSummary {
    pub page_id: i64,
    pub rating: Option<u8>,
    pub is_downloaded: bool,
    pub page_url: String,
    pub site_key: String,
    pub primary_studio: String,
    pub content_title: String,
    pub image_count: usize,
    pub attachment_count: usize,
}

#[derive(Clone, Debug)]
pub struct TorrentSummaryPage {
    pub cards: Vec<TorrentSummary>,
    pub total: usize,
}
