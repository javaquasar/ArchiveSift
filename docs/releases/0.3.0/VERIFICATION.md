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
cargo test --locked --lib url_queue
cargo test --locked --test extension_manager --test wasm_demo_site
```

- **T1.1** Ordinary tests use only their declared sources. Assert zero ambient
  plugin discovery or compilation using a test counter or injected discovery
  function. Record elapsed time separately from compilation.
- **T1.2** Explicit discovery loads the demo, routes its URL and reports the
  expected version. Disabling it affects the next snapshot. An in-flight job
  continues with its original snapshot.
- **T1.3** Exercise the selector at normal and narrow sizes with no saved
  pages, historical sources and enough fixture sources to require scrolling.
  Selection changes the draft filter. Applying it changes the results.
  Verify the Apply button remains reachable and the test finishes without a
  developer-specific source list.

## S1

### Search reference and edge cases

```text
cargo test --locked --test search_optimizations --test creator_search --test torrent_library
cargo test --locked --lib database_performance_tests
cargo test --locked --lib -- rating download_status filtered_mutation_refresh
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

## Benchmark

Create **new** `examples/search_benchmark.rs` in S1. It must create a temporary
library, use the same Rust search entry points as the desktop, and accept the
following proposed command. Emit JSON on stdout and progress on stderr.

```text
cargo run --locked --release --example search_benchmark -- --seed 42 --cards 10000 --images-per-card 8 --iterations 30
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
   Capture selection and end-to-end summary times separately, plus result
   count, ordered-ID digest, SQLite version and query-plan summary. Measure
   the second process's startup scan independently.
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

## M1

### Offline replay

Add **new** `tests/metadata_refresh.rs` and name the **new** unit test modules
`metadata_refresh` so these commands exercise both layers.

```text
cargo test --locked --test metadata_refresh --test wasm_demo_site
cargo test --locked --lib metadata_refresh
```

Use the installed component setup in [wasm_demo_site.rs](../../../tests/wasm_demo_site.rs)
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
| T1 | — | — | — | Pending | Establish baseline and compare profiles |
| S1 | — | — | — | Pending | Record reference SHA and fixture seed |
| S2 | — | — | — | Pending | Compare correctness and timings |
| D1 | — | — | — | Pending | Record first and second startup scans |
| M1 | — | — | — | Pending | Verify demo output and request count |
| M2 | — | — | — | Pending | Check merge, failure and retry cases |
| M3 | — | — | — | Pending | Run headless and desktop checks |
| A1 | — | — | — | Pending | Verify public imports and v1 fixtures |
| A2 | — | — | — | Pending | Compare old and new clients |
| A3 | — | — | — | Pending | Verify all grant combinations |
| R1 | — | — | — | Pending | Record artifacts, smoke test and rollback |

For S2, add a row per workload and build pair. Include the machine, SQLite
version, fixture seed and size, iteration count and cache conditions.

| Workload | Base / candidate SHA | IDs and total match | First ms | Warm p50 ms | Warm p95 ms | Decision |
| --- | --- | --- | --- | --- | --- | --- |
| Pending | — | — | — | — | — | — |

After each verified change, update the [plan handoff](PLAN.md#handoff) with
the next task and any prerequisite still outstanding.
