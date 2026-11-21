use super::*;
use manifest::*;
use sha2::{Digest, Sha256};

#[test]
fn plugin_directory_override_uses_native_separators_and_has_priority() {
    let override_path = if cfg!(windows) {
        r"C:/Plugin Store\installed"
    } else {
        "/opt/plugin-store/installed"
    };
    let directory = plugin_directory_from_env(|name| {
        Some(
            if name == "ARCHIVESIFT_PLUGIN_DIR" {
                override_path
            } else {
                "ignored"
            }
            .into(),
        )
    });
    if cfg!(windows) {
        assert_eq!(directory.to_string_lossy(), r"C:\Plugin Store\installed");
    } else {
        assert_eq!(directory.to_string_lossy(), "/opt/plugin-store/installed");
    }
}

#[test]
fn plugin_directory_selects_platform_data_root() {
    let directory = plugin_directory_from_env(|name| match name {
        "APPDATA" => Some(r"C:\Users\Example\AppData\Roaming".into()),
        "XDG_DATA_HOME" => Some("/var/lib/example".into()),
        "HOME" => Some("/home/example".into()),
        _ => None,
    });
    if cfg!(windows) {
        assert_eq!(
            directory.to_string_lossy(),
            r"C:\Users\Example\AppData\Roaming\ArchiveSift\plugins"
        );
    } else {
        assert_eq!(
            directory.to_string_lossy(),
            "/var/lib/example/ArchiveSift/plugins"
        );
    }
}

#[test]
fn plugin_directory_supports_home_and_local_fallbacks() {
    let root = if cfg!(windows) {
        r"C:\Users\Example"
    } else {
        "/home/example"
    };
    let directory = plugin_directory_from_env(|name| (name == "HOME").then(|| root.into()));
    assert_eq!(
        directory,
        Path::new(root)
            .join(".local")
            .join("share")
            .join("ArchiveSift")
            .join("plugins")
    );
    assert_eq!(
        plugin_directory_from_env(|_| None),
        Path::new("plugins-local")
    );
}

#[cfg(unix)]
#[test]
fn plugin_directory_preserves_legal_backslashes_in_unix_names() {
    let directory = plugin_directory_from_env(|name| {
        (name == "ARCHIVESIFT_PLUGIN_DIR").then(|| r"/opt/plugins\archive".into())
    });
    assert_eq!(directory.to_string_lossy(), r"/opt/plugins\archive");
}

#[test]
fn metadata_links_do_not_grant_network_permissions() {
    assert_eq!(
        resolve_reference_url(
            "https://example.test/content/one",
            "https://publisher.test/watch"
        )
        .unwrap(),
        "https://publisher.test/watch"
    );
    let manifest = manifest();
    assert!(manifest
        .allowed_url("https://publisher.test/watch")
        .is_err());
    for value in [
        "javascript:alert(1)",
        "file:///secret",
        "https://user:password@publisher.test/watch",
    ] {
        assert!(resolve_reference_url("https://example.test/", value).is_err());
    }
}

pub(super) fn manifest() -> PluginManifest {
    PluginManifest {
        schema: 1,
        id: "example.parser".into(),
        version: "1.0.0".into(),
        api: "1.0".into(),
        display_name: "Example".into(),
        source_key: "example".into(),
        runtime: RuntimeKind::Process,
        entry: "adapter.exe".into(),
        sha256: "0".repeat(64),
        enabled: true,
        trusted: true,
        routes: vec![Route {
            host: "example.test".into(),
            path_prefix: "/content/".into(),
            kind: RouteKind::Content,
        }],
        network_origins: vec!["https://example.test".into()],
        allow_http: false,
        limits: Limits::default(),
        search_filters: None,
    }
}

#[test]
fn loaded_extensions_supply_source_and_group_search_filters() {
    use crate::models::ExtensionFilterScope;

    let root = tempfile::tempdir().unwrap();
    for (site, unit, enabled) in [
        ("first", "g", true),
        ("second", "oz", true),
        ("disabled", "g", false),
    ] {
        let mut manifest = manifest();
        manifest.id = format!("{site}.parser");
        manifest.source_key = site.into();
        manifest.enabled = enabled;
        manifest.routes[0].host = format!("{site}.example.test");
        manifest.search_filters = Some(
            serde_json::from_value(serde_json::json!({
                "profile": "examples",
                "fields": [
                    {"attribute": "material", "label": "Material", "type": "choice"},
                    {"attribute": "mass", "label": "Mass", "type": "number_range", "unit": unit},
                    {"attribute": site, "label": site, "type": "choice"}
                ]
            }))
            .unwrap(),
        );
        let directory = root.path().join(&manifest.id);
        std::fs::create_dir(&directory).unwrap();
        let bytes = b"fixture, loaded without invoking the process";
        std::fs::write(directory.join(&manifest.entry), bytes).unwrap();
        manifest.sha256 = format!("{:x}", Sha256::digest(bytes));
        std::fs::write(
            directory.join("plugin.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }
    let registry = ScraperRegistry::with_extensions_from(root.path());
    let source = registry.search_filter_fields(&ExtensionFilterScope::Site("first".into()));
    assert_eq!(
        source
            .iter()
            .map(|field| field.attribute.as_str())
            .collect::<Vec<_>>(),
        ["material", "mass", "first"]
    );
    let group = registry.search_filter_fields(&ExtensionFilterScope::Profile("examples".into()));
    assert_eq!(
        group
            .iter()
            .map(|field| field.attribute.as_str())
            .collect::<Vec<_>>(),
        ["material", "first", "second"]
    );
    assert!(registry
        .search_filter_fields(&ExtensionFilterScope::Site("disabled".into()))
        .is_empty());
}

#[test]
fn discovery_exposes_manifest_display_name_and_unique_route_hosts() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("example.parser");
    std::fs::create_dir(&directory).unwrap();
    let mut manifest = manifest();
    manifest.display_name = "Example Movies".into();
    manifest.enabled = false;
    let mut another_route = manifest.routes[0].clone();
    another_route.path_prefix = "/release".into();
    manifest.routes.push(another_route);
    std::fs::write(
        directory.join("plugin.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();

    let status = discover(&mut ScraperRegistry::new(), root.path());
    assert_eq!(status.len(), 1);
    let identity = status[0].identity.as_ref().unwrap();
    assert_eq!(identity.name, "Example Movies");
    assert_eq!(identity.hosts, ["example.test"]);
    assert_eq!(status[0].id, "example.parser");
    assert!(!status[0].loaded);
}

#[test]
fn manifest_rejects_incompatible_versions_and_unsafe_permissions() {
    let base = manifest();
    base.validate().unwrap();
    for field in [
        "schema",
        "api",
        "entry",
        "source_key",
        "sha256",
        "routes",
        "version",
        "timeout",
        "network",
    ] {
        let mut invalid = base.clone();
        match field {
            "schema" => invalid.schema = 2,
            "api" => invalid.api = "2.0".into(),
            "entry" => invalid.entry = "../adapter.exe".into(),
            "source_key" => invalid.source_key = "../outside".into(),
            "sha256" => invalid.sha256 = "invalid".into(),
            "routes" => invalid.routes[0].host = "*.test".into(),
            "version" => invalid.version = "latest".into(),
            "timeout" => invalid.limits.timeout_ms = 1_000_000,
            "network" => invalid.network_origins[0] = "https://example.test/path".into(),
            _ => unreachable!(),
        }
        assert!(invalid.validate().is_err(), "accepted invalid {field}");
    }
}

#[test]
fn manifest_bounds_explicit_origins_independently_of_routes() {
    let mut plugin = manifest();
    plugin.network_origins = (0..128)
        .map(|index| format!("https://cdn{index}.example.test"))
        .collect();
    plugin.validate().unwrap();

    plugin
        .network_origins
        .push("https://other.example.test".into());
    assert!(plugin.validate().is_err());
    plugin.network_origins.pop();

    plugin.routes.resize(65, plugin.routes[0].clone());
    assert!(plugin.validate().is_err());
}

#[test]
fn routing_matches_exact_hosts_and_path_boundaries_without_guest_calls() {
    let mut manifest = manifest();
    manifest.routes[0].path_prefix = "/content".into();
    assert_eq!(
        manifest.classify("https://example.test/content/one?q=1"),
        PageKind::Content
    );
    for url in [
        "https://example.test.evil/content/one",
        "https://evil.test/content/one",
        "https://example.test/contents/one",
        "https://example.test:8443/content/one",
        "http://example.test/content/one",
        "file:///content/one",
        "https://user:password@example.test/content/one",
    ] {
        assert_eq!(manifest.classify(url), PageKind::Unknown, "accepted {url}");
    }
}

#[test]
fn loader_checks_hash_disabled_packages_and_process_trust() {
    let root = tempfile::tempdir().unwrap();
    let mut manifest = manifest();
    let bytes = b"not an executable";
    std::fs::write(root.path().join(&manifest.entry), bytes).unwrap();
    assert!(manifest.verified_entry(root.path()).is_err());
    manifest.sha256 = format!("{:x}", Sha256::digest(bytes));
    manifest.verified_entry(root.path()).unwrap();
    manifest.trusted = false;
    assert!(ExtensionScraper::from_manifest(root.path(), manifest.clone()).is_err());
    manifest.trusted = true;
    manifest.enabled = false;
    assert!(ExtensionScraper::from_manifest(root.path(), manifest.clone()).is_err());
    std::fs::write(
        root.path().join("plugin.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let parent = tempfile::tempdir().unwrap();
    let disabled = parent.path().join("disabled");
    std::fs::create_dir(&disabled).unwrap();
    std::fs::copy(
        root.path().join("plugin.json"),
        disabled.join("plugin.json"),
    )
    .unwrap();
    let registry = ScraperRegistry::with_extensions_from(parent.path());
    assert_eq!(registry.extension_statuses()[0].message, "Disabled");
    assert_eq!(registry.list_site_keys(), ["demo-site"]);
}

#[test]
fn discovery_reports_bad_packages_and_duplicate_id_without_losing_valid_modules() {
    let root = tempfile::tempdir().unwrap();
    for name in ["a-valid", "b-duplicate", "c-invalid"] {
        let directory = root.path().join(name);
        std::fs::create_dir(&directory).unwrap();
        if name == "c-invalid" {
            std::fs::write(directory.join("plugin.json"), b"{}").unwrap();
            continue;
        }
        let mut manifest = manifest();
        let bytes = b"verified process placeholder";
        manifest.sha256 = format!("{:x}", Sha256::digest(bytes));
        std::fs::write(directory.join(&manifest.entry), bytes).unwrap();
        std::fs::write(
            directory.join("plugin.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }
    let registry = ScraperRegistry::with_extensions_from(root.path());
    assert_eq!(registry.list_site_keys(), ["example", "demo-site"]);
    let statuses = registry.extension_statuses();
    assert!(statuses[0].loaded);
    assert!(statuses[1].message.contains("duplicate"));
    assert!(!statuses[2].loaded);
    assert!(registry
        .clone()
        .supports_url("https://example.test/content/one"));
}

#[test]
fn wasm_loader_rejects_core_modules_and_wrong_component_contracts() {
    assert!(WasmBackend::new(
        &ModuleBytes::new(wat::parse_str("(module)").unwrap()),
        Limits::default()
    )
    .is_err());
    assert!(WasmBackend::new(
        &ModuleBytes::new(wat::parse_str("(component)").unwrap()),
        Limits::default()
    )
    .is_err());
}

#[tokio::test]
async fn broker_denies_ungranted_origins_and_forbidden_headers_before_network() {
    let manifest = manifest();
    let broker = HttpBroker::new(&manifest).unwrap();
    let request = archive_sift_scraper_api::FetchRequest::get("https://other.test/");
    assert!(broker
        .fetch(&request)
        .await
        .unwrap_err()
        .to_string()
        .contains("permission"));
    let mut request = archive_sift_scraper_api::FetchRequest::get("https://example.test/");
    request.headers.push(archive_sift_scraper_api::Header {
        name: "host".into(),
        value: "other.test".into(),
    });
    assert!(broker
        .fetch(&request)
        .await
        .unwrap_err()
        .to_string()
        .contains("forbidden"));
}

#[test]
fn normalized_results_keep_storage_identity_in_the_host_and_reject_unsafe_urls() {
    use archive_sift_scraper_api::{Attribute, Content, DiscoveredUrl, Image, Listing, Operation};
    let root = tempfile::tempdir().unwrap();
    let mut manifest = manifest();
    manifest.routes.push(Route {
        host: "example.test".into(),
        path_prefix: "/listing/".into(),
        kind: RouteKind::Listing,
    });
    let bytes = b"process placeholder";
    manifest.sha256 = format!("{:x}", Sha256::digest(bytes));
    std::fs::write(root.path().join(&manifest.entry), bytes).unwrap();
    let extension = ExtensionScraper::from_manifest(root.path(), manifest).unwrap();
    let content = Content {
        title: "Title".into(),
        images: vec![Image {
            url: "../../image.png".into(),
            preview_url: Some("/thumb.png".into()),
            alt_text: None,
            width: Some(10),
            height: Some(20),
        }],
        attributes: vec![Attribute {
            kind: "actor".into(),
            label: "Actor".into(),
            value: "Example".into(),
            source_url: Some("/actor".into()),
            is_female: Some(true),
        }],
    };
    let normalized = extension
        .convert_content(
            content.clone(),
            "https://example.test/content/one",
            "html".into(),
            &[],
            vec![],
        )
        .unwrap();
    assert_eq!(normalized.site_key, "example");
    assert_eq!(normalized.page_url, "https://example.test/content/one");
    assert_eq!(
        normalized.images[0].source_url,
        "https://example.test/image.png"
    );
    assert_eq!(normalized.images[0].local_file_path, None);
    assert_eq!(normalized.images[0].width, Some(10));
    assert_eq!(normalized.raw_html, "html");
    assert_eq!(
        normalized.attributes[0].source_url.as_deref(),
        Some("https://example.test/actor")
    );
    let mut invalid = content.clone();
    invalid.images[0].url = "file:///secret".into();
    assert!(extension
        .convert_content(
            invalid,
            "https://example.test/content/one",
            String::new(),
            &[],
            vec![]
        )
        .is_err());
    let mut external = content.clone();
    external.images[0].url = "https://cdn.example.test/cover.png?signature=private".into();
    let blocked = extension
        .convert_content(
            external.clone(),
            "https://example.test/content/one",
            String::new(),
            &[],
            vec![],
        )
        .unwrap();
    assert!(blocked.images.is_empty());
    assert_eq!(
        blocked.attributes[1].source_url.as_deref(),
        Some("https://cdn.example.test/cover.png")
    );
    let allowed = extension
        .convert_content(
            external,
            "https://example.test/content/one",
            String::new(),
            &["https://cdn.example.test".into()],
            vec![],
        )
        .unwrap();
    assert_eq!(
        allowed.images[0].source_url,
        "https://cdn.example.test/cover.png?signature=private"
    );
    let mut invalid = content;
    invalid.title.clear();
    assert!(extension
        .convert_content(
            invalid,
            "https://example.test/content/one",
            String::new(),
            &[],
            vec![]
        )
        .is_err());
    let invalid = Listing {
        urls: vec![DiscoveredUrl {
            url: "/listing/page".into(),
            operation: Operation::Content,
        }],
        next_page_url: None,
    };
    assert!(extension
        .convert_listing(invalid, "https://example.test/listing/one")
        .is_err());
    let invalid = Listing {
        urls: vec![],
        next_page_url: Some("/content/one".into()),
    };
    assert!(extension
        .convert_listing(invalid, "https://example.test/listing/one")
        .is_err());
}

#[test]
fn discovery_rejects_overlapping_routes_and_keeps_first_deterministic_owner() {
    let root = tempfile::tempdir().unwrap();
    for (name, prefix) in [("a", "/content/"), ("b", "/content/nested/")] {
        let directory = root.path().join(name);
        std::fs::create_dir(&directory).unwrap();
        let mut manifest = manifest();
        manifest.id = name.into();
        manifest.source_key = name.into();
        manifest.routes[0].path_prefix = prefix.into();
        let bytes = b"placeholder";
        manifest.sha256 = format!("{:x}", Sha256::digest(bytes));
        std::fs::write(directory.join(&manifest.entry), bytes).unwrap();
        std::fs::write(
            directory.join("plugin.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }
    let registry = ScraperRegistry::with_extensions_from(root.path());
    assert!(registry.extension_statuses()[0].loaded);
    assert!(registry.extension_statuses()[1]
        .message
        .contains("route conflicts"));
    assert_eq!(
        registry
            .scraper_for_url("https://example.test/content/nested/one")
            .unwrap()
            .site_key(),
        "a"
    );
}

#[test]
fn manifest_limits_and_paths_are_checked_before_reading_the_module() {
    for entry in [
        "../outside",
        "C:/outside.exe",
        "/outside.exe",
        "folder/../../outside",
        "adapter.exe:stream",
    ] {
        let mut invalid = manifest();
        invalid.entry = entry.into();
        assert!(invalid.validate().is_err(), "accepted {entry}");
    }
    for key in ["con", "lpt1", "nul.txt", ".hidden", "trailing."] {
        let mut invalid = manifest();
        invalid.source_key = key.into();
        assert!(invalid.validate().is_err(), "accepted {key}");
    }
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("plugin.json"), vec![b'x'; 64 * 1024 + 1]).unwrap();
    assert!(read_manifest(root.path())
        .unwrap_err()
        .to_string()
        .contains("64 KiB"));
}

#[tokio::test]
async fn broker_distinguishes_browser_verification_from_plain_http_errors() {
    use crate::models::QueueFailureKind;
    use crate::services::url_queue::download_failure_kind;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for challenge in [true, true, false] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            stream.read(&mut request).await.unwrap();
            let headers = if challenge {
                "cf-mitigated: challenge\r\n"
            } else {
                ""
            };
            let response = format!(
                "HTTP/1.1 403 Forbidden\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let mut manifest = manifest();
    manifest.allow_http = true;
    manifest.network_origins = vec![origin.clone()];
    let broker = HttpBroker::new(&manifest).unwrap();
    let challenge = broker
        .fetch(&archive_sift_scraper_api::FetchRequest::get(&origin))
        .await
        .unwrap_err();
    assert_eq!(
        download_failure_kind(challenge.as_ref()),
        QueueFailureKind::BrowserVerification
    );
    let challenge = broker
        .attachment(&origin)
        .await
        .err()
        .expect("challenge error");
    let attachments = crate::error::IncompleteAttachments {
        failures: vec![("release.torrent".into(), challenge)],
    };
    assert_eq!(
        download_failure_kind(&attachments),
        QueueFailureKind::BrowserVerification
    );
    let plain = broker
        .attachment(&origin)
        .await
        .err()
        .expect("HTTP 403 error");
    assert_eq!(
        download_failure_kind(plain.as_ref()),
        QueueFailureKind::Authorization
    );
    server.await.unwrap();
}

#[tokio::test]
async fn broker_bounds_chunked_bodies_without_a_content_length() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut input = [0; 2048];
        stream.read(&mut input).await.unwrap();
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let body = format!(
            "400\r\n{}\r\n400\r\n{}\r\n0\r\n\r\n",
            "x".repeat(1024),
            "y".repeat(1024)
        );
        let _ = stream.write_all(body.as_bytes()).await;
    });
    let mut manifest = manifest();
    manifest.allow_http = true;
    manifest.network_origins = vec![origin.clone()];
    manifest.limits.max_response_bytes = 1024;
    let broker = HttpBroker::new(&manifest).unwrap();
    let error = broker
        .fetch(&archive_sift_scraper_api::FetchRequest::get(origin))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("response exceeds"));
    server.await.unwrap();
}

#[test]
fn streamed_native_verification_checks_all_chunks_size_and_post_load_modification() {
    use std::io::{Seek, SeekFrom, Write};
    let root = tempfile::tempdir().unwrap();
    let mut manifest = manifest();
    let bytes = vec![0x5a; 3 * 64 * 1024 + 7];
    let entry = root.path().join(&manifest.entry);
    std::fs::write(&entry, &bytes).unwrap();
    manifest.sha256 = format!("{:x}", Sha256::digest(&bytes));
    assert_eq!(
        manifest.verified_process_entry(root.path()).unwrap(),
        entry.canonicalize().unwrap()
    );
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&entry)
        .unwrap();
    file.seek(SeekFrom::Start(2 * 64 * 1024 + 1)).unwrap();
    file.write_all(&[0]).unwrap();
    drop(file);
    assert!(manifest
        .verified_process_entry(root.path())
        .unwrap_err()
        .to_string()
        .contains("SHA-256"));
    std::fs::File::create(&entry)
        .unwrap()
        .set_len(MAX_MODULE_BYTES + 1)
        .unwrap();
    assert!(manifest
        .verified_process_entry(root.path())
        .unwrap_err()
        .to_string()
        .contains("too large"));
}
