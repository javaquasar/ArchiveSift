//! Repeatable torrent search measurements on a disposable, generated library.
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use archive_sift::{
    db::{search_benchmark, Database},
    models::{RatingOptions, RatingSort, TorrentQuery},
    AppResult,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

#[path = "../tests/support/search_fixture.rs"]
mod search_fixture;

#[derive(Serialize)]
struct Options {
    seed: u64,
    cards: usize,
    images_per_card: usize,
    iterations: usize,
}

impl Options {
    fn parse(args: impl IntoIterator<Item = String>) -> AppResult<Self> {
        let mut options = Self {
            seed: 42,
            cards: 10_000,
            images_per_card: 8,
            iterations: 30,
        };
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let value = args
                .next()
                .ok_or_else(|| format!("Missing value for {flag}"))?;
            match flag.as_str() {
                "--seed" => options.seed = value.parse()?,
                "--cards" => options.cards = value.parse()?,
                "--images-per-card" => options.images_per_card = value.parse()?,
                "--iterations" => options.iterations = value.parse()?,
                _ => return Err(format!("Unknown option {flag}").into()),
            }
        }
        if options.cards == 0 || options.iterations == 0 {
            return Err("Both --cards and --iterations must be greater than zero".into());
        }
        Ok(options)
    }
}

#[derive(Serialize)]
struct Timings {
    first_ms: f64,
    warm_p50_ms: f64,
    warm_p95_ms: f64,
}

fn measure<T>(
    path: &Path,
    iterations: usize,
    expected: &(Vec<i64>, usize),
    query: impl Fn(&Database) -> AppResult<T>,
    projection: impl Fn(T) -> (Vec<i64>, usize),
) -> AppResult<Timings> {
    let db = search_benchmark::fresh_database(path);
    let run = || -> AppResult<f64> {
        let started = Instant::now();
        let result = query(&db)?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        if projection(result) != *expected {
            return Err("Search differs from the generated reference IDs or total".into());
        }
        Ok(elapsed_ms)
    };
    let first_ms = run()?;
    let mut warm = (0..iterations)
        .map(|_| run())
        .collect::<AppResult<Vec<_>>>()?;
    warm.sort_unstable_by(f64::total_cmp);
    let percentile = |percentage: usize| warm[(warm.len() * percentage).div_ceil(100) - 1];
    Ok(Timings {
        first_ms,
        warm_p50_ms: percentile(50),
        warm_p95_ms: percentile(95),
    })
}

fn workloads(empty_offset: usize) -> Vec<(&'static str, TorrentQuery)> {
    let text = |value: &str| TorrentQuery {
        text: value.into(),
        ..Default::default()
    };
    let actors = |names: &[&str]| TorrentQuery {
        actors: names.iter().map(|name| name.to_string()).collect(),
        ..Default::default()
    };
    let rating = |sort| RatingOptions {
        sort,
        minimum: None,
    };
    vec![
        ("newest", TorrentQuery::default()),
        (
            "late_page",
            TorrentQuery {
                offset: 4_000,
                ..Default::default()
            },
        ),
        (
            "beyond_end",
            TorrentQuery {
                offset: empty_offset,
                ..Default::default()
            },
        ),
        ("selective_text", text("selective-nebula")),
        ("common_text", text("common-catalog")),
        ("absent_text", text("absent-token")),
        ("short_text", text("x")),
        ("quoted_text", text("\"quoted phrase\"")),
        ("unicode_text", text("夜景")),
        ("short_actor", actors(&["a"])),
        ("rare_actor", actors(&["Quincy Nebula"])),
        ("two_actors", actors(&["mira", "ÉLODIE"])),
        (
            "highest_rating",
            TorrentQuery {
                rating: rating(RatingSort::Highest),
                ..Default::default()
            },
        ),
        (
            "lowest_rating",
            TorrentQuery {
                rating: rating(RatingSort::Lowest),
                ..Default::default()
            },
        ),
        (
            "filtered_text",
            TorrentQuery {
                not_downloaded_only: true,
                rating: RatingOptions {
                    sort: RatingSort::Highest,
                    minimum: Some(4),
                },
                ..text("common-catalog")
            },
        ),
        (
            "missing_file_and_unmarked",
            TorrentQuery {
                missing_torrent: true,
                not_downloaded_only: true,
                ..Default::default()
            },
        ),
    ]
}

fn reopen_in_child(path: &Path) -> AppResult<f64> {
    let result = Command::new(std::env::current_exe()?)
        .arg("--reopen-initialize")
        .arg(path)
        .output()?;
    std::io::stderr().write_all(&result.stderr)?;
    if !result.status.success() {
        return Err(format!("Startup check exited with {}", result.status).into());
    }
    Ok(std::str::from_utf8(&result.stdout)?.trim().parse()?)
}

fn main() -> AppResult<()> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some("--reopen-initialize".as_ref()) {
        let path = PathBuf::from(args.next().ok_or("Missing benchmark library path")?);
        let db = search_benchmark::fresh_database(&path);
        let started = Instant::now();
        db.initialize()?;
        println!("{}", started.elapsed().as_secs_f64() * 1000.0);
        return Ok(());
    }
    if first.as_deref() == Some("--help".as_ref()) {
        eprintln!(
            "search_benchmark [--seed 42] [--cards 10000] [--images-per-card 8] [--iterations 30]"
        );
        return Ok(());
    }
    let options = Options::parse(
        first
            .into_iter()
            .chain(args)
            .map(|arg| arg.to_string_lossy().into_owned()),
    )?;
    let root = tempfile::tempdir()?;
    let path = root.path().join("library.sqlite3");
    let storage = root.path().join("files");
    eprintln!("Generating {} torrent cards", options.cards);
    let setup = Instant::now();
    let records = search_fixture::seed_library(
        &search_benchmark::fresh_database(&path),
        &path,
        &storage,
        options.seed,
        options.cards,
        options.images_per_card,
    )?;
    let setup_ms = setup.elapsed().as_secs_f64() * 1000.0;
    let reopen_initialize_ms = reopen_in_child(&path)?;

    let mut results = Vec::new();
    for (name, query) in workloads(options.cards.saturating_add(100)) {
        eprintln!("Measuring {name}");
        let expected = search_fixture::reference_ids(&records, &query, true);
        let selection = measure(
            &path,
            options.iterations,
            &expected,
            |db| search_benchmark::select(db, &query, &storage),
            |result| result,
        )
        .map_err(|error| format!("{name} selection: {error}"))?;
        let summary = measure(
            &path,
            options.iterations,
            &expected,
            |db| search_benchmark::summaries(db, &query, &storage),
            |page| {
                (
                    page.cards.into_iter().map(|card| card.page_id).collect(),
                    page.total,
                )
            },
        )
        .map_err(|error| format!("{name} summaries: {error}"))?;
        let plan =
            search_benchmark::explain(&search_benchmark::fresh_database(&path), &query, &storage)?;
        let mut hash = Sha256::new();
        for id in &expected.0 {
            hash.update(id.to_le_bytes());
        }
        results.push(serde_json::json!({
            "name": name,
            "offset": query.offset,
            "ids_and_total_match_reference": true,
            "total": expected.1,
            "returned_cards": expected.0.len(),
            "ordered_ids_sha256": format!("{:x}", hash.finalize()),
            "selection": selection,
            "summary": summary,
            "query_plan": plan,
        }));
    }
    println!(
        "{}",
        serde_json::json!({
            "schema": 1,
            "profile": if cfg!(debug_assertions) { "dev" } else { "release" },
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "sqlite_version": rusqlite::version(),
            "cache_conditions": "Fresh read pool for each first query. Fixture creation and earlier workloads may warm the OS filesystem cache.",
            "options": options,
            "setup_ms": setup_ms,
            "reopen_initialize_ms": reopen_initialize_ms,
            "workloads": results,
        })
    );
    Ok(())
}
