use archive_sift::{
    agent_control::{
        adapter::{McpState, MCP_PROTOCOL},
        specs,
        transport::{self, AgentSession},
        wire::{
            ErrorCode, Request, Response, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, PROTOCOL_VERSION,
        },
    },
    app::AppConfig,
    db::{Database, QueryCancellation},
    models::{
        MetadataAttribute, RatingOptions, RatingSort, ScrapedImage, ScrapedItem, SearchQuery,
        TorrentQuery,
    },
    scraper::ScraperRegistry,
    services::{SearchService, UrlQueueService},
    ui::UiLog,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Arc,
};

#[path = "support/search_fixture.rs"]
mod search_fixture;

const TOOL_NAMES: [&str; 12] = [
    "archivesift_status",
    "archivesift_extensions",
    "archivesift_search_images",
    "archivesift_search_torrents",
    "archivesift_torrent_details",
    "archivesift_queue_status",
    "archivesift_queue_add",
    "archivesift_queue_pause",
    "archivesift_queue_resume",
    "archivesift_queue_retry",
    "archivesift_set_page_rating",
    "archivesift_set_torrent_downloaded",
];
const SET_RATING: &str = "archivesift_set_page_rating";
const SET_DOWNLOADED: &str = "archivesift_set_torrent_downloaded";

struct Fixture {
    _root: tempfile::TempDir,
    profile: PathBuf,
    config: AppConfig,
    queue: Arc<UrlQueueService>,
    log: UiLog,
    page_id: i64,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("agent profile");
        fs::create_dir(&directory).unwrap();
        let profile = directory.join("app-config.json");
        let mut config = AppConfig {
            database_path: root.path().join("library.sqlite3").display().to_string(),
            download_folder: root.path().join("downloads").display().to_string(),
            clipboard_listener_enabled: false,
            ..AppConfig::default()
        };
        config.extension_settings.insert(
            "example.parser".into(),
            json!({"password":"test-fixture-private-value"}),
        );
        config.save_to(&profile).unwrap();
        fs::create_dir(&config.download_folder).unwrap();
        let db = Database::new(&config.database_path);
        db.initialize().unwrap();
        let attribute = |kind: &str, value: &str| MetadataAttribute {
            kind: kind.into(),
            label: kind.into(),
            value: value.into(),
            source_url: None,
            is_female: None,
        };
        let page = ScrapedItem {
            site_key: "example".into(),
            page_url: "https://example.test/topic?t=7&token=test-fixture-private-value".into(),
            title: "Example card".into(),
            raw_html: String::new(),
            images: (0..3)
                .map(|i| ScrapedImage {
                    source_url: format!("https://example.test/image/{i}.jpg"),
                    preview_url: None,
                    alt_text: None,
                    width: None,
                    height: None,
                    sort_order: i,
                    local_file_path: None,
                })
                .collect(),
            attributes: vec![
                attribute("content_title", "Example movie"),
                attribute("actor", "Example Actor"),
                attribute("director", "Example Creator"),
                attribute("date", "2020"),
                attribute("tag", "Restored"),
                attribute("genre", "Drama"),
                attribute("description", "Full description"),
                attribute("api_key", "test-fixture-private-value"),
                attribute(
                    "magnet",
                    "magnet:?xt=urn:btih:0123456789012345678901234567890123456789",
                ),
            ],
        };
        let page_id = db.upsert_scraped_item(&page).unwrap().page_id;
        let queue = Arc::new(UrlQueueService::with_registry_and_queue_path(
            ScraperRegistry::with_public_scrapers(),
            root.path().join("queue.sqlite3"),
        ));
        Self {
            _root: root,
            profile,
            config,
            queue,
            log: UiLog::default(),
            page_id,
        }
    }
    fn session(&self) -> (AgentSession, zeroize::Zeroizing<String>) {
        AgentSession::start(
            self.config.clone(),
            Arc::clone(&self.queue),
            &self.profile,
            self.log.clone(),
            Arc::new(|| {}),
        )
        .unwrap()
    }
    fn call(&self, token: &str, name: &str, args: Value) -> Response {
        transport::call(&self.profile, token, name, args).unwrap()
    }
}

struct McpStdio {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    id: u64,
}

impl McpStdio {
    fn start(fixture: &Fixture, token: &str, protocol: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_archive-sift-mcp"))
            .arg("--config")
            .arg(&fixture.profile)
            .env("ARCHIVESIFT_CONTROL_TOKEN", token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            stdin,
            stdout,
            id: 0,
        };
        let initialize = client.request("initialize", json!({
            "protocolVersion":protocol,"capabilities":{},"clientInfo":{"name":"fixture","version":"1"}
        }));
        assert_eq!(initialize["result"]["protocolVersion"], protocol);
        client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        client
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}));
        let mut line = String::new();
        assert!(
            self.stdout.read_line(&mut line).unwrap() > 0,
            "missing response to {method}"
        );
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], self.id);
        reply
    }

    fn call_raw(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let mut reply = self.call_raw(name, arguments);
        let result = &mut reply["result"];
        assert_eq!(result["isError"], false, "{name} failed: {result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        let structured = serde_json::from_str::<Value>(text).unwrap();
        assert!(text.len() < MAX_RESPONSE_BYTES);
        assert_eq!(structured, result["structuredContent"]);
        result["structuredContent"].take()
    }

    fn finish(mut self) {
        drop(self.stdin.take());
        let mut trailing = String::new();
        self.stdout.read_to_string(&mut trailing).unwrap();
        assert!(self.child.wait().unwrap().success());
        assert!(trailing.is_empty());
        let mut errors = Vec::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut errors)
            .unwrap();
        assert!(errors.is_empty());
    }
}

impl Drop for McpStdio {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn live_session_defaults_off_requires_a_token_and_never_exposes_secrets_or_paths() {
    let fixture = Fixture::new();
    let (session, token) = fixture.session();
    assert!(!session.service().enabled());
    assert_eq!(
        fixture.call(&token, "archivesift_status", json!({})).error,
        Some(ErrorCode::Disabled)
    );
    session.service().activate(false);
    assert_eq!(
        fixture
            .call("invalid", "archivesift_status", json!({}))
            .error,
        Some(ErrorCode::Unauthorized)
    );
    let endpoint = fs::read_to_string(transport::endpoint_path(&fixture.profile).unwrap()).unwrap();
    assert!(!endpoint.contains(token.as_str()));
    let status = fixture.call(&token, "archivesift_status", json!({}));
    assert_eq!(
        status.result.as_ref().unwrap()["grants"],
        json!({"read":true,"downloads":false,"library_edits":false})
    );
    let images = fixture.call(
        &token,
        "archivesift_search_images",
        json!({"text":"Example","limit":1}),
    );
    let images = images.result.unwrap();
    assert_eq!(images["items"].as_array().unwrap().len(), 1);
    let next = fixture
        .call(
            &token,
            "archivesift_search_images",
            json!({"text":"Example","limit":1,"cursor":images["next_cursor"]}),
        )
        .result
        .unwrap();
    assert_ne!(images["items"][0]["image_id"], next["items"][0]["image_id"]);
    let torrents = fixture
        .call(
            &token,
            "archivesift_search_torrents",
            json!({"title":"ple mov","actors":["Actor"],"creators":["Example Creator"],
                "year":"2020-2022","tags":["Restored"],"genres":["Drama"],"missing_torrent":true}),
        )
        .result
        .unwrap();
    assert_eq!(torrents["total"], 1);
    let details = fixture
        .call(
            &token,
            "archivesift_torrent_details",
            json!({"page_id":fixture.page_id}),
        )
        .result
        .unwrap();
    assert_eq!(details["description"], "Full description");
    assert_eq!(details["page_url"], "https://example.test/topic?t=7");
    assert_eq!(details["image_count"], 3);
    for response in [
        serde_json::to_value(status).unwrap(),
        images,
        next,
        torrents,
        details,
    ] {
        let text = response.to_string();
        assert!(!text.contains("test-fixture-private-value"));
        assert!(!text.contains(token.as_str()));
        assert!(!text.contains(&fixture.config.database_path));
        assert!(!text.contains(&fixture.config.download_folder));
    }
    assert!(!fixture
        .log
        .snapshot()
        .join(" ")
        .contains("test-fixture-private-value"));
    session.service().disable();
    assert_eq!(
        fixture.call(&token, "archivesift_status", json!({})).error,
        Some(ErrorCode::Disabled)
    );
}

#[test]
fn queue_mutations_require_a_separate_revocable_grant_and_use_the_existing_queue() {
    let fixture = Fixture::new();
    let (session, token) = fixture.session();
    session.service().activate(false);
    let add = json!({"urls":["https://demo.example.test/galleries/queued/"]});
    assert_eq!(
        fixture
            .call(&token, "archivesift_queue_add", add.clone())
            .error,
        Some(ErrorCode::PermissionDenied)
    );
    assert_eq!(fixture.queue.snapshot_light().pending_total, 0);
    session.service().set_download_permission(true);
    let response = fixture.call(&token, "archivesift_queue_add", add.clone());
    assert_eq!(response.result.unwrap()["queued"], 1);
    assert_eq!(fixture.queue.snapshot_light().pending_total, 1);
    assert!(session.service().take_processor_request());
    assert_eq!(
        fixture
            .call(&token, "archivesift_queue_add", add)
            .result
            .unwrap()["queued"],
        0
    );
    fixture.call(&token, "archivesift_queue_pause", json!({}));
    assert!(fixture.queue.is_paused());
    fixture.call(&token, "archivesift_queue_resume", json!({}));
    assert!(!fixture.queue.is_paused());
    session.service().set_download_permission(false);
    assert_eq!(
        fixture
            .call(&token, "archivesift_queue_pause", json!({}))
            .error,
        Some(ErrorCode::PermissionDenied)
    );
    assert!(fixture
        .call(&token, "archivesift_queue_status", json!({}))
        .error
        .is_none());
    assert_eq!(
        fixture
            .call(&token, "set_agent_access", json!({"enabled":true}))
            .error,
        Some(ErrorCode::InvalidArguments)
    );
    assert_eq!(
        fixture
            .call(&token, "archivesift_status", json!({"confirmed":true}))
            .error,
        Some(ErrorCode::InvalidArguments)
    );
    assert_eq!(
        fixture
            .call(
                &token,
                "archivesift_search_images",
                json!({"database_path":"other.sqlite3"})
            )
            .error,
        Some(ErrorCode::InvalidArguments)
    );
    assert_eq!(
        fixture
            .call(&token, "archivesift_search_images", json!({"limit":51}))
            .error,
        Some(ErrorCode::InvalidArguments)
    );
}

#[test]
fn profile_lock_token_rotation_and_shutdown_prevent_stale_or_competing_sessions() {
    let fixture = Fixture::new();
    let (session, old) = fixture.session();
    session.service().activate(true);
    assert!(matches!(
        AgentSession::start(
            fixture.config.clone(),
            Arc::clone(&fixture.queue),
            &fixture.profile,
            fixture.log.clone(),
            Arc::new(|| {})
        ),
        Err(ErrorCode::Busy)
    ));
    let service = Arc::clone(session.service());
    drop(session);
    assert!(!service.enabled());
    assert!(!transport::endpoint_path(&fixture.profile).unwrap().exists());
    assert!(matches!(
        transport::call(&fixture.profile, &old, "archivesift_status", json!({})),
        Err(ErrorCode::NotRunning)
    ));
    let (next, new) = fixture.session();
    next.service().activate(false);
    assert_eq!(
        fixture.call(&old, "archivesift_status", json!({})).error,
        Some(ErrorCode::Unauthorized)
    );
    assert!(fixture
        .call(&new, "archivesift_status", json!({}))
        .error
        .is_none());
    let mut changed = fixture.config.clone();
    changed.database_path = "other.sqlite3".into();
    assert!(!next.service().bound_to(&changed));
}

#[test]
fn schemas_and_mcp_lifecycle_reject_invalid_or_uninitialized_operations() {
    assert_eq!(
        specs::tools()
            .iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>(),
        TOOL_NAMES
    );
    let mut state = McpState::default();
    let mut calls = 0;
    let mut invoke = |_: &str, _: Value| {
        calls += 1;
        Ok(Response::success("example", json!({"ok":true})))
    };
    let before = state
        .dispatch(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            &mut invoke,
        )
        .unwrap();
    assert!(before["error"].is_object());
    state.dispatch(&json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}),&mut invoke).unwrap();
    assert!(state
        .dispatch(
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
            &mut invoke
        )
        .unwrap()["error"]
        .is_object());
    assert!(state
        .dispatch(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            &mut invoke
        )
        .is_none());
    let response = state
        .dispatch(
            &json!({"jsonrpc":"2.0","id":4,"method":"tools/list"}),
            &mut invoke,
        )
        .unwrap();
    assert_eq!(
        response["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        TOOL_NAMES
    );
    let invalid=state.dispatch(&json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"archivesift_queue_add","arguments":{"urls":[]}}}),&mut invoke).unwrap();
    assert_eq!(invalid["error"]["code"], -32602);
    assert!(state.dispatch(&json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"archivesift_queue_resume"}}),&mut invoke).is_none());
    let good=state.dispatch(&json!({"jsonrpc":"2.0","id":"call","method":"tools/call","params":{"name":"archivesift_status"}}),&mut invoke).unwrap();
    assert_eq!(good["result"]["structuredContent"]["ok"], true);
    assert_eq!(calls, 1);
    assert!(specs::find("archivesift_search_torrents")
        .unwrap()
        .validate(&json!({"year":"oops"}))
        .is_err());
}

#[test]
fn real_mcp_executable_uses_json_rpc_only_and_attaches_without_starting_an_engine() {
    let fixture = Fixture::new();
    let (session, token) = fixture.session();
    session.service().activate(false);
    let legacy_order = Database::new(&fixture.config.database_path)
        .search_images(&SearchQuery::default())
        .unwrap();
    for protocol in ["2025-06-18", MCP_PROTOCOL] {
        let mut client = McpStdio::start(&fixture, &token, protocol);
        let listed = client.request("tools/list", json!({}));
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            TOOL_NAMES
        );
        for (name, field, property_type) in [
            (SET_RATING, "rating", json!(["integer", "null"])),
            (SET_DOWNLOADED, "is_downloaded", json!("boolean")),
        ] {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            let annotations = &tool["annotations"];
            assert_eq!(annotations["readOnlyHint"], false);
            assert_eq!(annotations["destructiveHint"], false);
            assert_eq!(annotations["idempotentHint"], true);
            assert_eq!(annotations["openWorldHint"], false);
            let schema = &tool["inputSchema"];
            assert_eq!(schema["required"], json!(["page_id", field]));
            assert_eq!(
                schema["properties"]["page_id"],
                json!({"type":"integer","minimum":1})
            );
            assert_eq!(schema["properties"][field]["type"], property_type);
            assert_eq!(schema["additionalProperties"], false);
        }
        let schema = |name| &tools.iter().find(|tool| tool["name"] == name).unwrap()["inputSchema"];
        for name in ["archivesift_search_images", "archivesift_search_torrents"] {
            let schema = schema(name);
            assert_eq!(schema["required"], json!([]));
            let properties = &schema["properties"];
            assert_eq!(properties["min_rating"]["type"], "integer");
            assert_eq!(properties["min_rating"]["minimum"], 1);
            assert_eq!(properties["min_rating"]["maximum"], 5);
            assert_eq!(properties["rating_sort"]["type"], "string");
            assert_eq!(
                properties["rating_sort"]["enum"],
                json!(["newest", "highest", "lowest"])
            );
            assert_eq!(properties["rating_sort"]["default"], "newest");
        }
        let torrent_properties = &schema("archivesift_search_torrents")["properties"];
        assert_eq!(torrent_properties["not_downloaded_only"]["type"], "boolean");
        assert_eq!(torrent_properties["not_downloaded_only"]["default"], false);
        let image_properties = &schema("archivesift_search_images")["properties"];
        assert_eq!(image_properties["limit"]["maximum"], 50);
        let cursor = &image_properties["cursor"];
        assert_eq!(
            cursor["required"],
            json!(["scraped_at", "page_id", "sort_order", "image_id"])
        );
        assert_eq!(
            cursor["properties"]["rating_sort"]["enum"],
            json!(["highest", "lowest"])
        );
        assert_eq!(
            cursor["properties"]["page_rating"]["type"],
            json!(["integer", "null"])
        );
        assert_eq!(cursor["properties"]["page_rating"]["minimum"], 1);
        assert_eq!(cursor["properties"]["page_rating"]["maximum"], 5);
        assert_eq!(cursor["additionalProperties"], false);

        let status = client.call("archivesift_status", json!({}));
        assert_eq!(status["application"], "ArchiveSift");
        let refused = client.call_raw("archivesift_queue_resume", json!({}));
        assert_eq!(refused["result"]["isError"], true);
        let first = client.call(
            "archivesift_search_images",
            json!({"text":"Example","limit":1}),
        );
        let legacy = first["next_cursor"].as_object().unwrap();
        assert_eq!(legacy.len(), 4);
        for key in ["scraped_at", "page_id", "sort_order", "image_id"] {
            assert!(legacy.contains_key(key));
        }
        assert!(first["items"][0].get("rating").unwrap().is_null());
        let second = client.call(
            "archivesift_search_images",
            json!({
                "text":"Example","limit":1,"cursor":first["next_cursor"]
            }),
        );
        assert_eq!(first["items"][0]["image_id"], legacy_order[0].image_id);
        assert_eq!(second["items"][0]["image_id"], legacy_order[1].image_id);
        let serialized = serde_json::to_string(&json!([status, first, second])).unwrap();
        assert!(!serialized.contains(token.as_str()));
        assert!(!serialized.contains("test-fixture-private-value"));
        assert!(!serialized.contains("library.sqlite3"));
        client.finish();
    }
    assert_eq!(fixture.queue.snapshot_light().pending_total, 0);
}

fn assert_tool_error(client: &mut McpStdio, name: &str, arguments: Value, expected: ErrorCode) {
    let response = client.call_raw(name, arguments);
    let result = &response["result"];
    assert_eq!(result["isError"], true, "{response}");
    assert_eq!(
        result["structuredContent"],
        json!({
            "error": {"code":expected,"message":expected.message()}
        })
    );
    assert_eq!(
        result["content"][0]["text"].as_str().unwrap(),
        result["structuredContent"].to_string()
    );
}

#[test]
fn mcp_download_and_library_edit_permissions_are_independent_and_writes_are_retryable() {
    for (downloads, library_edits) in [(false, false), (true, false), (false, true), (true, true)] {
        let fixture = Fixture::new();
        let id = fixture.page_id;
        let db = Database::new(&fixture.config.database_path);
        let before = db.torrent_card(id).unwrap();
        let (session, token) = fixture.session();
        let service = session.service();
        service.activate(downloads);
        assert!(!service.allow_library_edits());
        service.set_library_edit_permission(library_edits);
        let mut client = McpStdio::start(&fixture, &token, MCP_PROTOCOL);
        let status = client.call("archivesift_status", json!({}));
        assert_eq!(
            status["grants"],
            json!({
                "read":true,"downloads":downloads,"library_edits":library_edits
            })
        );
        assert_eq!(
            client.call("archivesift_search_torrents", json!({}))["total"],
            1
        );
        if downloads {
            assert_eq!(
                client.call("archivesift_queue_pause", json!({}))["paused"],
                true
            );
        } else {
            assert_tool_error(
                &mut client,
                "archivesift_queue_pause",
                json!({}),
                ErrorCode::PermissionDenied,
            );
        }

        for value in [Some(5), None, Some(4)] {
            let args = json!({"page_id":id,"rating":value});
            for _ in 0..2 {
                if library_edits {
                    assert_eq!(client.call(SET_RATING, args.clone()), args);
                    assert_eq!(db.torrent_card(id).unwrap().rating, value);
                } else {
                    assert_tool_error(
                        &mut client,
                        SET_RATING,
                        args.clone(),
                        ErrorCode::PermissionDenied,
                    );
                }
            }
        }
        for value in [true, false, true] {
            let args = json!({"page_id":id,"is_downloaded":value});
            for _ in 0..2 {
                if library_edits {
                    assert_eq!(client.call(SET_DOWNLOADED, args.clone()), args);
                    assert_eq!(db.torrent_card(id).unwrap().is_downloaded, value);
                } else {
                    assert_tool_error(
                        &mut client,
                        SET_DOWNLOADED,
                        args.clone(),
                        ErrorCode::PermissionDenied,
                    );
                }
            }
        }
        let persisted = Database::new(&fixture.config.database_path)
            .torrent_card(id)
            .unwrap();
        assert_eq!(persisted.rating, library_edits.then_some(4));
        assert_eq!(persisted.is_downloaded, library_edits);
        assert_eq!(persisted.directory, before.directory);
        assert_eq!(persisted.revision, before.revision);
        assert_eq!(persisted.attachments.len(), before.attachments.len());
        assert_eq!(fixture.queue.snapshot_light().pending_total, 0);
        assert!(!service.take_processor_request());
        client.finish();
    }
}

#[test]
fn mcp_rejects_bad_edit_targets_and_revokes_library_edits_on_disable_and_new_session() {
    let fixture = Fixture::new();
    let db = Database::new(&fixture.config.database_path);
    let gallery = db
        .upsert_scraped_item(&ScrapedItem {
            site_key: "example".into(),
            page_url: "https://example.test/gallery/one".into(),
            title: "Gallery without a torrent".into(),
            raw_html: String::new(),
            images: vec![],
            attributes: vec![],
        })
        .unwrap()
        .page_id;
    let id = fixture.page_id;
    let (session, token) = fixture.session();
    session.service().activate(true);
    session.service().set_library_edit_permission(true);
    let mut client = McpStdio::start(&fixture, &token, "2025-06-18");
    for args in [
        json!({"page_id": id}),
        json!({"page_id": 0,"rating":5}),
        json!({"page_id":-1,"rating":5}),
        json!({"page_id":"1","rating":5}),
        json!({"page_id":id,"rating":0}),
        json!({"page_id":id,"rating":6}),
        json!({"page_id":id,"rating":"4"}),
        json!({"page_id":id,"rating":2.5}),
    ] {
        assert_invalid_arguments(&mut client, SET_RATING, args);
    }
    for args in [
        json!({"page_id": id}),
        json!({"page_id": id,"is_downloaded": null}),
        json!({"page_id":0,"is_downloaded":true}),
        json!({"page_id":-1,"is_downloaded":true}),
        json!({"page_id":id,"is_downloaded":"true"}),
        json!({"page_id":id,"is_downloaded":1}),
    ] {
        assert_invalid_arguments(&mut client, SET_DOWNLOADED, args);
    }
    assert_tool_error(
        &mut client,
        SET_RATING,
        json!({"page_id":i64::MAX,"rating":5}),
        ErrorCode::OperationFailed,
    );
    assert_tool_error(
        &mut client,
        SET_DOWNLOADED,
        json!({"page_id":gallery,"is_downloaded":true}),
        ErrorCode::OperationFailed,
    );
    assert_eq!(db.torrent_card(id).unwrap().rating, None);
    assert!(!db.torrent_card(id).unwrap().is_downloaded);
    let args = json!({"page_id":id,"rating":5});
    assert_eq!(client.call(SET_RATING, args.clone()), args);

    session.service().set_library_edit_permission(false);
    assert_eq!(
        client.call("archivesift_status", json!({}))["grants"],
        json!({"read":true,"downloads":true,"library_edits":false})
    );
    assert_tool_error(
        &mut client,
        SET_RATING,
        json!({"page_id":id,"rating":null}),
        ErrorCode::PermissionDenied,
    );
    session.service().set_library_edit_permission(true);
    session.service().disable();
    assert!(!session.service().allow_library_edits());
    assert_tool_error(&mut client, SET_RATING, args.clone(), ErrorCode::Disabled);
    drop(session);

    let (replacement, new_token) = fixture.session();
    replacement.service().activate(true);
    assert_tool_error(&mut client, SET_RATING, args, ErrorCode::Unauthorized);
    client.finish();
    let mut client = McpStdio::start(&fixture, &new_token, MCP_PROTOCOL);
    assert!(!replacement.service().allow_library_edits());
    assert_tool_error(
        &mut client,
        SET_RATING,
        json!({"page_id":id,"rating":null}),
        ErrorCode::PermissionDenied,
    );
    assert_eq!(db.torrent_card(id).unwrap().rating, Some(5));
    client.finish();
}

fn seed_search_fixture(fixture: &Fixture) -> (Database, PathBuf, Vec<search_fixture::Card>) {
    let path = PathBuf::from(&fixture.config.database_path);
    let storage = fixture.config.effective_download_dir();
    let db = Database::new(&path);
    let records = search_fixture::seed_library(&db, &path, &storage, 42, 83, 2).unwrap();
    (db, storage, records)
}

fn assert_invalid_arguments(client: &mut McpStdio, name: &str, arguments: Value) {
    let response = client.call_raw(name, arguments);
    assert_eq!(response["error"]["code"], -32602, "{response}");
    assert_eq!(response["error"]["message"], "Invalid tool arguments");
    assert!(response.get("result").is_none());
}

#[test]
fn rated_mcp_image_cursors_match_rust_across_ties_and_unrated_galleries() {
    const TOOL: &str = "archivesift_search_images";
    let fixture = Fixture::new();
    let (db, _, _) = seed_search_fixture(&fixture);
    let search = SearchService::new(db);
    let (session, token) = fixture.session();
    session.service().activate(false);
    let mut client = McpStdio::start(&fixture, &token, MCP_PROTOCOL);
    for sort in [RatingSort::Highest, RatingSort::Lowest] {
        let query = SearchQuery {
            text: "Common-catalog".into(),
            rating: RatingOptions {
                sort,
                minimum: None,
            },
            ..Default::default()
        };
        let expected = search.search_images_page(&query, None, 500).unwrap().items;
        assert!(expected
            .windows(2)
            .any(|rows| rows[0].page_id() == rows[1].page_id()));
        assert!(expected.windows(2).any(|rows| {
            rows[0].page.rating.is_some()
                && rows[0].page.rating == rows[1].page.rating
                && rows[0].page_id() != rows[1].page_id()
        }));
        assert!(expected.windows(2).any(|rows| {
            rows[0].page.rating.is_none()
                && rows[1].page.rating.is_none()
                && rows[0].page_id() != rows[1].page_id()
        }));

        let mut args = json!({"text":query.text,"rating_sort":sort,"limit":7});
        let mut returned = Vec::new();
        let mut used_unrated_cursor = false;
        loop {
            let reply = client.call(TOOL, args.clone());
            let rows = reply["items"].as_array().unwrap();
            assert!(!rows.is_empty() && rows.len() <= 7);
            for row in rows {
                returned.push((
                    row["page_id"].as_i64().unwrap(),
                    row["image_id"].as_i64().unwrap(),
                    row.get("rating").unwrap().clone(),
                ));
            }
            let next = &reply["next_cursor"];
            if next.is_null() {
                break;
            }
            assert!(
                returned.len() < expected.len(),
                "cursor after the last result"
            );
            let last = rows.last().unwrap();
            assert_eq!(next["rating_sort"], json!(sort));
            assert_eq!(next.get("page_rating"), last.get("rating"));
            assert_eq!(next["image_id"], last["image_id"]);
            assert_eq!(next["page_id"], last["page_id"]);
            if next["page_rating"].is_null() && !used_unrated_cursor {
                let mut missing_score = next.clone();
                missing_score.as_object_mut().unwrap().remove("page_rating");
                assert_invalid_arguments(
                    &mut client,
                    TOOL,
                    json!({
                        "text":query.text,"rating_sort":sort,"cursor":missing_score
                    }),
                );
                used_unrated_cursor = true;
            }
            args["cursor"] = next.clone();
        }
        assert!(used_unrated_cursor);
        assert_eq!(
            returned,
            expected
                .iter()
                .map(|image| (image.page_id(), image.image_id, json!(image.page.rating)))
                .collect::<Vec<_>>(),
        );
    }

    let minimum = SearchQuery {
        text: "Common-catalog".into(),
        rating: RatingOptions {
            sort: RatingSort::Highest,
            minimum: Some(4),
        },
        ..Default::default()
    };
    let expected = search
        .search_images_page_lightweight(&minimum, None, 50, &QueryCancellation::default())
        .unwrap();
    let reply = client.call(
        TOOL,
        json!({
            "text":minimum.text,"rating_sort":minimum.rating.sort,"min_rating":4,"limit":50
        }),
    );
    let rows = reply["items"].as_array().unwrap();
    assert!(!rows.is_empty());
    assert_eq!(
        rows.iter()
            .map(|image| (image["image_id"].as_i64().unwrap(), image["rating"].clone()))
            .collect::<Vec<_>>(),
        expected
            .items
            .iter()
            .map(|image| (image.image_id, json!(image.page.rating)))
            .collect::<Vec<_>>(),
    );
    client.finish();
}

#[test]
fn mcp_torrent_rating_and_manual_filters_match_rust_order_counts_and_details() {
    const TOOL: &str = "archivesift_search_torrents";
    let fixture = Fixture::new();
    let (db, storage, records) = seed_search_fixture(&fixture);
    let search = SearchService::new(db.clone());
    let (session, token) = fixture.session();
    session.service().activate(false);
    let mut client = McpStdio::start(&fixture, &token, MCP_PROTOCOL);
    for minimum in [None, Some(1), Some(4), Some(5)] {
        for sort in [RatingSort::Newest, RatingSort::Highest, RatingSort::Lowest] {
            for not_downloaded_only in [false, true] {
                for missing_torrent in [false, true] {
                    let mut query = TorrentQuery {
                        text: "Common-catalog".into(),
                        rating: RatingOptions { minimum, sort },
                        not_downloaded_only,
                        missing_torrent,
                        ..Default::default()
                    };
                    loop {
                        let mut args = json!({
                            "text":query.text,"rating_sort":sort,"not_downloaded_only":not_downloaded_only,
                            "missing_torrent":missing_torrent,"offset":query.offset
                        });
                        if let Some(minimum) = minimum {
                            args["min_rating"] = json!(minimum);
                        }
                        let reply = client.call(TOOL, args);
                        let expected = search
                            .search_torrent_summaries(&query, Some(&storage), None)
                            .unwrap();
                        let (reference_ids, total) =
                            search_fixture::reference_ids(&records, &query, true);
                        assert_eq!(reply["total"], expected.total);
                        assert_eq!(reply["total"], total);
                        assert_eq!(reply["offset"], query.offset);
                        let rows = reply["items"].as_array().unwrap();
                        assert_eq!(rows.len(), expected.cards.len());
                        assert_eq!(
                            rows.iter()
                                .map(|row| row["page_id"].as_i64().unwrap())
                                .collect::<Vec<_>>(),
                            reference_ids
                        );
                        for (row, card) in rows.iter().zip(&expected.cards) {
                            assert_eq!(row.get("rating"), Some(&json!(card.rating)));
                            assert_eq!(row["is_downloaded"], card.is_downloaded);
                        }
                        let next_offset = query.offset + rows.len();
                        let next = (next_offset < total).then_some(next_offset);
                        assert_eq!(reply["next_offset"], json!(next));
                        let Some(next) = next else { break };
                        assert!(next > query.offset, "page did not advance");
                        query.offset = next;
                    }
                }
            }
        }
    }
    for id in [records[0].id, records[5].id] {
        let card = db.torrent_card(id).unwrap();
        let details = client.call("archivesift_torrent_details", json!({"page_id":id}));
        assert_eq!(details.get("rating"), Some(&json!(card.rating)));
        assert_eq!(details["is_downloaded"], card.is_downloaded);
    }
    let empty = client.call(TOOL, json!({"text":"Common-catalog","offset":120}));
    assert_eq!(empty["total"], 83);
    assert_eq!(empty["items"], json!([]));
    assert!(empty["next_offset"].is_null());
    client.finish();
}

#[test]
fn mcp_rejects_malformed_rating_filters_and_cursor_context_before_search() {
    const IMAGES: &str = "archivesift_search_images";
    const TORRENTS: &str = "archivesift_search_torrents";
    let fixture = Fixture::new();
    SearchService::new(Database::new(&fixture.config.database_path))
        .set_page_rating(fixture.page_id, Some(5))
        .unwrap();
    let (session, token) = fixture.session();
    session.service().activate(false);
    let mut client = McpStdio::start(&fixture, &token, MCP_PROTOCOL);
    for tool in [IMAGES, TORRENTS] {
        for minimum in [json!(0), json!(6), json!(3.5), json!("4"), Value::Null] {
            assert_invalid_arguments(&mut client, tool, json!({"min_rating":minimum}));
        }
        for sort in [json!("random"), json!(4)] {
            assert_invalid_arguments(&mut client, tool, json!({"rating_sort":sort}));
        }
        assert_invalid_arguments(&mut client, tool, json!({"surprise":true}));
    }
    assert_invalid_arguments(&mut client, TORRENTS, json!({"not_downloaded_only":"true"}));
    let first = client.call(IMAGES, json!({"rating_sort":"highest","limit":1}));
    let cursor = first["next_cursor"].clone();
    assert_eq!(cursor["page_rating"], 5);
    assert_invalid_arguments(
        &mut client,
        IMAGES,
        json!({"rating_sort":"lowest","cursor":cursor}),
    );
    assert_invalid_arguments(&mut client, IMAGES, json!({"cursor":cursor}));
    for key in ["rating_sort", "page_rating"] {
        let mut cursor = cursor.clone();
        cursor.as_object_mut().unwrap().remove(key);
        assert_invalid_arguments(
            &mut client,
            IMAGES,
            json!({"rating_sort":"highest","cursor":cursor}),
        );
    }
    for score in [json!(0), json!(6), json!(2.5), json!("3")] {
        let mut cursor = cursor.clone();
        cursor["page_rating"] = score;
        assert_invalid_arguments(
            &mut client,
            IMAGES,
            json!({"rating_sort":"highest","cursor":cursor}),
        );
    }
    let mut unknown_field = cursor.clone();
    unknown_field["extra"] = json!(true);
    assert_invalid_arguments(
        &mut client,
        IMAGES,
        json!({"rating_sort":"highest","cursor":unknown_field}),
    );

    let mut newest = client.call(IMAGES, json!({"limit":1}))["next_cursor"].take();
    newest["page_rating"] = Value::Null;
    assert_invalid_arguments(
        &mut client,
        IMAGES,
        json!({"rating_sort":"newest","cursor":newest}),
    );

    fs::rename(
        &fixture.config.download_folder,
        fixture._root.path().join("unavailable-media"),
    )
    .unwrap();
    let error = client.call_raw(TORRENTS, json!({"missing_torrent":true}));
    assert_eq!(error["result"]["isError"], true);
    let body = &error["result"]["structuredContent"];
    assert_eq!(
        *body,
        json!({"error":{"code":"operation_failed","message":ErrorCode::OperationFailed.message()}})
    );
    assert_eq!(
        error["result"]["content"][0]["text"].as_str().unwrap(),
        body.to_string()
    );
    client.finish();
}

#[test]
fn local_agent_waits_for_a_request_after_accepting_the_connection() {
    let fixture = Fixture::new();
    let (session, token) = fixture.session();
    session.service().activate(false);
    let endpoint: Value = serde_json::from_slice(
        &fs::read(transport::endpoint_path(&fixture.profile).unwrap()).unwrap(),
    )
    .unwrap();
    let mut stream = std::net::TcpStream::connect(endpoint["address"].as_str().unwrap()).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(80));
    let request = Request {
        protocol_version: PROTOCOL_VERSION,
        instance_id: endpoint["instance_id"].as_str().unwrap().into(),
        token: token.to_string(),
        tool: "archivesift_status".into(),
        arguments: json!({}),
    };
    writeln!(stream, "{}", serde_json::to_string(&request).unwrap()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let response: Response = serde_json::from_str(&response).unwrap();
    assert_eq!(response.error, None);
    assert_eq!(response.result.unwrap()["grants"]["read"], true);
}

#[test]
fn malformed_oversized_and_redirected_ipc_requests_fail_closed() {
    let fixture = Fixture::new();
    let (session, token) = fixture.session();
    session.service().activate(false);
    assert!(matches!(
        transport::call(
            &fixture.profile,
            &token,
            "archivesift_status",
            json!({"large":"x".repeat(MAX_REQUEST_BYTES)})
        ),
        Err(ErrorCode::TooLarge)
    ));
    let endpoint = transport::endpoint_path(&fixture.profile).unwrap();
    let mut details: Value = serde_json::from_slice(&fs::read(&endpoint).unwrap()).unwrap();
    let address = details["address"].as_str().unwrap().to_owned();
    let mut stream = std::net::TcpStream::connect(&address).unwrap();
    stream.write_all(b"not JSON\n").unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.len() < MAX_RESPONSE_BYTES);
    assert_eq!(
        serde_json::from_str::<Response>(&response).unwrap().error,
        Some(ErrorCode::InvalidArguments)
    );
    details["address"] = "192.0.2.1:1234".into();
    fs::write(&endpoint, serde_json::to_vec(&details).unwrap()).unwrap();
    assert!(matches!(
        transport::call(&fixture.profile, &token, "archivesift_status", json!({})),
        Err(ErrorCode::NotRunning)
    ));
    // Do not leave the deliberately corrupted discovery record in the fixture.
    details["address"] = address.into();
    fs::write(&endpoint, serde_json::to_vec(&details).unwrap()).unwrap();
}

#[test]
fn missing_destination_and_unavailable_library_return_safe_actionable_errors() {
    let mut fixture = Fixture::new();
    fixture.config.download_folder.clear();
    fixture.config.database_path = fixture
        ._root
        .path()
        .join("missing-fixture-library.sqlite3")
        .display()
        .to_string();
    let (session, token) = fixture.session();
    session.service().activate(true);
    let response = fixture.call(
        &token,
        "archivesift_queue_add",
        json!({"urls":["https://demo.example.test/galleries/queued/"]}),
    );
    assert_eq!(response.error, Some(ErrorCode::DestinationNotConfigured));
    assert_eq!(fixture.queue.snapshot_light().pending_total, 0);
    for tool in ["archivesift_search_images", "archivesift_search_torrents"] {
        let response = fixture.call(&token, tool, json!({}));
        assert_eq!(response.error, Some(ErrorCode::LibraryUnavailable));
        assert!(!serde_json::to_string(&response)
            .unwrap()
            .contains("missing-fixture-library"));
        assert!(!std::path::Path::new(&fixture.config.database_path).exists());
    }
    session.service().set_library_edit_permission(true);
    for (tool, arguments) in [
        (SET_RATING, json!({"page_id":1,"rating":5})),
        (SET_DOWNLOADED, json!({"page_id":1,"is_downloaded":true})),
    ] {
        let response = fixture.call(&token, tool, arguments);
        assert_eq!(response.error, Some(ErrorCode::LibraryUnavailable));
        assert!(!std::path::Path::new(&fixture.config.database_path).exists());
    }
}

#[test]
fn invalid_wire_fields_cannot_grant_permissions() {
    let invalid = json!({"protocol_version":PROTOCOL_VERSION,"instance_id":"example","token":"fixture","tool":"archivesift_status","arguments":{},"confirmed":true});
    assert!(serde_json::from_value::<Request>(invalid).is_err());
}
