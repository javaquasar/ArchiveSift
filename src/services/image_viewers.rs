//! Public image viewers are fetched independently of extension execution and credentials.
use futures::StreamExt;
use reqwest::Url;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};

use crate::http::{decode_text_body, OriginRestrictedClient};
use crate::image_access::public_image_origin;
use crate::models::MetadataAttribute;
use crate::AppResult;

const MAX_VIEWER_BYTES: usize = 1024 * 1024;
const MAX_VIEWERS: usize = 5000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageViewer {
    pub url: String,
    pub sort_order: i64,
    pub section: Option<String>,
    pub preview_url: Option<String>,
}

fn valid_url(url: &str) -> Option<Url> {
    if url.len() > 4096 {
        return None;
    }
    let mut target = Url::parse(url).ok()?;
    public_image_origin(&target)?;
    target.set_fragment(None);
    Some(target)
}

pub(super) fn take_viewers(
    attributes: &mut Vec<MetadataAttribute>,
) -> AppResult<Option<Vec<ImageViewer>>> {
    let mut enabled = false;
    let batches = attributes.extract_if(.., |attribute| {
        matches!(
            attribute.kind.as_str(),
            "image_viewers_deferred" | "image_viewer_jobs"
        )
    });
    let mut jobs = Vec::new();
    for batch in batches {
        if batch.kind == "image_viewers_deferred" {
            enabled |= batch.value == "1";
            continue;
        }
        for mut job in serde_json::from_str::<Vec<ImageViewer>>(&batch.value)
            .map_err(|_| "extension returned invalid image viewer jobs")?
        {
            if job.sort_order < 0 || job.sort_order >= MAX_VIEWERS as i64 {
                return Err("extension returned an invalid image viewer order".into());
            }
            job.url = valid_url(&job.url)
                .ok_or("extension returned a non-public image viewer")?
                .into();
            job.preview_url = job
                .preview_url
                .as_deref()
                .and_then(valid_url)
                .map(Into::into);
            job.section = job
                .section
                .as_deref()
                .map(str::trim)
                .filter(|section| !section.is_empty())
                .map(|section| crate::fs::torrent::safe_component(section, "Images", 48));
            if jobs.len() == MAX_VIEWERS {
                return Err("extension returned too many image viewers".into());
            }
            jobs.push(job);
        }
    }
    Ok(enabled.then_some(jobs))
}

fn original_from_html(base: &Url, body: &str) -> Option<Url> {
    let document = Html::parse_document(body);
    let images = Selector::parse(
        "img#image, img#main-image, img#img, img#full-image, img[itemprop='contentUrl'], .image-viewer img, .image-container > img",
    ).unwrap();
    let metadata = Selector::parse(
        "meta[property='og:image'], meta[name='twitter:image'], link[rel='image_src']",
    )
    .unwrap();
    document
        .select(&images)
        .chain(document.select(&metadata))
        .find_map(|element| {
            let node = element.value();
            let reference = ["data-original", "data-src", "src", "content", "href"]
                .into_iter()
                .find_map(|name| node.attr(name))?;
            let mut url = base.join(reference).ok()?;
            if url.scheme() == "http" {
                url.set_scheme("https").ok()?;
            }
            valid_url(url.as_str())
        })
}

pub(super) async fn resolve(
    client: &OriginRestrictedClient,
    viewer: &ImageViewer,
) -> AppResult<String> {
    use crate::error::HttpClientError;
    use crate::image_access::ImagePermissionRequired;

    let limited = client.fetch(&viewer.url).await.map_err(
        |error| -> Box<dyn std::error::Error + Send + Sync> {
            if error.is::<ImagePermissionRequired>() {
                return error;
            }
            if let Some(HttpClientError::RequestFailed { source, .. }) =
                error.downcast_ref::<HttpClientError>()
            {
                if let Some(status) = source.status() {
                    return format!("Image viewer returned HTTP {}", status.as_u16()).into();
                }
            }
            "Could not open the image viewer".into()
        },
    )?;
    let (response, _permit) = limited.into_parts();
    let address = response.url().clone();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if content_type
        .as_deref()
        .is_some_and(|value| value.starts_with("image/"))
    {
        return valid_url(address.as_str())
            .map(Into::into)
            .ok_or_else(|| "viewer redirected to an invalid image URL".into());
    }
    if response
        .content_length()
        .is_some_and(|size| size > MAX_VIEWER_BYTES as u64)
    {
        return Err("image viewer is larger than 1 MiB".into());
    }
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "cannot read image viewer response")?;
        if bytes.len().saturating_add(chunk.len()) > MAX_VIEWER_BYTES {
            return Err("image viewer is larger than 1 MiB".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let body = decode_text_body(bytes, content_type.as_deref());
    original_from_html(&address, &body)
        .filter(|url| url != &address)
        .map(Into::into)
        .ok_or_else(|| "image viewer did not provide an original".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_a_batch_without_leaving_operational_links_in_card_metadata() {
        let batch = serde_json::json!([{
            "url":"https://host.example.test/view/1#preview",
            "sort_order":3,
            "section":"../Screenshots",
            "preview_url":"https://127.0.0.1/preview"
        }]);
        let attribute = |kind: &str, value: String| MetadataAttribute {
            kind: kind.into(),
            label: String::new(),
            value,
            source_url: None,
            is_female: None,
        };
        let mut metadata = vec![
            attribute("image_viewers_deferred", "1".into()),
            attribute("image_viewer_jobs", batch.to_string()),
            attribute("media_info", "Report".repeat(6000)),
        ];
        let jobs = take_viewers(&mut metadata).unwrap().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].url, "https://host.example.test/view/1");
        assert_eq!(jobs[0].sort_order, 3);
        assert!(jobs[0].preview_url.is_none());
        assert!(!jobs[0].section.as_deref().unwrap().contains('/'));
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata[0].kind, "media_info");
    }

    #[test]
    fn viewer_prefers_the_full_image_and_discards_invalid_destinations() {
        let base = Url::parse("https://viewer.example.test/item/42").unwrap();
        let document = r#"
            <meta property="og:image" content="https://cdn.example.test/preview.jpg">
            <img id="image" src="https://account:password@cdn.example.test/private.png">
            <img id="full-image" data-src="//cdn.example.test/original.png?download=1">
        "#;
        assert_eq!(
            original_from_html(&base, document).unwrap().as_str(),
            "https://cdn.example.test/original.png?download=1"
        );
        assert!(original_from_html(
            &base,
            r#"<img id="image" src="https://127.0.0.1/private.png">"#
        )
        .is_none());
    }

    #[tokio::test]
    async fn resolves_a_viewer_without_transmitting_tracker_credentials() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4096];
            let count = socket.read(&mut bytes).await.unwrap();
            let request = String::from_utf8_lossy(&bytes[..count]).to_ascii_lowercase();
            assert!(!request.contains("\r\ncookie:"));
            assert!(!request.contains("\r\nauthorization:"));
            let body = r#"<img id="image" src="https://cdn.example.test/img.png">"#;
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        let client = OriginRestrictedClient::with_grants(&[origin.clone()], &[]).unwrap();
        let viewer = ImageViewer {
            url: format!("{origin}/view"),
            sort_order: 0,
            section: None,
            preview_url: None,
        };
        assert_eq!(
            resolve(&client, &viewer).await.unwrap(),
            "https://cdn.example.test/img.png"
        );
        server.await.unwrap();
    }
}
