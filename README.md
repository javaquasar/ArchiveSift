# ArchiveSift

ArchiveSift is a Rust desktop application for collecting downloadable content into a searchable local archive. The current public adapter downloads images and metadata, stores them in SQLite, and provides filters for source, tags, actors, categories, and studios.

The repository ships with a self-contained demo website and demo scraper. External
adapters can be installed as WASM components or trusted native process packages
without rebuilding the application. See [extension architecture and UML](docs/EXTENSION_ARCHITECTURE.md).

## Features

- URL queue and clipboard monitoring
- Concurrent page processing and image downloads
- SQLite metadata and full text search
- [Knife catalog profile and legacy archive import preview](docs/knife-profile.md)
- Filters by source, tag, actor, category, and studio
- One rating per gallery or torrent release, with rating order and a minimum score in the search bar
- Manual torrent download marks and resumable [metadata refresh from saved pages](docs/TORRENT_LIBRARY.md#refresh-metadata-from-saved-pages)
- Local thumbnails and an image preview viewer
- Structured download folders
- Import and export tools, plus a read-only SQL workspace
- Static demo target for development and tests
- Signed extension packages, live updates, side-by-side versions and rollback in Extensions
- Reviewed single-card and batch torrent handoff to PeerLume, with a durable delivery journal and transfer status
- Default PeerLume download modes with per-batch overrides and confirmed mode setup before startup
- Embedded application icon shared by the main window, image viewer and auxiliary windows

## Demo download fixture

`demo-site/galleries/random-showcase-004/` contains six local generated PNG
files and every metadata selector supported by the public demo scraper. The
integration test serves this page from a local HTTP server, downloads all files,
creates thumbnails, persists metadata in SQLite, and verifies source and tag
filters without depending on external websites.

To check installation and operation of the production WASM demo parser separately:

```powershell
python scripts/test_extensions.py --wasm-demo-only
```

This builds a component without test-only behaviors, packages it, and runs
`tests/wasm_demo_site.rs` against the actual demo files. The checks verify registry
discovery, WASM selection over the built-in fallback, metadata, channel/model
listings, lazy API pagination, six distinct PNG downloads, SQLite and thumbnails.
Disabled, missing, corrupt and incompatible packages are also checked.

The `Demo Pages` workflow publishes `demo-site` to GitHub Pages after changes on
`main`. The `CI` workflow runs unit and integration tests and checks the
Windows distribution after uploading and extracting it.

## Build and run

Install the stable Rust toolchain, then run:

```powershell
cargo build --locked --release --bins
.\target\release\archive-sift.exe
```

See the [0.3.0 release notes](docs/releases/0.3.0/NOTES.md) for the distribution
contents, upgrade instructions and recovery steps.

The application icon is embedded in the executable and native windows. Editable
artwork, export instructions and the Linux desktop entry are in
[assets/icons](assets/icons/README.md).

**Scrape** puts the URL field, destination and queue on the main screen.
**More** opens file import and scrape options. The bottom bar shows queue
counts and opens **Operations** for failures, activity and PeerLume handoffs.

**Operations → Failed downloads** retains unsuccessful jobs across restarts.
Filter by reason and use **Retry** on a row, or set **Batch size** to retry the
oldest matching jobs. If the queue is paused, use **Resume** to start dispatch.
When a torrent file is temporarily unavailable, the card and any available
images and attachments are saved. The next attempt reuses saved files and
fetches any missing ones.
**Search** offers image and torrent results, with additional fields under
**Filters**. **SQL** opens the database console. **Extensions** manages parser
packages and their credentials. Choose a download folder in Scrape to enable
downloads. Search and SQL are available before setup.

Configure the optional local download-client connection under **Settings →
Integrations → PeerLume**. Setup, release scope, the wire contract and recovery
behavior are described in the [PeerLume integration release document](docs/releases/peerlume-integration.md).

**Search → Browse → By Date** follows the selected Site filter for group counts, oldest/newest
ordering and previous/next wraparound. Changing Site while browsing restarts at the
first matching group; All sites restores browsing across sources.

**Search → Images / Torrents → Director / Author** uses one shared attribution
filter for `director`, `author`, `photographer` and `creator` metadata. Select a
suggested name or enter its full name, then Run Search / Find torrents. Multiple
comma-separated names match any selected person; source, tags and other filters
still apply. Completion combines the whole library, removes duplicate names across
roles and supports case-insensitive Latin and Cyrillic input.
Names containing commas are quoted automatically when selected; manual input can
use double quotes around a name, for example `"Example, Author"`.
The original roles remain separate in metadata. Page-level credits apply to its
images; image-specific credits match that image and its parent torrent card.

Image search probes a bounded set of full-text matches before loading results:
empty and selective queries avoid scanning the whole archive, while common terms
keep the ordered pagination plan. Searches treat literal `%` and `_` as
ordinary characters. Creator completion waits 180 ms after typing
and caches the folded name catalog, refreshing it when SQLite reports a commit.
Background metadata requests are merged, bounded and cancelled when the search
changes. Responses match both the source page and image, preserving shared images.
If the general background queue is full, the UI reports a retryable error instead
of waiting for space in the queue.

**Settings → Agent access · MCP** grants agents access to the running application.
Enable queue changes and downloads or rating and download-mark edits separately
after granting read access. The bundled `archive-sift-mcp` stdio adapter attaches
to the current application using a session token. See [connection instructions
and permissions](docs/AGENT_CONTROL.md).

Open **Settings → Storage** to select the download folder, open an existing
SQLite library or create a new one, and optionally choose a separate thumbnail
folder. **Save and apply** validates and saves the selection without restarting.
Applying waits until downloads and database operations are idle. Changing paths
does not move existing files; when opening another library, select both its
database and its download folder. The Settings tab also displays the actual
configuration file path. Local settings remain excluded from Git.

For development:

```powershell
rustup target add wasm32-unknown-unknown
python scripts/test_extensions.py
cargo run
```

Torrent pages are available in **Search → Torrents**, including cards without
images. Select a primary studio, edit tags/categories and confirm file moves in
the card editor. See [Torrent library](docs/TORRENT_LIBRARY.md) for storage layout,
migration, recovery and test details.

**Settings → Appearance** saves the theme, control density and interface scale.
**Settings → Advanced** opens the JSON editor with schema-based completion and
validation. Use **Credentials** on an extension card to store its declared
keys in the system password store. See the [configuration editor](docs/CONFIGURATION_EDITOR.md)
and [extension manager guide](docs/EXTENSION_MANAGER.md).

## Adding a scraper

Use the versioned `archive-sift-scraper-api` contract and the public example in
`plugins/demo-parser`. Package HTML/API parsers as WASM components; package
browser automation as a trusted native process implementing the same contract.
Install packages under `%APPDATA%\ArchiveSift\plugins` on Windows, or
`$XDG_DATA_HOME/ArchiveSift/plugins` on Linux (falling back to
`$HOME/.local/share/ArchiveSift/plugins`). Set `ARCHIVESIFT_PLUGIN_DIR` to override
the location. Enable the package in its `plugin.json` and restart;
native packages also require `trusted: true`.

Built-in `ContentScraper` registration remains available for demo/system modules.
The [architecture document](docs/EXTENSION_ARCHITECTURE.md) contains installation
commands, manifests, WIT, JSON-RPC examples, trust boundaries and the test matrix.
Its [performance section](docs/EXTENSION_ARCHITECTURE.md#performance-analysis-and-implemented-changes)
records the implemented optimizations, local measurements and the repeatable
`extension_benchmark` example.

The shared application code does not require credentials. Adapters that need authentication should keep credentials outside source control and scope them to the exact destination host.
Host 0.2.0 supports exact-origin/path HTTP header injection from Windows Credential
Manager using local credential bindings. Secrets are never included in WASM
packages. See the architecture document for configuration and template packaging.

## Repository layout

- `src/scraper` — scraper interface, registry, and demo adapter
- `src/scraper/extensions` — dynamic discovery, permissions, WASM and process runtimes
- `crates/scraper-api` — independent protocol SDK and typed WIT contract
- `plugins/demo-parser` — public HTML/API extension compiled for either runtime
- `tools/plugin-packager` — validated component packaging and manifest generation
- `docs/EXTENSION_ARCHITECTURE.md` — architecture and UML diagrams
- [Release plans](docs/releases/README.md) — implementation tasks, verification procedures and release history
- `src/services` — queue, download, search, and thumbnail services
- `src/db` — SQLite persistence and queries
- `src/ui` — desktop interface
- `demo-site` — safe static pages for parser development

## Security

Do not commit credentials, session data, private fixtures, downloaded media, or local databases. See [SECURITY.md](SECURITY.md) for reporting guidance.
