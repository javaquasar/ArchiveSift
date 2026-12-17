use std::cmp::{Ordering, Reverse};
use std::fs;
use std::path::Path;

use archive_sift::{
    db::Database,
    models::{MetadataAttribute, RatingSort, ScrapedImage, ScrapedItem, TorrentQuery},
    AppResult,
};
use rusqlite::{params, Connection};

const MAGNET: &str = "magnet:?xt=urn:btih:0123456789012345678901234567890123456789";
const TORRENT: &[u8] = b"d4:infod6:lengthi1e4:name11:example.mp412:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee";

pub struct Card {
    pub id: i64,
    pub minute: u8,
    rating: Option<u8>,
    downloaded: bool,
    recorded_torrent: bool,
    available_torrent: bool,
    release_year: u16,
    item: ScrapedItem,
}

fn attribute(kind: &str, value: impl Into<String>) -> MetadataAttribute {
    MetadataAttribute {
        kind: kind.into(),
        label: kind.into(),
        value: value.into(),
        source_url: None,
        is_female: None,
    }
}

// A fixed integer mixer keeps fixture distributions repeatable across platforms.
fn mix(value: u64) -> u64 {
    let value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    let value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
    value ^ (value >> 31)
}

pub fn seed_library(
    db: &Database,
    path: &Path,
    storage: &Path,
    seed: u64,
    cards: usize,
    images_per_card: usize,
) -> AppResult<Vec<Card>> {
    db.initialize()?;
    fs::create_dir_all(storage)?;
    let mut records = Vec::with_capacity(cards);
    for number in 0..cards {
        let sample = mix(seed.wrapping_add(number as u64));
        let mut title = format!("Example release {number}");
        if number % 19 == 0 {
            title.push_str(" selective-nebula");
        }
        if number % 13 == 0 {
            title.push_str(" \"quoted phrase\" 夜景");
        }
        let mut attributes = vec![
            attribute("content_title", format!("Catalog title {number}")),
            attribute("studio", if number % 2 == 0 { "Example Studio" } else { "Second Studio" }),
            attribute("actor", ["Ada Stone", "Élodie Gram", "Alex Reed"][(sample % 3) as usize]),
            attribute("tag", "Documentary"),
            attribute("category", if number % 3 == 0 { "Short" } else { "Feature" }),
            attribute("description", format!(
                "Common-catalog entry {number}. The first paragraph describes a fictional journey.\n\nThe second paragraph describes the setting and edition."
            )),
            attribute("magnet", MAGNET),
        ];
        if number % 4 == 0 {
            // A duplicate and a second actor test distinct terms and intersections.
            attributes.extend(["Mira Vale", "Mira Vale"].map(|name| attribute("actor", name)));
        }
        if number % 23 == 0 {
            attributes.push(attribute("actor", "Quincy Nebula"));
        }
        if number % 5 == 0 {
            attributes.push(attribute("genre", "Travel"));
        }
        if number % 11 == 0 {
            attributes.push(attribute("tag", "split"));
            attributes.push(attribute("category", "across"));
        }
        if number % 31 == 0 {
            attributes.push(attribute("tag", "split across"));
        }
        let release_year = if number % 5 == 0 {
            attributes.push(attribute("date", "2016-01-02"));
            attributes.push(attribute("production_date", "2024-06-07"));
            2024
        } else {
            let year = 2010 + (sample % 16) as u16;
            attributes.push(attribute("production_date", "Unknown"));
            attributes.push(attribute("release_date", format!("{year}-07-08")));
            year
        };
        let image_count = if number == 2 { 0 } else { images_per_card };
        let item = ScrapedItem {
            site_key: format!("example-{}", number % 2),
            page_url: format!("https://example.test/release/{number}/"),
            title,
            raw_html: String::new(),
            images: (0..image_count)
                .map(|index| {
                    let owner = if number < 2 && index == 0 { 0 } else { number };
                    ScrapedImage {
                        source_url: format!("https://example.test/image/{owner}/{index}.jpg"),
                        preview_url: None,
                        alt_text: None,
                        width: None,
                        height: None,
                        sort_order: index as i64,
                        local_file_path: None,
                    }
                })
                .collect(),
            attributes,
        };
        let id = db.upsert_scraped_item(&item)?.page_id;
        let recorded_torrent = number % 4 != 0;
        let available_torrent = recorded_torrent && number % 11 != 0;
        if recorded_torrent {
            let filename = format!("{number}.torrent");
            if available_torrent {
                fs::write(storage.join(&filename), TORRENT)?;
            }
            db.save_page_attachment(
                id,
                &format!("https://example.test/files/{filename}"),
                &filename,
                &filename,
            )?;
        }
        let minute = if number < 50 { 20 } else { (sample % 21) as u8 };
        let rating = match number % 10 {
            0 => None,
            1 => Some(1),
            2 => Some(2),
            4 => Some(4),
            5 => Some(5),
            _ => Some(3),
        };
        records.push(Card {
            id,
            minute,
            rating,
            downloaded: (sample & 4) != 0,
            recorded_torrent,
            available_torrent,
            release_year,
            item,
        });
    }

    // Set deterministic timestamps and user choices without relying on search.
    let mut connection = Connection::open(path)?;
    let transaction = connection.transaction()?;
    {
        let mut page = transaction
            .prepare("UPDATE source_pages SET scraped_at = ?2, user_rating = ?3 WHERE id = ?1")?;
        let mut torrent = transaction
            .prepare("UPDATE torrent_cards SET is_downloaded = ?2 WHERE page_id = ?1")?;
        for row in &records {
            page.execute(params![
                row.id,
                format!("2025-01-02 12:{:02}:00", row.minute),
                row.rating
            ])?;
            torrent.execute(params![row.id, row.downloaded])?;
        }
    }
    transaction.commit()?;
    Ok(records)
}

fn field<'a>(card: &'a Card, kind: &'a str) -> impl Iterator<Item = &'a str> {
    card.item
        .attributes
        .iter()
        .filter(move |attribute| attribute.kind == kind)
        .map(|attribute| attribute.value.as_str())
}

// The expected result comes from generated records and Rust comparisons only.
// This reference covers the filters exercised by S1 and the benchmark.
pub fn reference_ids(
    records: &[Card],
    query: &TorrentQuery,
    check_files: bool,
) -> (Vec<i64>, usize) {
    assert!(query.creators.is_empty() && query.filename.is_empty() && query.video.is_empty());
    let text = query.text.trim().to_ascii_lowercase();
    let title = query.title.trim().to_lowercase();
    let studio = query.studio.trim().to_ascii_lowercase();
    let years = query.year.trim();
    let years = (!years.is_empty()).then(|| {
        let (from, to) = years.split_once(['-', '–', '—']).unwrap_or((years, years));
        (
            from.trim().parse::<u16>().unwrap(),
            to.trim().parse::<u16>().unwrap(),
        )
    });
    let mut matches: Vec<_> = records
        .iter()
        .filter(|card| {
            if query
                .rating
                .minimum
                .is_some_and(|minimum| card.rating < Some(minimum))
                || (query.not_downloaded_only && card.downloaded)
                || (query.missing_torrent
                    && if check_files {
                        card.available_torrent
                    } else {
                        card.recorded_torrent
                    })
                || (!query.site_key.trim().is_empty()
                    && card.item.site_key != query.site_key.trim())
                || years.is_some_and(|(from, to)| !(from..=to).contains(&card.release_year))
            {
                return false;
            }
            let text_matches = text.is_empty()
                || card.item.title.to_ascii_lowercase().contains(&text)
                || card
                    .item
                    .attributes
                    .iter()
                    .any(|a| a.value.trim().to_ascii_lowercase().contains(&text));
            let title_matches = title.is_empty()
                || card.item.title.to_lowercase().contains(&title)
                || field(card, "content_title").any(|value| value.to_lowercase().contains(&title));
            let studio_matches = studio.is_empty()
                || field(card, "studio").any(|value| value.eq_ignore_ascii_case(&studio));
            let actor_matches = query
                .actors
                .iter()
                .map(|name| name.trim().to_lowercase())
                .filter(|name| !name.is_empty())
                .all(|name| field(card, "actor").any(|value| value.to_lowercase().contains(&name)));
            let genre_kind = if field(card, "genre").any(|value| !value.trim().is_empty()) {
                "genre"
            } else {
                "tag"
            };
            let facets_match = [
                ("tag", &query.tags),
                ("category", &query.categories),
                (genre_kind, &query.genres),
            ]
            .into_iter()
            .all(|(kind, terms)| {
                terms
                    .iter()
                    .map(|value| value.trim().to_lowercase())
                    .filter(|value| !value.is_empty())
                    .all(|term| field(card, kind).any(|value| value.to_lowercase() == term))
            });
            text_matches && title_matches && studio_matches && actor_matches && facets_match
        })
        .collect();
    matches.sort_by(|left, right| {
        let rating = match query.rating.sort {
            RatingSort::Newest => Ordering::Equal,
            RatingSort::Highest => right.rating.cmp(&left.rating),
            RatingSort::Lowest => left.rating.unwrap_or(6).cmp(&right.rating.unwrap_or(6)),
        };
        rating.then_with(|| Reverse((left.minute, left.id)).cmp(&Reverse((right.minute, right.id))))
    });
    let total = matches.len();
    (
        matches
            .into_iter()
            .skip(query.offset)
            .take(40)
            .map(|row| row.id)
            .collect(),
        total,
    )
}
