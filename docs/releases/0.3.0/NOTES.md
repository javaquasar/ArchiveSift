# ArchiveSift 0.3.0

## Search and saved torrent pages

- Torrent search is faster for longer text queries and selective actor filters.
  Result ordering, exact counts and the 40-card page size are preserved. Image
  search treats `%` and `_` as literal characters.
- Rate a whole gallery or torrent release from its result card. Minimum score
  and rating order are in the search bar. Torrents also have a manual download
  mark and a **Not downloaded** filter.
- **Search → Torrents → Reparse metadata** previews missing actors, directors,
  tags and categories for a selected card or all matching results. Review the
  proposed names and exclude cards or fields before applying. The library stores
  progress so you can stop and resume the job.
- An enabled WASM parser can replay a saved page if it can extract metadata
  from that single response. The report identifies missing captures, parsers
  that need another response and changes that require another preview. Apply
  respects manual removals and fills empty fields.

The [torrent guide](../../TORRENT_LIBRARY.md) covers rating, file filters and
the offline refresh workflow.

## Local MCP access

The bundled adapter returns gallery and torrent ratings, supports rating filters
and reports the manual download flag. The older newest-first image cursor still
works. **Settings → Agent access** offers independent permissions for downloads
and for rating and download-mark edits. Edit permission starts off in a new
session. See the [MCP guide](../../AGENT_CONTROL.md) for connection instructions,
query examples and the two setters.

## Upgrade and recovery

1. Close ArchiveSift and its adapters. Back up the SQLite library together with
   its associated media, exports and configuration before opening it with 0.3.0.
2. Extract the Windows distribution. Keep the desktop executable and MCP adapter
   together. The distribution includes the Firefox native bridge and its local
   install files. See the [Firefox bridge guide](../../FIREFOX_BRIDGE.md).
3. Open the existing library from **Settings → Storage**. Initialization adds
   metadata-refresh journals and discovers legacy torrent cards where needed.
   The installed WASM packages can compile again on their first load after the
   host version changes.
4. Open **Saved jobs** from **Reparse metadata** to resume or discard a suspended
   refresh. Stop and Discard preserve previously committed additions.

To roll back the executable, close 0.3.0 first. Use a copy of the upgraded
library with the previous version to check catalog access. Completed refresh
additions are ordinary catalog metadata. Pending refresh jobs are available in
0.3.0 when the upgraded library is reopened. To restore the exact pre-upgrade
catalog and files, restore the backup to a separate directory and select it in
Storage.

See [candidate verification](VERIFICATION.md#r1) for the checks and artifact
status.
