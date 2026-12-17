# ArchiveSift 0.3.0 verification

Use this runbook with the [implementation plan](PLAN.md). Each heading matches
a task ID. Run commands from the public ArchiveSift repository root. Tests and
examples marked **new** are deliverables of their task. Run them after creating
the targets. Record results in [Evidence](#evidence).

## Baseline

Start with stable Rust, Cargo, rustfmt, Python 3 and the Wasm target described
in [CONTRIBUTING.md](../../../CONTRIBUTING.md). Use a temporary profile, a
disposable library and generated files. Prepare the real public process and
Wasm fixtures before running extension tests.

```text
git status --short --branch
git rev-parse HEAD
rustc -Vv
cargo -V
python --version
rustup target add wasm32-unknown-unknown
cargo fmt --all -- --check
python scripts/test_extensions.py --prepare-only
```

For a reproducible Windows baseline, run the following in a fresh PowerShell
session. The generated directory lives under the ignored build tree. Close
the session afterwards to clear its environment override.

```powershell
$fixtureRoot = Join-Path (Get-Location).Path ('target/test-profile-' + [guid]::NewGuid().ToString('N'))
$env:ARCHIVESIFT_PLUGIN_DIR = (New-Item -ItemType Directory -Path $fixtureRoot).FullName
cargo test --locked --workspace --jobs 1 --no-fail-fast
```

For Linux, run in a fresh shell after fixture preparation.

```sh
export ARCHIVESIFT_PLUGIN_DIR="$(mktemp -d)"
cargo test --locked --workspace --jobs 1 --no-fail-fast
```

Record the base SHA, platform, toolchain, uncommitted changes affecting the
run, test counts and existing failures. Check each test filter's output for
the intended names and a positive test count. A successful zero-test filter
does not exercise the requested behavior.

### Planning observations

A pre-plan Windows run from a development checkout passed 600 Rust tests and
skipped three opt-in tests. Seven browser integration tests also passed in the
checkout that included the browser bridge. The default profile and an empty
plugin directory took 78.74 s and 0.24 s respectively for the same four tests.
These are development observations. Re-establish the baseline on the chosen
branch. Counts can change as new tests land.

Exploratory SQL timings below are medians for repeated local calls. They measure
the count and first-page ID queries, excluding UI rendering and card hydration.

| Workload | Original | Experimental change | Observed time |
| --- | ---: | --- | ---: |
| Selective text | 184 ms | Materialize matches once | 95 ms |
| Common text | 65 ms | Materialize matches once | 36 ms |
| No matches | 178 ms | Materialize matches once | 91 ms |
| Selective actor | 75 ms | Resolve actor IDs first | 22 ms |

The actor experiment used a stand-in SQL folding function. Some first FTS
queries were slower than a scan, and one-character actor searches favored
the old path. Use the compiled application's benchmark and correctness checks
below to decide what ships.

## T1

### Registry isolation

Run this group in separate processes using an empty profile and a profile
containing an enabled packaged demo extension. Prepare the latter with the
temporary install helper pattern from [wasm_demo_site.rs](../../../tests/wasm_demo_site.rs).
Keep each profile alive until its child process exits. Run the group twice
per profile, once with normal test scheduling and once with `--test-threads=1`
after the filter names.

```text
cargo test --locked --lib -- both_searches_offer_historical_sites image_search_selects_knife_group migration_discovers_legacy_attachment_only_pages filtered_mutation_refresh_replaces_the_pagination_cursor
cargo test --locked --lib -- isolated_ui_and_queue_leave_installed_plugin_discovery_to_production narrow_image_source_picker
cargo test --locked --lib url_queue
cargo test --locked --test extension_manager --test wasm_demo_site
python scripts/test_extensions.py --wasm-demo-only
```

- **T1.1** Ordinary tests use only their declared sources. Assert zero ambient
  discovery using the isolated child test, which verifies that desktop and
  queue fixtures leave the global discovery registry uninitialized. It then
  explicitly opens the registry to confirm the synthetic manifest was visible
  in that profile. This test needs no packaged assets. Record elapsed time
  separately from compilation.
- **T1.2** Explicit discovery loads the demo, routes its URL and reports the
  expected version. The installed-demo integration test launches a separate
  child with an enabled package in `ARCHIVESIFT_PLUGIN_DIR`. Disabling it
  affects the next snapshot. The pinned snapshot retains its original route.
- **T1.3** Exercise the selector at normal and narrow sizes with no saved
  pages, historical sources and enough fixture sources to require scrolling.
  Selection changes the draft filter. Applying it changes the results.
  Verify the Apply button remains reachable and the test finishes without a
  developer-specific source list.

### T1 local results

The Windows checkout was based on `8bdcfebd2fe846fec45286159d23a579f5f9480a`
and contained other local development changes. Toolchain was Rust/Cargo
1.93.0 for `x86_64-pc-windows-msvc` and Python 3.12.8.

Before T1, the four reference tests took 0.23 s in an empty profile. A separate
run of the image selector with an enabled demo package took 15.31 s and exposed
the ambient demo route in the selector. These timings exclude compilation.

| Profile after T1 | Default scheduling | One test thread |
| --- | --- | --- |
| Empty | 4 passed in 0.21 s | 4 passed in 0.40 s |
| Enabled demo WASM | 4 passed in 0.23 s | 4 passed in 0.52 s |

`python scripts/test_extensions.py --prepare-only` generated the fixture
packages. `python scripts/test_extensions.py --wasm-demo-only` passed all
eight integration tests. The narrow picker independently checked scrolling
through 48 fixture sources and applying a source with no saved results.

The first workspace attempt hit a Windows linker lock while the test
executable was running. A subsequent run found that the source test needed
to scroll after reopening the picker. The focused case passed after restoring
the scroll gesture. The local CI profile command also created and exported
an empty plugin directory as expected.

The final direct Cargo workspace run passed 603 tests with zero failures
and three existing opt-in tests ignored. Two ignored cases need a local
archive, and one needs the interactive Windows credential store. Formatting
and whitespace checks passed. Linux and Windows GitHub CI results remain
pending for the implementation commit.

## S1

### Search reference and edge cases

```text
cargo test --locked --test search_optimizations --test creator_search --test torrent_library
cargo test --locked --lib database_performance_tests
cargo test --locked --lib -- rating download_status filtered_mutation_refresh
cargo test --locked --lib torrent_file_presence_and_manual_download_mark_are_independent
```

- **S1.1** Add the literal cases `%`, `_`, `a_`, a backslash, a quote,
  a two-character non-Latin term and three-character text. Seed one literal
  match and one misleading near match in titles, page attributes and image
  attributes separately. Check results and suggestions, including prefix
  ordering and no duplicates.
- **S1.2** Seed 83 torrent cards, repeated scrape timestamps, equal scores,
  unrated rows, a card without images and two galleries sharing one image.
  Compare full ordered IDs, totals and 40-row slices at offsets 0, 40, 80,
  83 and 120 with the independent reference. Cover all three rating orders,
  a minimum of 1, 4 and 5, and tied rows on a boundary.
- **S1.3** Cross product of the manual mark and a real nonempty local
  `.torrent` gives four cards. Each filter alone returns two, both return one.
  Repeat with an empty file, a missing path and a card containing only a
  description. Check that the mark survives a reparse and a restart.
- **S1.4** For several actor terms use intersection. Include a name fragment,
  mixed case, Unicode, duplicate attributes, a quoted phrase, and text split
  across two metadata values. Compare title-only, general text, actor,
  year range, studio, genre fallback and combined filters against the reference.

### S1 local results

The Windows working tree was based on `8bdcfebd2fe846fec45286159d23a579f5f9480a`
and included T1 and other local development changes. Rust/Cargo 1.93.0
and SQLite 3.48.0 were used. The new literal-search regression first failed
because `%` returned seven images for four real matches. After the fix,
the regression checked titles, page attributes, image attributes and
prefix-first suggestions, including quotes, backslashes and wildcard escape
characters. The full workspace run passed 606 tests with zero failures
and three existing opt-in tests ignored. Linux and Windows GitHub CI
results are pending for the implementation commit.

The release example generated 10,000 cards with seed 42, eight images per
card except for the deliberately empty card, and 30 warm iterations per
workload. All 16 workloads matched the independent reference in every
selection and summary sample. Two additional runs with 83 cards, seed 42,
two images per card and three warm iterations produced identical totals,
returned card counts and ordered ID digests.

| Workload | Exact total | First summary, ms | Warm selection p50, ms | Warm summary p50, ms | Warm summary p95, ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Newest | 10,000 | 6.44 | 1.62 | 2.18 | 2.40 |
| Selective text | 527 | 47.34 | 39.93 | 41.35 | 44.78 |
| Common text | 10,000 | 45.96 | 41.02 | 41.62 | 44.86 |
| Absent text | 0 | 97.17 | 75.73 | 74.99 | 81.91 |
| Rare actor | 435 | 50.99 | 34.85 | 33.73 | 35.89 |

The full JSON is under `target/search-benchmark-s1.json` in the verification
checkout. Fixture setup took 45.32 s and initialization in a fresh process
took 92.98 ms. The workspace tests were building during this first reference
run. Repeat the measurements on the chosen implementation commit under
controlled conditions before applying the S2 latency gate.

## Benchmark

The benchmark builds a temporary library and uses the same search paths as the
desktop. The `search-benchmark` feature exposes the selection timings and query
plans to the example. It emits JSON on stdout and progress on stderr.

```text
cargo run --locked --release --features search-benchmark --example search_benchmark -- --seed 42 --cards 10000 --images-per-card 8 --iterations 30
```

1. Generate deterministic content from the seed. Include 10% unrated cards,
   tied timestamps, shared actor attributes, a controlled fraction of missing
   attachments, multi-paragraph descriptions and a mix of marked and unmarked
   cards. Keep setup, migrations and fixture generation outside query timings.
2. Run selective, broad, absent, short, quoted and Unicode inputs. Include a
   one-letter actor, a rare actor, two actors, text with rating and status
   filters, plain newest, both rating orders, and offsets 0 and 4,000. Include
   a high-offset empty page. Use identical input and ordering for both builds.
3. For each workload record first-query time on a newly opened connection,
   then warm p50 and p95 across 30 measured calls. Identify filesystem-cache
   conditions. Opening another connection alone does not clear the OS cache.
   The example checks the ordered IDs and exact total against the generated
   reference after every sample. It records selection and end-to-end summary
   times, the number of cards returned, the ordered-ID digest, SQLite version,
   and query-plan details from the actual selection statements. A child
   process measures reopening the generated database and initializing its
   schema.
4. Compare the S1 reference commit with S2 on the same host, build profile,
   SQLite version and generated fixture. Alternate build order across three
   runs. Retain the JSON under `target/` and summarize each workload and the
   median of the three run medians below.
5. Put deterministic result, cancellation and repeated-work checks in CI.
   Evaluate latency on a controlled machine. Avoid hard-coded milliseconds
   on shared runners and version-specific full query-plan strings.

## S2

### Search acceptance

Repeat [S1](#s1) and the [benchmark](#benchmark). Add cases to
[search_optimizations.rs](../../../tests/search_optimizations.rs) and to
the torrent database unit tests.

- **S2.1** Assert exact equality with the reference for every ordered ID,
  total and page boundary. An offset beyond the final row returns an empty
  vector with the correct nonzero total. Check both summary and full-card
  hydration. Use a second connection and a synchronization barrier to edit a
  matching row between selection and hydration. A page must describe a single
  consistent snapshot.
- **S2.2** Interrupt selection, then hydration. Confirm the next request can
  reuse the connection. Count expensive predicate evaluations on a synthetic
  filtered search and verify the optimized path avoids the second full pass.
  Exercise `visit_missing_torrent_batches` with a skipped page and early stop.
- **S2.3** Proposed performance gate on the reference machine — improve warm
  p50 by at least 25% on at least two of selective, common and absent text.
  Investigate any repeatable regression exceeding both 10% and 2 ms on simple,
  short and first-query controls or their warm p95. Retain the old path for
  affected workloads unless the measured trade-off is explicitly accepted.
  Record FTS and actor-path decisions separately. A result mismatch blocks
  the affected optimization regardless of timing.

### S2 query decisions

- For general text from three characters, scan attribute values once and use
  the reverse page-attribute index to find matching pages. The original title
  and attribute substring predicates retain their SQLite ASCII folding.
  Materialize the matched page IDs for the exact count and sorted page in
  one statement. The page carries its total even past the final result.
- Short text and simple searches use the count and ordered page statements.
  Actor terms use the actor attribute catalog and the reverse index at all
  measured lengths. Each term has its own membership predicate, including
  in combined searches. The existing Rust Unicode fold still runs on actor
  values.
- Keep FTS out of torrent selection. A trigram probe with SQLite 3.45.3
  admitted a phrase spanning concatenated attributes, and an absent actor
  index row omitted a literal match. A recheck can remove the first kind
  of false positive. Completeness still requires trusted indexes and compatible
  folding. The relational path preserves matches independently of FTS
  coverage. Integration tests exercise both quoted text and Unicode actors
  with FTS rows removed.
- Both hydration methods use the selection transaction and its cancellation
  registration. The legacy filename index runs before opening that snapshot.
  The bounded iteration for missing torrents still uses its existing cursor
  and early-stop behavior.

The deterministic checks run through the existing Windows workspace and Linux
search and torrent test commands. To run the new targeted tests locally, use
the following commands.

```text
cargo test --locked --test search_optimizations --test torrent_library
cargo test --locked --lib -- materialized_torrent_selection torrent_search_cancellation torrent_search_hydrates missing_torrent_batch
```

### S2 benchmark comparison

The same Windows x64 machine ran both release binaries on a Core i7-9700K
using Rust 1.93.0 and SQLite 3.48.0. Each run generated 10,000 cards
with seed 42, eight images
per card except the no-image fixture, and 30 warm iterations per workload.
The order was S1 then S2, S2 then S1, and S1 then S2. Each first query used a
fresh read pool. The operating system's filesystem cache was left in place.

S1 was the preserved executable from the preceding working-tree measurement
on base `8bdcfebd`. Its SHA-256 was
`be185ba41b4939d11e826295ca263e27add10245fc7b9f66b09e84d33bda3f5b`.
S2 used the candidate executable with SHA-256
`3dec4354e3c343c861ade938ac98fd0b76f0a9005d0d36a7b6582fd56f7c738d`.
All six reports and the aggregate `comparison.json` are under
`target/search-benchmark-s2/`. For every workload, totals, returned card
counts and ordered ID digests matched across both binaries and all three
rounds. Every timed call also passed the independent reference.

Values in milliseconds are the median of the three run-level values.
Each pair is S1 / S2. The percentage is the change in warm summary p50.

| Workload | Total | First summary | Warm summary p50 | Warm summary p95 | Summary p50 change | Warm selection p50 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| newest | 10,000 | 6.04 / 6.48 | 2.00 / 2.02 | 2.23 / 2.27 | +0.9% | 1.61 / 1.64 |
| late_page | 10,000 | 6.92 / 7.42 | 2.78 / 2.78 | 3.02 / 3.08 | +0.1% | 2.29 / 2.31 |
| beyond_end | 10,000 | 6.70 / 6.55 | 3.19 / 3.21 | 3.58 / 3.38 | +0.6% | 3.24 / 3.30 |
| selective_text | 527 | 45.99 / 14.63 | 38.62 / 5.11 | 44.42 / 5.56 | -86.8% | 38.47 / 4.69 |
| common_text | 10,000 | 42.53 / 21.88 | 40.23 / 12.32 | 43.80 / 14.12 | -69.4% | 38.82 / 11.85 |
| absent_text | 0 | 77.11 / 11.61 | 65.40 / 4.65 | 73.15 / 5.59 | -92.9% | 67.82 / 4.96 |
| short_text | 10,000 | 7.38 / 7.51 | 2.48 / 2.39 | 3.13 / 3.13 | -3.5% | 1.98 / 2.11 |
| quoted_text | 770 | 44.14 / 14.66 | 38.16 / 5.06 | 41.95 / 5.88 | -86.7% | 36.10 / 5.00 |
| unicode_text | 770 | 44.75 / 44.52 | 37.84 / 38.15 | 42.24 / 42.19 | +0.8% | 36.96 / 37.07 |
| short_actor | 10,000 | 23.41 / 16.45 | 17.34 / 10.41 | 19.42 / 12.05 | -40.0% | 16.53 / 10.36 |
| rare_actor | 435 | 45.05 / 6.61 | 29.99 / 1.00 | 34.57 / 1.09 | -96.7% | 29.81 / 0.65 |
| two_actors | 883 | 47.30 / 10.17 | 31.96 / 4.34 | 35.76 / 5.24 | -86.4% | 31.90 / 3.93 |
| highest_rating | 10,000 | 6.56 / 6.69 | 1.95 / 1.94 | 2.22 / 2.20 | -0.5% | 1.63 / 1.61 |
| lowest_rating | 10,000 | 6.81 / 6.94 | 2.48 / 2.49 | 2.83 / 2.75 | +0.2% | 2.21 / 2.14 |
| filtered_text | 1,023 | 28.86 / 18.05 | 16.48 / 7.56 | 18.22 / 8.55 | -54.1% | 14.56 / 7.31 |
| missing_file_and_unmarked | 1,607 | 169.32 / 169.83 | 6.37 / 6.49 | 7.64 / 7.43 | +1.9% | 6.09 / 5.97 |

All three text workloads met the 25% p50 target. The two-character Unicode
case kept the short-text path. No first-query, warm p50 or warm p95 summary
median exceeded the regression thresholds of both 10% and 2 ms.

The Windows workspace run passed 610 tests with zero failures and three
existing opt-in tests ignored. It covered both snapshot readers, interruption
in both stages followed by a successful query on the same pool, one predicate
evaluation per card and missing-torrent batch early stop. The three
ignored tests need a local archive or the interactive Windows credential
store. GitHub CI results are pending for the implementation commit.

## D1

### Startup and upgrades

```text
cargo test --locked --lib -- migration initialize discovery concurrent_initialization
cargo test --locked --test torrent_library --test torrent_description
```

- **D1.1** Open a fresh library and a pre-upgrade fixture with an attachment-only
  page, a magnet, an unavailable release and a manually edited card. Verify one
  card per qualifying page and unchanged existing paths and selections.
- **D1.2** Reopen via a fresh process to bypass `initialized_databases`. Assert
  zero legacy scans using instrumentation. Recreate missing legacy tables with
  the marker still present, then confirm one repair scan and successful reopen.
- **D1.3** Inject failure after backfill and before recording completion.
  Verify rollback and successful retry. Exercise concurrent initializers.
  Add a qualifying page after migration through each ordinary save path and
  check that it is searchable immediately.

### D1 local verification

The migration holds the SQLite writer lock from the schema and marker checks
through commit. It writes `torrent-discovery-v2` after discovering the
legacy cards and applying unavailable-release metadata. Attachment saves
register a card in the same transaction, including plain attachments and
both torrent-file save modes.

- A fresh library recorded the marker with an empty card table. An upgrade
  with the old marker found attachment-only, attachment metadata, magnet and
  unavailable pages. The pre-existing edited card kept its studio, directory,
  folder name, revision, cover, rating, download mark and saved paths.
- A new process reopened the migrated library with a trigger that would
  fail if legacy discovery attempted to register a probe page. The trigger
  remained untouched, and the number of completions stayed at one.
  Dropping the card table with the marker intact caused one repair scan.
  A further restart kept the count at two. Repair reconstructs rows from
  surviving data. Fields stored solely in a lost card table start at their
  defaults, while page ratings and stored paths remain available.
- A trigger rejected the completion marker after verifying that all five
  expected cards had been discovered. The rollback removed new cards,
  metadata links and the column upgrade. A failed repair also rolled back
  creation of the missing table and kept the earlier marker. Both retries
  completed successfully. Two concurrent startup processes recorded one
  migration. An injected attachment-save failure rolled back the file
  record and left the page unregistered.

On Windows with Rust/Cargo 1.93.0, the workspace run passed every target
except one legacy fixture that had left the new migration marker in place.
After correcting that fixture to represent a pre-migration library, the
full library rerun passed all 496 unit tests. That rerun and the 118 other
workspace passes account for 614 passing tests with three existing opt-in
tests ignored. Formatting and whitespace checks passed in the working tree
based on `8bdcfebd`. GitHub CI remains pending for the implementation commit.

## M1

### Offline replay

Add **new** `tests/metadata_refresh.rs` and name the **new** unit test modules
`metadata_refresh` so these commands exercise both layers.

```text
cargo test --locked --test metadata_refresh --test wasm_demo_site
cargo test --locked --lib metadata_refresh
```

Use the [shared installed-demo fixture](../../../tests/support/demo_wasm.rs)
and the [public demo parser](../../../plugins/demo-parser/src/lib.rs). Generate
11 distinct matching gallery URLs under a temporary loopback origin. Seed
`source_pages` and `page_html_archive` with a valid capture for each. Give
each page a qualifying attachment or magnet and verify it has a torrent card
with no actor links. Generate one element per synthetic performer using this
pattern, with unique names per page and position.

```html
<main data-demo-title="Example 01">
  <span data-demo-actor="Example Performer 01-01"></span>
  <span data-demo-director="Example Director"></span>
  <span data-demo-tag="Example Tag" data-demo-category="Example Category"></span>
  <img data-demo-full="/images/example.png" alt="Example">
</main>
```

- **M1.1** Use actor counts `[3, 14, 10, 2, 2, 2, 4, 1, 3, 4, 3]`. Add blanks
  and normalized duplicates. An actor-only preview proposes 48 unique links
  on 11 cards. Selecting all fields adds one director, tag and category per
  card. Compare exact display values and normalized keys. Check zero broker
  calls, zero loopback requests and no changes to catalog rows or media files.
  Run once with no download destination configured.
- **M1.2** Use a controlled test component for a second fetch, a mismatched
  initial request and a listing response. Verify `needs_live_fetch` on the
  second request. Exercise missing HTML, a disabled parser, unsupported
  runtime, malformed output, oversized capture and exhausted execution
  budget. Assert the appropriate reason and no outbound calls for each.
  A subsequent valid card must still parse.
- **M1.3** Swap the installed version midway through preview. Verify all
  items in that preview use the original snapshot. A fresh preview records
  the new fingerprint. Run the existing live demo download test against its
  local fixture to check that ordinary downloads still use the broker.

### M1 local verification

The preview service opens SQLite in read-only mode and uses the installed
Wasm component pinned by the registry snapshot. The saved source and exact
initial GET must match, and SQLite checks the capture's byte length before
returning the body. The replay supplies the capture to the component
without calling the HTTP broker. A later fetch returns `NeedsLiveFetch`.
The guest settings fingerprint uses the validated configuration after secret
references have been removed.

The [metadata refresh integration tests](../../../tests/metadata_refresh.rs)
extracted 48 names from 11 saved pages with the production demo package and
an empty download destination. Actor values retained their display spelling
and were unique by the library's normalized key. Selecting all four fields
also returned the fixture directors, tags and categories. The loopback server
recorded zero requests. The SQLite data version, saved HTML, actor links,
rating and tracked export remained the same in the preview tests.

A separate test component exercised a second GET, an initial URL mismatch,
a POST, an unexpected operation and a parser error. The same run covered
limits on stored HTML bytes, action output, steps and Wasm fuel, plus a
valid opaque continuation and a subsequent successful parse. Disabled
packages and native process extensions returned separate outcomes.
The pinned preview retained the old version and configuration after the
manager reloaded the parser. A new preview reported the replacement version
and settings fingerprint. The live demo download still passed and made its
expected loopback requests.

The Windows workspace run passed 619 tests with zero failures and three
existing opt-in tests ignored. Both fixture packages were rebuilt with
`python scripts/test_extensions.py --prepare-only` before the run. The two
focused integration targets passed all 12 tests. GitHub CI remains pending
for the implementation commit.

## M2

### Durable review and merge

Extend the M1 integration target with a file-backed temporary SQLite library.
For interruption, pagination and UI cases use a second fixture of 83 eligible
cards with unique URLs, one new actor and one new tag per card. Start each
case from an untouched copy. Use a controlled failure point or a child process
for interruptions. Rerun the M1 commands plus the existing persistence tests.

```text
cargo test --locked --test torrent_library --test torrent_description --test attachments
cargo test --locked --lib torrent
```

1. **M2.1** Snapshot business tables, revision numbers, file hashes and search
   results before preview. Preview may update only the job journal. Apply the
   11-card actor preview and assert 11 changed cards, 48 new links and exactly
   one revision increase per changed card. Search each new name immediately
   and after reopen. A second run changes zero cards. Verify ratings, manual
   download flags, favorites, cover choice, stored HTML, export files, paths,
   attachments, shared actor properties and scrape timestamps are intact.
2. **M2.2** Seed separate cards with an existing actor, an entire-field
   removal, a single removed value, an existing shared attribute and two
   field kinds. Exclude one row and one field at review. Check each outcome
   against the [merge rules](PLAN.md#merge-rules), including after resume.
3. **M2.3** Between preview and apply, independently edit the card, replace
   its HTML, change the parser, change relevant settings, delete the page,
   hold its content lease and start a move. Expect stale, missing or busy as
   appropriate. Release a busy card and retry. Require a fresh preview before
   any stale item can be applied.
4. **M2.4** Interrupt preview at item 33. Interrupt apply before commit, after
   updating the search index and immediately after commit. Reopen using a
   fresh connection. Assert that catalog rows and journal agree at each
   boundary. Resume twice and compare the final state with an uninterrupted
   control run. A failed card must leave no orphan links or index entries.
   Discarding a partial job keeps completed edits.
5. **M2.5** Start from page two of an 83-card result and select all matches.
   Change a filter and insert another matching card after selection. The job
   retains exactly the original 83 IDs. Instrument batch and body counts to
   verify bounded loading. Confirm progress counters reconcile after retries.

### M2 local verification

The [batch integration tests](../../../tests/metadata_refresh/batch.rs) use a
file-backed SQLite library and the installed demo WASM package. Run them with
the M1 plugin fixtures prepared.

```text
python scripts/test_extensions.py --prepare-only
cargo test --locked --test metadata_refresh --jobs 1
cargo test --locked --workspace --jobs 1 --no-fail-fast
```

| Case | Local evidence |
| --- | --- |
| M2.1 | Preview preserved the catalog snapshot. Applying added 48 actor links across 11 cards and advanced each revision once. All names appeared immediately in filtered search and FTS. Filtered search still found all names on reopen. A second run added zero links. |
| M2.2 | Existing values, whole-field suppression, exact-name removals and shared attribute properties were preserved. A deselected card and a deselected tag stayed excluded after pause and resume. A removal added after preview was honored at write time. |
| M2.3 | A card revision, same-length HTML replacement, installed package version and effective settings each made the reviewed item stale. A deleted card remained in the report. An active lease and a move journal both produced a retryable busy item. |
| M2.4 | Preview paused after item 33. A SQLite trigger aborted one apply transaction after FTS was updated. A fresh reader saw the earlier commit, a storage-error receipt for the failed card, and zero orphan links or search entries. Resuming twice and retrying the failed card reproduced the uninterrupted run. Discarding a partial job preserved its completed edit. |
| M2.5 | Selection at offset 40 fixed all 83 IDs. Later changes to the filter and library membership left the selection intact. Each worker call processed at most 32 IDs, with one saved page passed to the parser at a time. A legacy filename filter read the saved torrent without updating its attachment record. |

These are headless tests with generated pages and a demo extension. The
desktop review and recovery checks are part of M3.

## M3

### Desktop review and recovery

Add **new** headless tests under `ui::egui_ui::metadata_refresh`. Run them
alongside the current card editor, pagination and filter tests.

```text
cargo test --locked --lib -- metadata_refresh torrent_library filtered_mutation_refresh
```

Repeat the following manually with two disposable libraries and the demo
component installed. Use a test-only barrier for deterministic stop points
in the headless version.

1. **M3.1** Open **Search → Torrents**. Choose **Missing actors** and inspect
   **Reparse metadata** on one card, then all 83 matches from page two.
   Confirm the scope, fields, parser version and count. During preview,
   navigate to another tab and back. Verify the UI remains responsive.
2. **M3.2** Inspect proposed names and reasons. Exclude every change and
   verify **Apply** is disabled. Restore both fields for all 83 cards, then
   exclude one entire card and the tag on another. Apply and stop after the
   first committed card. Restart, reopen the same
   library and resume. Verify exclusions survive, committed rows appear once
   and the missing-actor results and suggestions refresh. Expect 82 new actor
   links, 81 new tag links and one card left in **Missing actors**.
3. **M3.3** Retry a failed item and discard a separate partially applied job.
   Verify the explanation of retained changes. At completion check
   `changed + unchanged + skipped + failed = total` and reconcile added values
   with the database. Test a zero-match selection.
4. **M3.4** Keep an unsaved editor open across a conflicting apply. The draft
   survives and save reports a revision conflict. Switch libraries during a
   preview with delayed progress events. Verify no stale events or writes land
   in the new library and the original job remains recoverable.

### M3 local verification

```text
cargo test --locked --lib metadata_refresh --jobs 1
cargo test --locked --workspace --jobs 1 --no-fail-fast
cargo fmt --all -- --check
```

| Case | Local evidence |
| --- | --- |
| M3.1 | Headless egui opened the workflow at offset 40. The missing-actors preset selected all 83 eligible cards and excluded one filled card. A saved item reported the installed demo parser. The worker finished preview while the window was hidden. |
| M3.2 | The Apply control was disabled for an empty review. A row exclusion and a tag exclusion survived a stop after the first commit and reopening the job. The result was 82 actor links, 81 tag links and one card still missing actors. |
| M3.3 | The desktop command renewed a stale preview and applied it after review. Discarding the review preserved the committed actor. M2 covers discarding a partially applied job. An empty selection reached a zero-card report. |
| M3.4 | A delayed preview worker stopped in the original library when the UI changed storage. The new library showed only its own jobs. The original opened in a resumable state. A separate editor test preserved the unsaved draft and blocked saving against a stale revision. |

The Windows workspace passed 628 tests with 3 ignored. The native smoke run
remains pending because Windows denied the launch of the isolated interactive
test process. The headless tests exercised egui controls and the installed demo
component against disposable libraries.

## A1

### Public Rust surface

Add **new** `tests/public_library_api.rs` as a consumer of the public crate.
Use the same generated records as S1. Keep test helpers outside the exported
API. Compile and execute the pagination example as a doctest.

```text
cargo test --locked --test public_library_api
cargo test --locked --doc -p archive-sift
cargo test --locked --test extensions --test wasm_demo_site --test configured_process
cargo test --locked -p archive-sift-scraper-api
```

- **A1.1** Create 501 distinct image results. Both legacy entry points return
  500. Following `next_cursor` with a requested page size above 500 yields
  pages of 500 and 1 and then ends. A requested size of zero yields one row.
  Verify no repeated or missing images at a rating tie or an unrated boundary.
- **A1.2** Compare the service and desktop torrent IDs, totals and flags for
  S1's 83 rows. Exercise sizes 40, 40 and 3. For a saved attachment with a
  missing file, check the difference between no storage root and a valid
  root. A configured root that is unavailable must fail the file check.
  Cancel a request and run the next successfully. An absent library in an
  MCP read must stay absent.
- **A1.3** Set ratings 1 and 5, clear with `None` and repeat each write. Set and
  clear the manual mark twice. Reopen and verify the last values. Exercise
  rating 0 and 6, invalid minimums, a missing ID, a non-torrent target, a
  held lease where relevant and an injected persistence failure. Match typed
  errors and confirm no partial writes. Existing v1 parser fixtures must run.

### A1 local verification

The [public API integration test](../../../tests/public_library_api.rs) imports
`SearchService` and `LibraryError` as a downstream crate would.

```text
cargo test --locked --test public_library_api --test agent_control --jobs 1
cargo test --locked --workspace --jobs 1 --no-fail-fast
cargo fmt --all -- --check
```

| Case | Local evidence |
| --- | --- |
| A1.1 | Both legacy methods returned 500 of 501 distinct images. Cursor pages returned 500 and 1, stayed stable across tied and unrated galleries, and returned one row for a zero size. The cursor example runs as a doctest. |
| A1.2 | All 83 S1 cards matched the catalog and reference ordering across pages of 40, 40 and 3. Combined actor, rating and manual-mark filters preserved membership. Attachment-only checks differed from checks against missing and empty files on disk. A cancelled read could be rerun. Both MCP reads reported an absent library without creating a database file. |
| A1.3 | Repeated rating and flag writes succeeded and persisted on reopen. Out-of-range ratings and minimums, an invalid year and offset, and missing or non-torrent targets produced typed errors. A held SQLite write transaction produced a busy error. Injected failures preserved both existing values and kept diagnostic details in the error source. |

The Windows workspace passed 633 tests with 3 ignored, including the pagination
doctest and the existing process and WASM parser fixtures.

## A2

### MCP search compatibility

Extend [agent_control.rs](../../../tests/agent_control.rs) using its real
stdio harness and run the existing agent unit tests. Use the same fixed
library and query inputs as A1.

```text
cargo test --locked --test agent_control
cargo test --locked --lib agent
```

- **A2.1** Initialize an adapter and inspect `tools/list`. Check each new
  property's type, enum, bounds and optionality. Send pre-release arguments
  and a four-field newest cursor through `tools/call`. Verify existing fields
  and ordering. Exercise both supported MCP protocol negotiations.
- **A2.2** Request `highest` and `lowest` across equal scores, two images
  from one gallery and multiple unrated galleries. Follow every emitted cursor
  until exhausted. Check explicit `page_rating: null` at an unrated boundary.
  Omit the rating key or change the sort on a rated cursor and expect an
  argument error. Compare the concatenated IDs with the Rust result.
- **A2.3** Cross `min_rating` omitted, 1, 4 and 5 with each sort order and
  the four combinations of `not_downloaded_only` and `missing_torrent`.
  Compare IDs, exact totals and offset slices with A1. Check nullable scores
  and the manual flag in summaries and torrent details.
- **A2.4** Reject out-of-range and fractional ratings, string booleans,
  unsupported sort names and unknown properties. Inspect structured results,
  text and errors for bounded size and absence of local paths or raw database
  diagnostics. Keep the existing transport tests passing.

### A2 local verification

The [stdio integration tests](../../../tests/agent_control.rs) run the
adapter executable against a temporary library and a local agent session.

```text
cargo test --locked --test agent_control --jobs 1
cargo test --locked --lib agent --jobs 1
cargo test --locked --workspace --jobs 1 --no-fail-fast
cargo fmt --all -- --check
```

| Case | Local evidence |
| --- | --- |
| A2.1 | Both 2025-06-18 and 2025-11-25 advertised the rating filters and kept the existing ten tools. A legacy image request returned the original four cursor fields, and the next request continued in catalog order. |
| A2.2 | Both rating sorts returned the same ordered page and image IDs and the same nullable ratings as the Rust search. Cursor pages crossed rating ties, galleries with multiple images and unrated galleries. An unrated cursor emitted `page_rating: null` and worked on the next request. Omitting either rating field or reusing the cursor with a different sort returned an argument error. |
| A2.3 | All 48 combinations of rating minimum, sort, manual download flag and missing local file matched the shared Rust service and S1 reference on 83 cards. Checks covered ordered IDs, totals, offsets, nullable ratings and manual flags. The detail tool returned the same rating and flag as the library. |
| A2.4 | Stdio rejected malformed types, unsupported values, unknown fields and incomplete cursors. Structured results matched their text projections. Credential markers and local database paths stayed out of results, and an unavailable storage root returned the existing bounded error. |

On Windows, all 11 MCP integration tests and 5 focused agent tests passed.
The full workspace passed 636 tests with 3 ignored.

## A3

### Independent edit permission

Rerun the A2 commands. Add headless tests for the access panel and result
refresh. Check the exact twelve tool names and the two setter schemas. Verify
that `archivesift_status` reports `grants.library_edits` accurately.

| Enabled session | Search | Queue change | Rating and mark edits |
| --- | --- | --- | --- |
| Read access only | Allowed | Denied | Denied |
| Downloads only | Allowed | Allowed | Denied |
| Library edits only | Allowed | Denied | Allowed |
| Both grants | Allowed | Allowed | Allowed |

- **A3.1** Run each row against fresh fixtures using an existing torrent page
  with ID 7. Call `archivesift_set_page_rating` with the first two argument
  objects below in turn and `archivesift_set_torrent_downloaded` with the
  third. Repeat each request. Check returned and persisted values and that
  denied calls leave all data unchanged. A manual mark initiates no download.

```json
[
  {"page_id":7,"rating":5},
  {"page_id":7,"rating":null},
  {"page_id":7,"is_downloaded":true}
]
```

- **A3.2** Reject an omitted `rating`, omitted flag, explicit null flag,
  zero or negative ID, wrong types and out-of-range scores. Check a missing
  target and a non-torrent mark. Rotate, disable, restart and switch storage
  in separate runs. Old sessions lose access, newly enabled sessions start
  with edits off and no delayed change reaches another library.
- **A3.3** Open a rating-sorted desktop view and a list of unmarked torrents.
  Change a score and the mark via the adapter. Verify all stars on the same
  page update and the marked item leaves the filtered view. Delay an old
  search response and overflow the test notification queue. The final view
  converges to a fresh query while preserving unrelated editor drafts.

### A3 local verification

```text
cargo test --locked --lib agent --jobs 1
cargo test --locked --test agent_control --jobs 1
cargo test --locked --workspace --jobs 1 --no-fail-fast
cargo fmt --all -- --check
```

| Case | Local evidence |
| --- | --- |
| A3.1 | The stdio test exercised all four grant combinations, the exact twelve tool names and both edit schemas. Explicit score assignment, clearing with null and manual marks were retryable. Denied writes preserved the catalog, and marking a torrent created no queue work. |
| A3.2 | Invalid fields, IDs and values were rejected. Missing and non-torrent targets returned bounded errors. The Settings test rotated the token and restarted library edits disabled. When a new library reused a page ID, it received none of the prior session’s queued updates. |
| A3.3 | The headless desktop refreshed a rating-sorted gallery after an authenticated edit, updated both thumbnails on the same page and discarded a delayed search response. A batch that overflowed the notification buffer caused a fresh query. The filtered torrent view removed a marked card and preserved another card’s unsaved draft. |

During the initial Windows rerun, some accepted connections returned
`operation_failed` before processing a request. The listener now switches accepted
sockets to blocking mode and applies the existing timeouts. The regression test
waits before sending a valid request on an established connection.

On Windows, all 9 focused agent tests and 14 MCP integration tests passed.
The integration suite passed five additional consecutive runs after the
socket change. The full workspace passed 643 tests with 3 ignored.

## R1

### Candidate checks

Use a clean checkout of the candidate SHA and disposable profile directories
as in [Baseline](#baseline). Record the outcome of every command individually.

```text
git diff --check
cargo fmt --all -- --check
python scripts/test_extensions.py --prepare-only
cargo test --locked --workspace --jobs 1 --no-fail-fast
cargo build --locked --release --bins --jobs 1
```

- **R1.1** Require the Windows workspace and Linux jobs in
  [ci.yml](../../../.github/workflows/ci.yml) to pass on that SHA. Confirm Linux
  ran the new integration targets and focused unit tests. If the branch ships
  the Firefox bridge, also run `node --test browser/firefox/background.test.js`
  and check its executable and supporting files against the workflow.
  Document every ignored or skipped test with its reason.
- **R1.2** Extract the actual `archive-sift-windows` artifact to an empty
  directory. Verify `archive-sift.exe`, `archive-sift-mcp.exe` and
  `docs/AGENT_CONTROL.md` are present. Start the extracted host twice and
  verify the reported version through its bundled adapter. Smoke-test an empty
  profile and a profile with the demo component. Recheck both source selectors,
  rated search, the download mark, M3 recovery and A3's permission matrix.
- **R1.3** Close the old host and make a consistent backup of a disposable
  0.2.0 library and associated files. Open a copy with the candidate. Verify
  migration data, run a refresh and leave a second job paused. Reopen with
  the candidate. Confirm it offers resume. On a separate copy open the previous
  host and verify existing search, ratings, marks and confirmed additions.
  Restore the backup to another empty directory and compare original counts
  and hashes. Document any compatibility limits before release.
- **R1.4** Review the benchmark decision and user-facing notes against the
  delivered behavior. Link the candidate SHA, checks and artifacts. Keep the
  stage at **In progress** for unresolved required checks. Record publication
  separately once a release exists.

## Evidence

All rows start pending. Use one row per platform or case when outcomes differ.
Record the actual commands or a stable CI run link, commit, OS, toolchain,
pass/fail/ignored counts, and any remaining action. Use the case IDs above to
locate failures. Retain prior failed runs when adding a successful rerun.

| Task | Commit | Platform and toolchain | Commands or run | Result | Follow-up |
| --- | --- | --- | --- | --- | --- |
| T1 | Working tree on `8bdcfebd` | Windows MSVC, Rust 1.93.0 | [Profile matrix and workspace](#t1-local-results) | 603 passed, 0 failed, 3 ignored | Run GitHub CI on the implementation commit |
| S1 | Working tree on `8bdcfebd` | Windows MSVC, Rust 1.93.0, SQLite 3.48.0 | [Workspace and benchmark](#s1-local-results) | 606 passed, 0 failed, 3 ignored. All benchmark results matched | Record the implementation SHA before the S2 comparison |
| S2 | Working tree on `8bdcfebd` | Windows MSVC, Rust 1.93.0, SQLite 3.48.0 | [Three paired runs and workspace](#s2-benchmark-comparison) | 610 passed, 0 failed, 3 ignored. All result digests matched. | Run GitHub CI on the implementation commit |
| D1 | Working tree on `8bdcfebd` | Windows MSVC, Rust 1.93.0 | [Startup, repair and rollback](#d1-local-verification) | 614 passed across the workspace and final library runs, 3 ignored | Run GitHub CI on the implementation commit |
| M1 | Working tree on `8bdcfebd` | Windows MSVC, Rust 1.93.0 | [Offline replay and workspace](#m1-local-verification) | 619 passed, 3 ignored. The demo extracted 48 names with zero requests and writes. | Run GitHub CI on the implementation commit |
| M2 | Working tree on `8bdcfebd` | Windows MSVC, Rust 1.93.0 | [Durable review, merge and workspace](#m2-local-verification) | 624 passed, 0 failed, 3 ignored. The 83-card interrupted run matched its control after retry. | Run GitHub CI on the implementation commit |
| M3 | Working tree on `8bdcfebd` | Windows MSVC, Rust 1.93.0 | [Desktop event tests and workspace](#m3-local-verification) | 628 passed, 0 failed, 3 ignored | Run the native desktop smoke and GitHub CI |
| A1 | Working tree on `8bdcfebd` | Windows MSVC, Rust 1.93.0 | [Public API, MCP and workspace](#a1-local-verification) | 633 passed, 0 failed, 3 ignored. The doctest and existing v1 fixtures passed. | Run GitHub CI on the implementation commit |
| A2 | Working tree on `8bdcfebd` | Windows MSVC, Rust 1.93.0 | [MCP compatibility and workspace](#a2-local-verification) | 636 passed, 0 failed, 3 ignored. Both MCP protocol versions and all 48 torrent filter combinations passed. | Run GitHub CI on the implementation commit |
| A3 | Working tree on `8bdcfebd` | Windows MSVC, Rust 1.93.0 | [MCP grants, desktop refresh and workspace](#a3-local-verification) | 643 passed, 0 failed, 3 ignored. The grant matrix and five repeated MCP runs passed. | Run GitHub CI on the implementation commit |
| R1 | — | — | — | Pending | Record artifacts, smoke test and rollback |

For S2, add a row per workload and build pair. Include the machine, SQLite
version, fixture seed and size, iteration count and cache conditions.

| Workload | Base / candidate SHA | IDs and total match | First ms | Warm p50 ms | Warm p95 ms | Decision |
| --- | --- | --- | --- | --- | --- | --- |
| Pending | — | — | — | — | — | — |

After each verified change, update the [plan handoff](PLAN.md#handoff) with
the next task and any prerequisite still outstanding.
