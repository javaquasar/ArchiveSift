# ArchiveSift 0.3.0 — faster search, metadata refresh and public APIs

| Item | Value |
| --- | --- |
| Stage | In progress |
| Target | **0.3.0 proposed** for the desktop host and its MCP adapter |
| Source baseline | Host 0.2.0 at `175047092b8f9a62a3963a87d34de3cc2383a059` |
| Next task | R1, verify and package the release candidate |
| Companion documents | [Verification runbook](VERIFICATION.md) · [Release index](../README.md) · [Contributing](../../../CONTRIBUTING.md) |

## What should change for users

- Search should return the same ordered torrent results faster, including on
  later pages. Short image searches should treat `%` and `_` literally.
- A user should be able to run an updated parser against saved torrent pages,
  inspect the proposed additions, and fill missing credits in a batch. A restart
  should leave the batch resumable.
- A local client should be able to use the same rating and download filters as
  the desktop. A separately enabled permission should allow setting a rating
  or a manual download mark.
- A developer should be able to run the default tests on a machine with any
  installed extensions and reproduce search measurements on generated data.

The proposed scope targets the public host. Keep scraper SDK/WIT v1, the package
format and existing queue semantics compatible. The first refresh workflow covers
stored HTML and four metadata fields. Live re-fetch, bulk MCP mutations and a
general rewrite of the UI or database layer are follow-up work. Extract only
the modules needed by the tasks below.

## How to execute this plan

Start at the public repository root. Read the [baseline procedure](VERIFICATION.md#baseline)
before editing. Compare the working tree with the recorded base. Some local
checkouts contain additional browser-import, image-viewer or CI work. Inspect
the branch being implemented and keep those changes independently reviewable.
Each row below is a proposed commit or small sequence of commits. Paths and
symbols marked **new** describe work to create.

| Done | ID | Change | Depends on | Verification |
| --- | --- | --- | --- | --- |
| [x] | [T1](#t1) | Isolate UI and queue tests | Baseline | [T1](VERIFICATION.md#t1) |
| [x] | [S1](#s1) | Establish the search reference and fix literal queries | T1 | [S1](VERIFICATION.md#s1) |
| [x] | [S2](#s2) | Optimize torrent selection and actor filters | S1 | [S2](VERIFICATION.md#s2) |
| [x] | [D1](#d1) | Avoid repeated legacy discovery at startup | T1 | [D1](VERIFICATION.md#d1) |
| [x] | [M1](#m1) | Replay archived pages through the installed parser | T1 | [M1](VERIFICATION.md#m1) |
| [x] | [M2](#m2) | Persist previews and apply missing fields safely | M1, D1, S2 | [M2](VERIFICATION.md#m2) |
| [x] | [M3](#m3) | Add review, progress, stop and resume to the UI | M2, S2 | [M3](VERIFICATION.md#m3) |
| [x] | [A1](#a1) | Share the Rust search and edit operations | S2 | [A1](VERIFICATION.md#a1) |
| [x] | [A2](#a2) | Expose search filters and results through MCP | A1 | [A2](VERIFICATION.md#a2) |
| [x] | [A3](#a3) | Add two opt-in MCP edits and refresh open views | A2, M3 | [A3](VERIFICATION.md#a3) |
| [ ] | [R1](#r1) | Verify, document and package the candidate | All above | [R1](VERIFICATION.md#r1) |

For each row, reproduce the old behavior, add the targeted test, make the
smallest change that passes, then run its verification cases. Record the SHA,
commands and result in the [evidence table](VERIFICATION.md#evidence). Update
this table and the [handoff](#handoff) before moving to the next task.

## T1

### Isolate UI and queue tests from installed extensions

**Why.** The test branch of `UrlQueueService::try_new` uses a temporary queue
but still calls `ScraperRegistry::with_all_scrapers`. `StartupData::prepare`
also configures the global registry. Its first use discovers installed
extensions and may compile Wasm. A temporary SQLite file alone does not isolate
a UI test.

1. In [url_queue.rs](../../../src/services/url_queue.rs), keep the fallible
   `Self::open` call in the test branch of `try_new` and pass
   `ScraperRegistry::with_public_scrapers()`. In ordinary fixtures use
   `with_registry_and_queue_path` with a temporary path and that same registry.
   Give tests that require extensions a fixture registry built with
   `with_extensions_from`.
2. In [egui_ui/mod.rs](../../../src/ui/egui_ui/mod.rs), separate construction of
   `StartupData` from selection of the production registry. Let `test_app` pass
   a test-scoped `RegistryProvider` through startup, queue and source selectors.
   Audit lookups in `app_window.rs`, `extensions_manager.rs` and
   `account_settings.rs`. Production startup still uses the shared live provider
   so plugin reloads affect subsequent jobs.
3. Keep the two source-selector tests deterministic. Move installed-extension
   discovery into its own process with an explicit fixture directory. Set
   `ARCHIVESIFT_PLUGIN_DIR` on the child before launch. Avoid changing process
   environment or resetting a shared `OnceLock` from parallel tests.
4. Update [the test launcher](../../../scripts/test_extensions.py) and
   [CI](../../../.github/workflows/ci.yml) to supply disposable plugin directories
   for general tests. Keep explicit installed-demo, manager and process tests.
   Check the direct Cargo entry point as well as the launcher.

**Done when** changing the developer's installed plugins cannot change default
test results. An explicit discovery test still exercises a genuine packaged parser.

## S1

### Make search behavior measurable and fix literal short queries

1. Extend [search_optimizations.rs](../../../tests/search_optimizations.rs)
   with an independent reference for torrent selection. Capture the current
   predicate semantics, total and ordered IDs before changing the implementation.
   Comparing the full and lightweight APIs alone misses bugs in their shared
   `torrent_search_ids` helper.
2. In [db/mod.rs](../../../src/db/mod.rs), update the one- and two-character
   paths of `search_images_page_internal` and `suggest_attribute_values`.
   Use bound literals with `instr` and equivalent existing case folding, or
   escape the escape character, `%` and `_` before binding a `LIKE ... ESCAPE`
   pattern. Preserve prefix-first suggestions, deduplication and the existing
   trigram path for longer input. Cover both page and image attributes.
3. Add **new** `examples/search_benchmark.rs` and a small shared synthetic
   fixture builder usable from tests and the example. Follow the output pattern
   of [extension_benchmark.rs](../../../examples/extension_benchmark.rs).
   Emit machine-readable timing and correctness data. Use the opt-in
   `search-benchmark` feature for the selection and query-plan hooks.
   Define the baseline commit after adding this harness and before S2. Use
   the same fixture, workloads and JSON fields on both sides of the comparison.

**Done when** the reference covers totals, page order, shared images and literal
queries. A fresh checkout can reproduce the [benchmark](VERIFICATION.md#benchmark)
using generated data alone.

## S2

### Reduce repeated work in torrent search

**S1 baseline.** Torrent search ran the same filter for `COUNT(*)` and for the
40 ordered IDs. The actor predicate ran an attribute lookup per card. Both
card queries shared this selection. The new SQL lives in
[torrents/search.rs](../../../src/db/torrents/search.rs).

1. Keep `with_torrent_search` as the builder for bound filters, root-aware
   attachment checks and cancellation. Extract the page-selection SQL into
   **new** `src/db/torrents/search.rs` if needed. Keep `visit_missing_torrent_batches`
   on its existing bounded iteration path.
2. For expensive filters, evaluate one materialized set of matching page IDs,
   timestamps and ratings. Compute the total and ordered slice from that set
   within one statement. A left join from the single total row to the page
   preserves the total when the offset is beyond the end. Decode a null page
   ID as an empty page. Apply the same explicit order inside the slice and in
   the final result. Bind the offset and validate its conversion to SQLite.
3. Keep the cheap path for simple queries if the benchmark favors it. Preserve
   `page_rating_order`, unrated-last ordering for either rating direction,
   `scraped_at DESC, id DESC` ties and the 40-card limit. Keep a consistent read
   snapshot through ID selection and hydration so concurrent edits cannot
   produce partially updated summaries. Finish legacy filename indexing before
   opening the read snapshot. Register cancellation for the lifetime of the read.
4. Compare the correlated actor filter with selecting matching `attributes`
   first and joining `page_attributes` via `idx_page_attributes_attribute_id`.
   Preserve substring matching, Unicode folding and the intersection of several
   actor terms. Use a separate predicate per term. Test short, broad names
   before choosing when to switch.
5. Evaluate `page_search_fts` for text and `attribute_search_fts` for actor
   candidates of at least three characters. Quote literals with `fts_literal`,
   then run the original predicate against candidates to remove cross-field
   matches. Prove candidate completeness for normalization and old libraries.
   A recheck cannot recover omitted IDs. Fall back to the reference path when
   completeness or first-query performance is uncertain. Record a decision
   for each variant, including variants left out of the release.

**Done when** the [search cases and timing gates](VERIFICATION.md#s2) pass.
A slow or inaccurate optional FTS branch can be dropped independently of the
single-pass improvement.

## D1

### Run legacy torrent discovery only when needed

Before D1, [torrents::initialize](../../../src/db/torrents.rs) scanned for
legacy cards on each process's first initialization of a library. The
process cache in [db/mod.rs](../../../src/db/mod.rs) covered later calls
from the same process.

1. Separate table, column and index checks from historical data discovery.
   Remember whether `torrent_cards` existed before `CREATE TABLE IF NOT EXISTS`.
2. Use a new idempotent marker such as `torrent-discovery-v2` for a completed
   scan of attachment, magnet and unavailable-release cases. Check it in
   `app_schema_migrations` inside the migration transaction. Run the existing
   backfill once on upgrade or when the table had to be recreated. Record the
   marker last in the same transaction. Preserve explicit studios, paths,
   revisions, selected covers, ratings and download marks.
3. Verify that `after_scrape` and attachment-only persistence register new cards
   on the normal write paths. Fix any missing entry point before skipping
   repeated scans. Keep column upgrades independent of the marker. Retain the
   existing recovery path for interrupted file moves.

**Done when** fresh, legacy, already upgraded and rebuilt databases produce the
same cards. A second process can open the upgraded library without repeating
the historical scan.

## M1

### Parse a saved page with the installed extension

**User contract.** The first version supports torrent cards with archived HTML
and an enabled Wasm content route for the same site. The preview reads local
data only. It must work without a configured download destination.

1. Use [the metadata refresh service](../../../src/services/metadata_refresh.rs),
   exported from [services/mod.rs](../../../src/services/mod.rs). Use
   [RegistryProvider::for_job](../../../src/scraper/mod.rs) to obtain the
   active registry and its effective settings together. Resolve each stored URL,
   check the content route and site, and capture the parser ID, version,
   module digest and a fingerprint of relevant non-secret settings. Use an
   installed registry snapshot throughout one preview.
2. The [archive replay capability](../../../src/scraper/extensions/archived_page.rs)
   borrows the active component. Other adapters use the default unsupported
   result. Replay uses the configured state, action-size, step, timeout and
   Wasm limits with the existing v1 WIT and JSON request shapes.
3. Accept archived HTML only for the matching initial page GET. Deliver it as
   the content response with the stored URL, preserving the parser continuation.
   Check the stored size before loading a large body and enforce the manifest
   budget again before execution. Stop with `needs_live_fetch` on any additional
   fetch. Return explicit outcomes for missing HTML, an unavailable or
   unsupported parser, a mismatched URL, wrong operation, limits and parse errors.
   Route replay around the HTTP broker, image resolution and attachment writes.
4. Read only the selected kinds from the returned attributes. Start with
   `actor`, `director`, `tag` and `category`, with only `actor` initially checked.
   Trim values, discard blanks and deduplicate by the database's existing
   normalized key. Preserve the parser's display spelling for new entries.
   Keep results separate from `ScrapedItem` persistence. Ordinary
   [content downloads](../../../src/services/content_download.rs) also manage
   images, files and exports and have different side effects.

**Done when** the packaged demo component extracts known credits from a local
snapshot with zero outbound requests and zero catalog or file changes during
parsing. Unsupported cards have an actionable result and leave the batch usable.

## M2

### Review and apply a durable batch

Create **new** `src/db/metadata_refresh.rs`, registered under
[db/mod.rs](../../../src/db/mod.rs). Keep SQL and transaction ownership here.
The service owns selection, parsing, user decisions and progress.

#### Selection and state

- Accept explicit page IDs or all matches of the **applied** torrent filters.
  Snapshot the distinct matching IDs once, across all pages, independently of
  the current offset. Reuse S2's predicate builder. Keep the snapshot fixed
  even if a successful update changes which cards match.
- Add library-local `metadata_refresh_jobs` and `metadata_refresh_items` tables
  through transactional, repeatable initialization. A job stores its ID,
  selected fields, phase and timestamps. Items have a unique `(job_id,page_id)`,
  source identity, card revision, capture fingerprint, parser fingerprint,
  proposed additions, review choice, state and a bounded reason code.
  Index `(job_id,state,page_id)`. Store a digest of the page URL and HTML
  rather than another copy of the page. Store only reviewable metadata in the
  preview. A deleted page must remain reportable as missing.
- Process bounded batches, initially 32 IDs with one HTML body in flight per
  worker. Release database readers before invoking an extension. Persist preview
  decisions in the job tables only. No library metadata changes before **Apply**.
- Use job phases `previewing → review → applying → complete`. A stop request
  pauses at a card boundary and records the phase to resume. After restart,
  offer explicit resume or discard. Resume preview from pending items and
  apply only reviewed pending items. Persist an item outcome in the same
  transaction as its catalog change. A terminated worker must leave a retryable
  item or a committed result, never an ambiguous partial update.

#### Merge rules

| State at review or write time | Required action |
| --- | --- |
| Chosen field has effective values | Preserve the complete field and mark it filled |
| A removal override has an empty normalized key | Keep the entire field suppressed |
| A specific value was removed | Exclude that normalized value, even if the remaining field is empty |
| A matching global attribute exists | Reuse its ID and preserve its spelling, gender and source metadata |
| No valid values survive | Report unchanged or protected with the reason |
| Card, capture, parser or settings changed since preview | Report stale and require a new preview of that item |
| A scrape or move owns the card | Report busy and allow an explicit retry |
| User deselected the item or field | Skip it, including on resume |

#### Write boundary

1. Acquire the existing `try_content_lease` for the saved URL. Open a short
   immediate transaction per reviewed card. Recheck the page identity,
   `torrent_cards.revision`, capture fingerprint, pending `torrent_moves`,
   current effective values and [manual overrides](../../../src/db/torrents.rs).
   Check the active parser fingerprint before applying a preview, including on
   resume. Serialize plugin changes with apply or invalidate pending work when
   the registry changes.
2. Insert only approved, still-missing links into `page_attributes`. Resolve
   existing keys first because `upsert_attribute` can update shared values.
   Use the existing insert and index helpers for genuinely new attributes.
   Increment the card revision once per changed card and invoke
   `refresh_page_search_index` inside the transaction. Preserve user ratings,
   download marks, image associations, favorites, attachments, paths, original
   HTML and `description.txt`. Leave `scraped_at` intact.
3. Persist the outcome and commit. Roll back the entire card on failure,
   classify the error and keep other completed cards. Track counts from item
   states so retries cannot inflate totals. Discard removes job data only.
   Explain in the UI that committed changes survive **Stop** and **Discard**.

**Done when** an interrupted run resumes without duplicate changes, an edited
card is protected, and changed names are searchable immediately and after reopen.

## M3

### Expose the workflow in Search → Torrents

1. Add **Reparse metadata** to [TorrentLibraryUi](../../../src/ui/egui_ui/torrent_library.rs)
   for a selected card and all matching results. Show the scope, count,
   parser versions, selected fields and **Fill missing fields only** behavior.
   Add a **Missing actors** selection preset using effective linked values.
   Apply it before counting and paging the selection. Keep the preset local
   to this workflow so existing `TorrentQuery` struct literals remain valid.
2. Put review and progress state in **new** `src/ui/egui_ui/metadata_refresh.rs`.
   Use the existing background executor and repaint-aware delivery. Show
   per-card proposed values, exclusions and reasons. Let users remove rows or
   fields before confirming. Disable Apply when there are no eligible additions.
   Coalesce progress and page long result lists.
3. Handle **Stop**, **Resume**, **Retry failed** and **Discard** using durable
   item state. Recheck the library and generation when consuming messages.
   Cover tab changes and storage switching. Invalidate actor suggestions,
   visible metadata and affected result pages after commits. Preserve any open
   unsaved edit and flag revision conflicts before a later save.
4. Show a final report with total, changed, unchanged, skipped and failed
   cards plus counts of added values by field. Give every ID one terminal
   outcome. Explain how to retry unsupported or stale items.

**Done when** a user can preview a multi-page selection, exclude an item, stop,
reopen the same library and finish through the normal desktop UI.

## A1

### Define the shared Rust contract

Proposed public methods on `archive_sift::services::SearchService`. Each takes
`&self` and returns `Result<T, archive_sift::error::LibraryError>`. Introduce
the new error type alongside the existing `SearchServiceError` so downstream
exhaustive matches keep compiling.

| Method | Arguments after the receiver | Success type |
| --- | --- | --- |
| `search_torrent_summaries` | `query: &TorrentQuery`, `root: Option<&Path>`, `cancel: Option<&QueryCancellation>` | `TorrentSummaryPage` |
| `set_page_rating` | `page_id: i64`, `rating: Option<u8>` | `()` |
| `set_torrent_downloaded` | `page_id: i64`, `is_downloaded: bool` | `()` |

- Extend [SearchService](../../../src/services/search.rs) with a paged torrent
  summary operation accepting a `TorrentQuery`, storage context and cancellation.
  Keep [SearchQuery and SearchCursor](../../../src/models/mod.rs) and
  [TorrentQuery](../../../src/models/torrent.rs) as the common domain models.
  Route desktop and MCP reads through the same validated search implementation.
  Keep UI-specific move recovery, suggestions and selected-card loading outside
  the shared query. Supply the active storage root from both desktop and MCP.
  Document that `root: None` checks attachment records only, while a supplied
  root enables checks for a nonempty file. A missing configured root must
  yield the existing storage error for that filter. Preserve the MCP check
  for an existing library before any initializer could create a file.
- Document `Database::search_images` and its service wrapper as returning the
  first 500 items at most. Retain the signatures. Point callers needing more
  rows to `search_images_page` and `next_cursor` with a runnable Rust example.
  Preserve the 1–500 database page-size clamp and the 40-card torrent page.
- Expose service-level operations for setting a page rating and a torrent's
  manual download flag. Reuse `set_page_rating` and `set_torrent_downloaded`.
  Use explicit values for retry safety. A repeated request for the same value
  succeeds. A missing page or a non-torrent download target returns a typed error.
- Define typed validation, missing-item, busy, cancellation and persistence
  errors for the new entry points in [error.rs](../../../src/error.rs).
  Preserve existing `AppResult` callers with thin adapters. Validate minimum
  ratings and assigned ratings in 1–5. Use `None` for a cleared score.
  Classify zero affected rows in the database layer before converting to
  `AppResult`. Avoid matching error strings. Preserve detailed error sources
  internally and map them to bounded public responses. Route desktop writes
  in `start_set_page_rating` and `TorrentLibraryUi::set_downloaded` through
  these methods. Keep UI click-to-clear logic in the UI.

**Done when** external integration tests can call the new operations via the
crate's public imports and demonstrate the same filters, ordering and edit
results as the desktop.

## A2

### Bring MCP search up to date

Update [specs.rs](../../../src/agent_control/specs.rs) and
[agent_control/mod.rs](../../../src/agent_control/mod.rs) together. The current
adapter projects a cursor without its rating and builds default rating filters.
Use these proposed wire names consistently in schemas, Serde arguments, client
examples, UI mapping tests and [AGENT_CONTROL.md](../../AGENT_CONTROL.md).

| Tool | Optional input additions | Output additions |
| --- | --- | --- |
| `archivesift_search_images` | `min_rating`, `rating_sort` | `items[].rating` and the rated cursor below |
| `archivesift_search_torrents` | `min_rating`, `rating_sort`, `not_downloaded_only` | `items[].rating`, `items[].is_downloaded` |
| `archivesift_torrent_details` | Existing `page_id` | `rating`, `is_downloaded` |

- `min_rating` accepts integers 1–5. Omission includes unrated items.
  `rating_sort` is `newest` by default, or `highest` or `lowest`. Unrated rows
  sort last in both rating orders. Responses use JSON `null` for an unset score.
- `not_downloaded_only` defaults to false and checks the user's manual flag.
  `missing_torrent` continues checking for a usable local torrent file. Combine
  both filters with AND. Keep offset pagination and exact totals.
- Preserve the four-field image cursor for newest-first searches. For rating
  sorts add `rating_sort` and `page_rating` to the cursor, including explicit
  `null` when the last gallery is unrated. Validate presence before Serde turns
  an omitted value into `None`. Reject missing or mismatched sort context.
  Map the score into `SearchCursor.page_rating` and return the last emitted row's
  cursor. Keep page/image tie-breakers. A client starts a fresh search whenever
  it changes filters.
- Use the existing [schema validator](../../../crates/scraper-api/src/settings_schema.rs)
  with integer bounds 1–5 and a nullable integer type for `page_rating`.
  Enforce the cursor and sort combination in `ToolSpec::validate` before
  deserialization. Keep the MCP limit of 50 images per page.
- Keep existing unknown-field rejection, integer bounds, error codes, frame
  limits and response redaction. Verify both `tools/list` and `tools/call`
  through [the stdio adapter](../../../src/agent_control/adapter.rs).

Example arguments for `archivesift_search_torrents`

```json
{"actors":["Example Performer"],"min_rating":4,"rating_sort":"highest","not_downloaded_only":true,"offset":0}
```

**Done when** legacy requests still work and the UI and MCP return identical
ordered IDs and visible flags for equivalent searches on a fixed snapshot.

## A3

### Allow explicit single-item edits through MCP

Proposed permission model for the two new tools

| Tool | Required arguments | Success fields |
| --- | --- | --- |
| `archivesift_set_page_rating` | positive `page_id`, required `rating` of 1–5 or explicit `null` | `page_id`, `rating` |
| `archivesift_set_torrent_downloaded` | positive `page_id`, required boolean `is_downloaded` | `page_id`, `is_downloaded` |

1. Introduce a tool permission classification for read, queue/download and
   library edits. `AgentService::handle` currently gates every write on
   `allow_downloads`. Route each tool through its required grant. Preserve the
   public `read_only` property and existing activation callers. Advertise
   setters as idempotent and local. Keep request protocol v1 and the existing
   [wire error vocabulary](../../../src/agent_control/wire.rs). Generalize
   the permission message to match both write classes.
2. Add **Allow rating and download-mark edits** to
   [AgentAccessPanel](../../../src/ui/egui_ui/agent_access.rs), wire it through
   [UiCommand](../../../src/ui/mod.rs) and the desktop session, and expose
   `grants.library_edits` in `archivesift_status`. Default to off and reset
   on disable, rotation, restart or storage change. Keep grants session-local.
   Recheck authorization and library identity before dispatching each write.
3. Call A1's setters, then send a bounded, profile-scoped notification to the
   application and wake the UI. Coalesce or invalidate results on overflow.
   Update shared gallery stars and torrent summaries. Refresh affected sorted
   or filtered lists from the first page. Reject stale worker results and
   preserve unrelated drafts. A mark edit changes only the manual flag.
4. Update the two ten-tool assertions in [tests/agent_control.rs](../../../tests/agent_control.rs)
   to verify the exact set of twelve names, required fields and permissions.
   Exercise denial, grant, revocation and retries through the installed adapter.

**Done when** the two grants work independently, an old client can still use
the original ten tools, and a successful external edit becomes visible in an
already open search without restarting the application.

## R1

### Prepare the release candidate

1. Reconcile the proposed target with the release branch. Update the host
   package in [Cargo.toml](../../../Cargo.toml) and its matching
   [Cargo.lock](../../../Cargo.lock) entry. Review the lockfile diff for
   unrelated dependency changes. Verify the app version reported by MCP.
   A host version change can invalidate the Wasm disk cache. Include a first
   launch and a subsequent launch in the smoke run.
2. Update the [user guide](../../../README.md), [torrent guide](../../TORRENT_LIBRARY.md),
   [MCP guide](../../AGENT_CONTROL.md) and [extension architecture](../../EXTENSION_ARCHITECTURE.md).
   Create `NOTES.md` here from delivered behavior. Describe refresh limitations,
   manual overrides, literal search, upgrade, permissions and recovery.
3. Extend the existing Linux job to run the new integration targets and
   focused unit tests. Keep the Windows workspace suite and release binaries
   together. Verify the actual uploaded artifact contents and run the smoke
   test from an extracted candidate. Record the tested SHA and both platform
   results in [verification](VERIFICATION.md#r1).
4. Perform the rollback drill. Keep additive job tables readable across
   subsequent upgrades. A previous host may ignore suspended jobs. Confirmed
   metadata additions are ordinary catalog edits and survive binary rollback.
   For an exact pre-upgrade catalog use a consistent backup made before applying
   changes. Restore it only on a disposable copy during the drill.

Mark **Candidate** once the required checks pass. Publication is a separate
release action. On publication record the actual commit, artifact link and
date in the [index](../README.md) and notes.

## Handoff

- **Last verification** — A3 passed the stdio and headless desktop checks in
  the Windows working tree based on `8bdcfebd2fe846fec45286159d23a579f5f9480a`.
  The independent edit grant passed all four permission combinations. Committed
  ratings and download marks refreshed the active library. See the
  [A3 verification](VERIFICATION.md#a3-local-verification).
- **Next task** — start [R1](#r1) with the release candidate version, verification
  and packaging. Publication follows the candidate checks.
- **M3 follow-up** — the native desktop smoke remains pending. See the
  [M3 verification](VERIFICATION.md#m3-local-verification).
- **Scope decisions to record** — final host version, chosen S2 query paths
  and any deferred work with the reason and next milestone.
