use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use archive_sift::scraper::extensions::manifest::{PluginManifest, RuntimeKind};
use archive_sift::scraper::ScraperRegistry;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub struct DemoSite {
    origin: String,
    mount: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl DemoSite {
    pub async fn start(mount: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&requests);
        let mount = mount.to_string();
        let prefix = mount.clone();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("demo-site");
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let read = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    let mut chunk = [0_u8; 2048];
                    loop {
                        let length = stream.read(&mut chunk).await?;
                        if length == 0 {
                            break;
                        }
                        request.extend_from_slice(&chunk[..length]);
                        if request.windows(4).any(|part| part == b"\r\n\r\n") {
                            break;
                        }
                        if request.len() > 8192 {
                            return Err(std::io::Error::other("oversized test request"));
                        }
                    }
                    Ok::<_, std::io::Error>(())
                })
                .await;
                if !matches!(read, Ok(Ok(()))) {
                    continue;
                }
                let request = String::from_utf8_lossy(&request);
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                received.lock().unwrap().push(path.to_string());
                let relative = path.strip_prefix(&format!("{prefix}/"));
                let file = relative
                    .filter(|value| {
                        Path::new(value)
                            .components()
                            .all(|part| matches!(part, Component::Normal(_)))
                    })
                    .map(|value| {
                        let path = root.join(value);
                        if path.is_dir() {
                            path.join("index.html")
                        } else {
                            path
                        }
                    });
                let bytes = file.as_ref().and_then(|path| std::fs::read(path).ok());
                let (status, body) = match bytes {
                    Some(bytes) => ("200 OK", bytes),
                    None => ("404 Not Found", b"missing demo fixture".to_vec()),
                };
                let content_type = match file
                    .as_ref()
                    .and_then(|path| path.extension())
                    .and_then(|value| value.to_str())
                {
                    Some("png") => "image/png",
                    Some("json") => "application/json",
                    _ => "text/html; charset=utf-8",
                };
                let headers = format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(headers.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });
        Self {
            origin,
            mount,
            requests,
            task,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}{path}", self.origin, self.mount)
    }

    pub fn requested_paths(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for DemoSite {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct InstalledDemo {
    _root: tempfile::TempDir,
    pub plugin_root: PathBuf,
    pub package: PathBuf,
    pub manifest: PluginManifest,
}

impl InstalledDemo {
    pub fn new(site: &DemoSite) -> Self {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-plugins/demo-wasm");
        assert!(source.join("plugin.json").is_file(), "missing production demo WASM package; run python scripts/test_extensions.py --wasm-demo-only --prepare-only");
        let mut manifest: PluginManifest =
            serde_json::from_slice(&std::fs::read(source.join("plugin.json")).unwrap()).unwrap();
        // Exercise the real packager's output and retain its identity and ABI version.
        manifest.validate().unwrap();
        assert_eq!(manifest.runtime, RuntimeKind::Wasm);
        assert_eq!(manifest.id, "demo.wasm");
        assert_eq!(manifest.source_key, "demo-wasm");
        assert!(!manifest.enabled);
        assert!(!manifest.trusted);
        let module = std::fs::read(source.join(&manifest.entry)).unwrap();
        assert_eq!(
            &module[..8],
            b"\0asm\x0d\0\x01\0",
            "expected a Component Model binary"
        );
        assert_eq!(format!("{:x}", Sha256::digest(&module)), manifest.sha256);

        let root = tempfile::tempdir().unwrap();
        let plugin_root = root.path().join("plugins");
        let package = plugin_root.join(&manifest.id);
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join(&manifest.entry), module).unwrap();
        std::fs::copy(
            source.join("settings.schema.json"),
            package.join("settings.schema.json"),
        )
        .unwrap();
        manifest.network_origins = vec![site.origin.clone()];
        manifest.allow_http = true;
        manifest.enabled = true;
        for route in &mut manifest.routes {
            route.host = "127.0.0.1".into();
            route.path_prefix = format!("{}{}", site.mount, route.path_prefix);
        }
        let installed = Self {
            _root: root,
            plugin_root,
            package,
            manifest,
        };
        installed.save();
        installed
    }

    pub fn save(&self) {
        std::fs::write(
            self.package.join("plugin.json"),
            serde_json::to_vec_pretty(&self.manifest).unwrap(),
        )
        .unwrap();
    }

    pub fn registry(&self) -> ScraperRegistry {
        let registry = ScraperRegistry::with_extensions_from(&self.plugin_root);
        let statuses = registry.extension_statuses();
        assert_eq!(statuses.len(), 1, "{statuses:?}");
        assert!(statuses[0].loaded, "WASM installation failed: {statuses:?}");
        assert_eq!(statuses[0].id, "demo.wasm");
        assert_eq!(statuses[0].version, self.manifest.version);
        assert_eq!(statuses[0].runtime, Some(RuntimeKind::Wasm));
        assert!(
            registry.list_site_keys().contains(&"demo-site"),
            "built-in fallback should also be present"
        );
        registry
    }
}
