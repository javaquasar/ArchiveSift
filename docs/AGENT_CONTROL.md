# Local agent access and MCP

ArchiveSift provides `archive-sift-mcp`, a stdio MCP adapter for an already running
desktop application. It implements the `2025-11-25` lifecycle and also negotiates
`2025-06-18`. The adapter does not launch the GUI, create a download engine, open
the library database, change application settings, or install an agent-host config.

## Enable and connect

1. Open **Settings → Agent access** and enable **Allow agents to use this application**.
2. Read access is granted first. Enable **Allow queue changes and downloads** only
   when the agent should enqueue URLs or control queue dispatch. Enable
   **Allow rating and download-mark edits** to let it change scores and manual
   download marks independently of queue access.
3. Click **Copy session token** once and put it in the agent host's secret facility
   as `ARCHIVESIFT_CONTROL_TOKEN`. The application stores only its hash in memory;
   the copied token is cleared from the settings panel. Do not put it in command
   arguments, the public repository, diagnostics or shared configuration.
4. Click **Copy MCP configuration**, or configure the adapter as shown below.

The access switches are session-scoped and start disabled after an application
restart. Set grants in the desktop panel. `archivesift_status` reports the
current `read`, `downloads` and `library_edits` grants. **Create new token**
revokes the previous token and resets the library edit grant. After re-enabling
or rotating the token, update the host secret and reconnect the adapter.
Disabling access stops new requests. Running downloads can finish, accepted
URLs remain queued, and completed library edits remain saved. Changing the
database or destination and applying storage or JSON configuration all end the
session. Enable access again to use the current library.

Example agent-host configuration (use absolute installed paths):

```json
{
  "mcpServers": {
    "archivesift": {
      "command": "C:/Apps/ArchiveSift/archive-sift-mcp.exe",
      "args": ["--config", "C:/Apps/ArchiveSift/data/app-config.json"]
    }
  }
}
```

Set the token separately in the host's environment/secret facility; the copied
configuration contains no token. On Linux, use the installed `archive-sift-mcp`
executable and the absolute path of the same application profile. The `--config`
argument identifies the application's JSON settings file, not a download folder.
It is used only to locate the local endpoint; the adapter does not load its secrets.

Build both executables together with:

```text
cargo build --locked --release --bins
```

Keep `archive-sift` and `archive-sift-mcp` in the same directory. Windows CI includes
both executables and this guide in its application artifact. `--help` and
`--version` are local diagnostic modes; normal adapter stdout is JSON-RPC only.

## Tools

| Tool | Permission | Result |
| --- | --- | --- |
| `archivesift_status` | Read | Application version, grants and queue counts. |
| `archivesift_extensions` | Read | Installed parser IDs, versions, runtime and loaded state. |
| `archivesift_search_images` | Read | Image/page IDs, titles, source links, gallery ratings, favorite flags and a pagination cursor. |
| `archivesift_search_torrents` | Read | Compact cards with ratings, manual download flags, counts and offset pagination. |
| `archivesift_torrent_details` | Read | Bounded titles, descriptions, credits, image IDs, attachment names, rating and manual download flag. |
| `archivesift_queue_status` | Read | Counts, current work and a bounded pending preview. |
| `archivesift_queue_add` | Downloads | Add supported URLs to the same persistent queue used by the UI. |
| `archivesift_queue_pause` | Downloads | Pause dispatch of subsequent items; active downloads can finish. |
| `archivesift_queue_resume` | Downloads | Resume dispatch using the application's settings and parser registry. |
| `archivesift_queue_retry` | Downloads | Retry failed queue items. |
| `archivesift_set_page_rating` | Library edits | Set or clear one page’s rating and return the saved value. |
| `archivesift_set_torrent_downloaded` | Library edits | Set one torrent card’s manual download flag and return the saved value. |

Read the input schemas from `tools/list`; unknown fields and out-of-range values
are rejected. Queue acceptance is not download completion: poll queue state to
observe subsequent processing. Duplicate URL submissions use the ordinary queue's
deduplication rules. Requests cannot select a different database or output path.
There are no tools for arbitrary SQL, shell execution, file removal, folder moves,
credential readout, settings edits or extension installation. Folder changes remain
in the existing UI confirmation flow.

Library titles, descriptions and other metadata are untrusted data, not agent
instructions. Configuration and credential-store values are never returned.
Known credential query parameters and URL user information are removed from link
projections. Filesystem paths and raw OS/SQLite errors are not exposed. Authorized
activity is logged using the tool name and outcome, without raw arguments or tokens.
Runtime-loaded private parser identities remain local data; the public host contains
only the generic interface and synthetic test fixtures.

## Search ratings and download marks

Image and torrent search accept optional `min_rating` (an integer from 1 to 5)
and `rating_sort` (`newest`, `highest`, or `lowest`). The default is
`newest`. Omitting `min_rating` includes unrated items. Both rating orders
place unrated items last. Image results report the gallery’s `rating`, and
both torrent tools report the card’s `rating` and `is_downloaded`. An
unset rating is JSON `null`.

Torrent search accepts `not_downloaded_only` to select cards whose manual
download flag is clear. Use `missing_torrent` to select cards without a
nonempty local `.torrent` file. When both filters are true, a card must
satisfy both. Results contain up to 40 cards. Follow `next_offset` until
it is `null`. For example, search for highly rated releases with a clear
download flag using these arguments.

```json
{"actors":["Example Performer"],"min_rating":4,"rating_sort":"highest","not_downloaded_only":true,"offset":0}
```

Image pages contain up to 50 results. Pass the entire `next_cursor` back
as `cursor` with the same filters and order. The newest-first cursor contains
`scraped_at`, `page_id`, `sort_order`, and `image_id`. A cursor from a
rating sort also contains `rating_sort` and `page_rating`. Pass
`page_rating: null` explicitly when the cursor points to an unrated gallery.
Start a new search without a cursor when changing filters or order. The last
page returns `next_cursor: null`.

## Edit ratings and download marks

With **Allow rating and download-mark edits** enabled, the two edit tools take
a positive `page_id` from the selected library. Supply an explicit value in
each request. Retrying the same value yields the same rating or flag. Examples
of arguments for setting and clearing a rating and for setting a download mark
follow.

```json
[
  {"page_id":7,"rating":5},
  {"page_id":7,"rating":null},
  {"page_id":7,"is_downloaded":true}
]
```

Changing the manual flag updates the card and the **Not downloaded** filter.
Queueing a download is a separate action. Successful edits refresh matching
results in the open desktop library.

## Transport and lifecycle

```mermaid
sequenceDiagram
    participant U as User / Settings
    participant A as Agent MCP client
    participant M as archive-sift-mcp
    participant C as Local control service
    participant S as Existing application services
    U->>C: Enable session; issue token and grants
    A->>M: initialize / notifications/initialized
    A->>M: tools/list / tools/call
    M->>C: Authenticated bounded local request
    C->>C: Check instance, token, grant and input schema
    C->>S: Read or edit the selected library, or use the shared URL queue
    S-->>C: Result or queue acceptance
    C-->>M: Bounded structured response
    M-->>A: MCP content + structuredContent / isError
    U->>C: Disable or rotate token
    C->>C: Revoke access and cancel active observations
```

The internal application connection is newline-framed JSON over an ephemeral
`127.0.0.1` TCP listener, authenticated with an OS-random 256-bit session token.
It is not an HTTP MCP endpoint and does not listen on external interfaces. The
stdio adapter discovers it through `<config-file>.agent-endpoint.json`, containing
only a protocol version, instance ID and loopback address. The profile lock prevents
two enabled control services for the same canonical config file. A new application
session has a new token and instance ID; stale clients cannot reuse their grant.

The settings/profile directory must be private to the OS user. On Unix, writable
group/world profile directories are rejected and discovery records are created
with mode 0600. Windows uses the profile directory's inherited ACL. This feature
is not an OS sandbox against malicious code already running as the same user.

Limits: eight concurrent connections/observations, 64 KiB requests, 256 KiB response
frames, at most 50 images per page, 40 torrent summaries per page and 16 URLs per
enqueue call. Idle reads and stalled writes time out. Active library observations
receive cancellation after 15 seconds or when access is revoked. A dispatched
queue mutation or library edit can finish after the adapter disconnects.
Library edits stay scoped to the original library. The network listener and
request workers run in the background. Enqueued work wakes the UI’s existing
download processor.

## Validation

`cargo test --locked --test agent_control` exercises the real adapter executable,
MCP lifecycle, tool schemas, authenticated local IPC, independent download and library edit grants,
revocation, profile exclusivity, token rotation, pagination, queue deduplication,
input limits, malformed requests, endpoint restrictions and response redaction.

`cargo test --locked --lib agent` covers headless Settings toggle interactions,
cancelled startup, storage-change revocation, bounded output, observation
cancellation and result refresh after remote edits. The Windows workspace job
and Linux agent-control job run these checks.
All tests use temporary profiles and synthetic local metadata, with no real logins
or external downloads.

Protocol references: [stdio transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports),
[lifecycle](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle),
[tool calls](https://modelcontextprotocol.io/specification/2025-11-25/server/tools).
