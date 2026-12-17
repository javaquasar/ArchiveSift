# Firefox torrent import

Use the ArchiveSift button in Firefox on an enabled torrent topic. The button sends the topic directly to the local application and copies the canonical topic link. If the topic is behind a browser challenge, complete it in the same tab. Once the page shows its download link, Firefox downloads the file with its current session. ArchiveSift imports the verified file into the matching card and uses the open page to import metadata and images.

The button shows **WAIT** while the topic is waiting for its link, **GET** during the download, **IMG** during image import or if image import needs attention, and **OK** after import. Click the button again if Firefox removed its temporary access to the tab during navigation. For an existing torrent card, clicking the button imports its page and images using the saved torrent file.

## Setup

1. Build the native host with `cargo build --release --bin archive-sift-firefox`.
2. Register it for the current user with the command below. Use the workspace you open for the ArchiveSift desktop app. Set the download directory to the one Firefox uses.
3. For local testing, open `about:debugging#/runtime/this-firefox` in Firefox, select **Load Temporary Add-on**, and choose `browser/firefox/manifest.json`. Firefox removes the temporary add-on at restart. Persistent distribution requires a signed add-on.

```powershell
python scripts/install_firefox_bridge.py --host target/release/archive-sift-firefox.exe --archive-root . --downloads-root "$env:USERPROFILE/Downloads" --routes /path/to/local-firefox-routes.json
```

On Linux use `target/release/archive-sift-firefox` as the host path. The installer registers the allowed add-on ID in Firefox's per-user native manifest.

The routes file is a local JSON array. A route specifies the exact HTTPS origin, topic path, attachment path, and shared topic parameter. Keep real route files outside the public project.

```json
[
  {
    "origin": "https://example.test",
    "topic_path": "/forum/topic",
    "download_path": "/forum/download",
    "topic_parameter": "id",
    "page_selector": "article"
  }
]
```

The optional `page_selector` identifies the visible topic content. It lets Firefox capture a page for an existing torrent card even when the website hides its torrent download link.

The add-on uses temporary access to the clicked tab. Native Messaging carries the topic request, the resulting file location, and the page markup after filtering out scripts and form controls. The native host requires a matching, unexpired request and a file in that request's folder under Firefox Downloads. The existing torrent importer validates the file. The installed site plugin parses the page and existing image host permissions apply to downloads. Browser markup is processed in memory. Browser credentials stay in Firefox.

`cargo test --lib firefox_torrents` and `node --test browser/firefox/background.test.js` cover route binding, completion, and rejected downloads.
