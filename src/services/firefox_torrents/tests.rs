use super::*;

const TOPIC: &str = "https://demo.example.test/galleries/example?id=81";
const ATTACHMENT: &str = "https://demo.example.test/download?id=81";
const TORRENT: &[u8] = b"d4:infod6:lengthi1e4:name16:feature-clip.mp4ee";

fn fixture() -> (tempfile::TempDir, Bridge, ScraperRegistry) {
    let root = tempfile::tempdir().unwrap();
    let library = root.path().join("library");
    let downloads = root.path().join("downloads");
    std::fs::create_dir(&library).unwrap();
    std::fs::create_dir(&downloads).unwrap();
    let config = AppConfig {
        database_path: root.path().join("archive.sqlite3").to_string_lossy().into(),
        download_folder: library.to_string_lossy().into(),
        ..Default::default()
    };
    let config_path = root.path().join(AppConfig::config_path());
    std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    config.save_to(&config_path).unwrap();
    let settings = Settings {
        archive_root: root.path().to_owned(),
        downloads_root: downloads,
        routes: vec![Route {
            origin: "https://demo.example.test".into(),
            topic_path: "/galleries/example".into(),
            download_path: "/download".into(),
            topic_parameter: "id".into(),
            page_selector: Some("article".into()),
        }],
    };
    let bridge = Bridge::open(settings).unwrap();
    (root, bridge, ScraperRegistry::with_public_scrapers())
}

fn offer(bridge: &mut Bridge, registry: &ScraperRegistry) -> Request {
    let Outgoing::Job { job } = bridge.enqueue(TOPIC, registry, true).unwrap() else {
        panic!("Expected a new browser request");
    };
    job
}

#[test]
fn routes_bind_a_single_topic_to_its_same_origin_download() {
    let (_root, mut bridge, registry) = fixture();
    for invalid in [
        "http://demo.example.test/galleries/example?id=81",
        "https://demo.example.test.attacker.test/galleries/example?id=81",
        "https://identity@demo.example.test/galleries/example?id=81",
        "https://demo.example.test/galleries/example?id=81&id=82",
        "https://demo.example.test/galleries/example?id=%2f",
    ] {
        assert!(
            bridge.enqueue(invalid, &registry, true).is_err(),
            "{invalid}"
        );
    }
    let job = offer(&mut bridge, &registry);
    assert_eq!(job.attachment, ATTACHMENT);
    assert_eq!(job.page_selector.as_deref(), Some("article"));
    let Outgoing::Job { job: repeated } = bridge
        .enqueue(&format!("{TOPIC}&extra=value#section"), &registry, true)
        .unwrap()
    else {
        panic!("Expected the existing request");
    };
    assert_eq!(job.id, repeated.id);
    assert_eq!(repeated.topic, TOPIC);
}

#[test]
fn native_message_import_validates_and_attaches_only_the_job_file() {
    let (_root, mut bridge, registry) = fixture();
    let job = offer(&mut bridge, &registry);
    let file = bridge
        .settings
        .downloads_root
        .join("ArchiveSift")
        .join(&job.id)
        .join(DOWNLOAD_FILENAME);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "<html>Verification page</html>").unwrap();
    assert!(bridge
        .finish(&job.id, ATTACHMENT, &file, &registry)
        .is_err());
    std::fs::write(&file, TORRENT).unwrap();
    assert!(bridge
        .finish(
            &job.id,
            "https://demo.example.test/download?id=82",
            &file,
            &registry
        )
        .is_err());
    assert!(bridge
        .finish(&"0".repeat(32), ATTACHMENT, &file, &registry)
        .is_err());
    let outside = bridge.settings.archive_root.join(DOWNLOAD_FILENAME);
    std::fs::write(&outside, TORRENT).unwrap();
    assert!(bridge
        .finish(&job.id, ATTACHMENT, &outside, &registry)
        .is_err());

    let payload = serde_json::to_vec(&serde_json::json!({
        "type": "complete", "id": job.id, "attachment": ATTACHMENT, "filename": file
    }))
    .unwrap();
    let mut input = (payload.len() as u32).to_ne_bytes().to_vec();
    input.extend_from_slice(&payload);
    let mut output = Vec::new();
    serve(&mut bridge, &registry, &mut input.as_slice(), &mut output).unwrap();
    let size = u32::from_ne_bytes(output[..4].try_into().unwrap()) as usize;
    assert_eq!(size, output.len() - 4);
    let reply: serde_json::Value = serde_json::from_slice(&output[4..]).unwrap();
    assert_eq!(reply["type"], "imported");
    let page_id = reply["page_id"].as_i64().unwrap();
    assert_eq!(
        bridge
            .finish(&job.id, ATTACHMENT, &file, &registry)
            .unwrap(),
        page_id
    );

    let (database, library) = bridge.settings.archive_config().unwrap();
    let card = Database::new(database).torrent_card(page_id).unwrap();
    assert_eq!(card.page_url, TOPIC);
    assert_eq!(card.attachments.len(), 1);
    assert_eq!(
        std::fs::read(library.join(&card.attachments[0].local_file_path)).unwrap(),
        TORRENT,
    );
    assert!(file.is_file());
}

#[test]
fn expired_requests_and_oversized_messages_are_rejected() {
    let (_root, mut bridge, registry) = fixture();
    let job = offer(&mut bridge, &registry);
    bridge
        .connection
        .execute("UPDATE requests SET expires = 0", [])
        .unwrap();
    assert!(bridge
        .finish(&job.id, ATTACHMENT, Path::new("fake"), &registry)
        .is_err());
    assert_ne!(job.id, offer(&mut bridge, &registry).id);
    assert!(read_message(&mut ((MAX_FRAME + 1) as u32).to_ne_bytes().as_slice()).is_err());
}

struct BrowserScraper {
    image_url: String,
}

impl crate::scraper::ContentScraper for BrowserScraper {
    fn site_key(&self) -> &str {
        "demo-site"
    }

    fn supports_url(&self, url: &str) -> bool {
        url == TOPIC
    }

    fn scrape_content<'a>(
        &'a self,
        _url: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = AppResult<crate::models::ScrapedItem>> + Send + 'a>,
    > {
        Box::pin(async { Err("Direct topic request requires browser verification.".into()) })
    }

    fn scrape_browser_content<'a>(
        &'a self,
        url: &'a str,
        html: &'a str,
        _settings: Option<&'a serde_json::Value>,
        _image_origins: &'a [String],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = AppResult<crate::models::ScrapedItem>> + Send + 'a>,
    > {
        Box::pin(async move {
            assert_eq!(html, "<html>Browser page with a cover</html>");
            Ok(crate::models::ScrapedItem {
                site_key: self.site_key().into(),
                page_url: url.into(),
                title: "Title from Firefox".into(),
                raw_html: html.into(),
                images: vec![crate::models::ScrapedImage {
                    source_url: self.image_url.clone(),
                    preview_url: None,
                    alt_text: None,
                    width: None,
                    height: None,
                    sort_order: 0,
                    local_file_path: None,
                }],
                attributes: vec![],
            })
        })
    }
}

#[test]
fn browser_page_adds_a_cover_to_an_existing_torrent_without_refetching_the_topic() {
    use std::io::{BufRead, BufReader, Cursor};

    let (_root, mut bridge, registry) = fixture();
    let pending = offer(&mut bridge, &registry);
    let file = bridge
        .settings
        .downloads_root
        .join("ArchiveSift")
        .join(&pending.id)
        .join(DOWNLOAD_FILENAME);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, TORRENT).unwrap();
    assert!(bridge
        .import_page(&pending.id, "<html>Unbound page</html>", &registry)
        .is_err());
    let id = bridge
        .finish(&pending.id, ATTACHMENT, &file, &registry)
        .unwrap();
    bridge
        .connection
        .execute("DELETE FROM requests", [])
        .unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let image_url = format!("http://{}/cover.png", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut request = BufReader::new(stream);
        let mut line = String::new();
        while request.read_line(&mut line).unwrap() != 0 && line != "\r\n" {
            line.clear();
        }
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(4, 4)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let png = png.into_inner();
        write!(request.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len()).unwrap();
        request.get_mut().write_all(&png).unwrap();
    });
    let mut registry = ScraperRegistry::new();
    registry.register(Box::new(BrowserScraper { image_url }));
    let job = offer(&mut bridge, &registry);
    assert!(job.torrent_saved);
    let reply = bridge
        .import_page(&job.id, "<html>Browser page with a cover</html>", &registry)
        .unwrap();
    assert!(matches!(
        reply,
        Outgoing::PageImported {
            images: 1,
            incomplete: false
        }
    ));
    server.join().unwrap();

    let (database, library) = bridge.settings.archive_config().unwrap();
    let database = Database::new(database);
    let card = database.torrent_card(id).unwrap();
    assert_eq!(card.title, "Title from Firefox");
    assert!(card.has_downloaded_torrent(&library));
    assert!(database.archived_page_html(id).unwrap().is_none());
    assert_eq!(card.images.len(), 1);
    assert!(library
        .join(card.images[0].local_file_path.as_ref().unwrap())
        .is_file());
}
