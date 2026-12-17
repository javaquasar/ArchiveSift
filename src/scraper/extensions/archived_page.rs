//! Execute an installed component against one previously captured response.
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use archive_sift_scraper_api::{
    check_json_size, Action, Attribute, FetchRequest, HttpMethod, HttpResponse, Operation, Request,
    API_VERSION,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::wasm::{WasmBackend, WasmFuelExhausted};
use super::{ExtensionScraper, MAX_CONTINUATION_BYTES};
use crate::image_access::VIEWER_HEADER;
use crate::models::PageKind;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ArchiveParserFingerprint {
    pub extension_id: String,
    pub version: String,
    pub module_sha256: String,
    pub settings_sha256: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArchiveReplayLimit {
    HtmlBytes,
    OutputBytes,
    ContinuationBytes,
    Steps,
    Timeout,
    WasmFuel,
    Metadata,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArchiveReplayError {
    InitialRequestMismatch,
    WrongOperation,
    CaptureNotUsed,
    NeedsLiveFetch,
    Limit(ArchiveReplayLimit),
    InvalidSettings,
    ParseFailed,
}

impl fmt::Display for ArchiveReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InitialRequestMismatch => {
                f.write_str("The parser requested a different initial response.")
            }
            Self::WrongOperation => f.write_str("The parser did not use the content operation."),
            Self::CaptureNotUsed => f.write_str("The parser did not request the archived page."),
            Self::NeedsLiveFetch => {
                f.write_str("The parser needs a second response from the site.")
            }
            Self::Limit(limit) => write!(
                f,
                "The parser exceeded its archive replay limit ({limit:?})."
            ),
            Self::InvalidSettings => f.write_str("The installed parser settings are invalid."),
            Self::ParseFailed => {
                f.write_str("The installed parser could not parse the archived page.")
            }
        }
    }
}

impl std::error::Error for ArchiveReplayError {}

pub struct ParsedArchivePage {
    pub fingerprint: ArchiveParserFingerprint,
    pub attributes: Vec<Attribute>,
}

/// This capability borrows the active component and never starts a native process.
pub struct ArchivedPageParser<'a> {
    extension: &'a ExtensionScraper,
    wasm: &'a Arc<WasmBackend>,
}

impl<'a> ArchivedPageParser<'a> {
    pub(super) fn new(extension: &'a ExtensionScraper, wasm: &'a Arc<WasmBackend>) -> Self {
        Self { extension, wasm }
    }

    pub fn max_html_bytes(&self) -> usize {
        self.extension.manifest.limits.max_response_bytes
    }

    pub async fn parse(
        &self,
        url: &str,
        html: String,
        settings: Option<&Value>,
    ) -> Result<ParsedArchivePage, ArchiveReplayError> {
        use ArchiveReplayError as Error;
        if self.extension.manifest.classify(url) != PageKind::Content {
            return Err(Error::WrongOperation);
        }
        if html.len() > self.max_html_bytes() {
            return Err(Error::Limit(ArchiveReplayLimit::HtmlBytes));
        }
        let (settings, fingerprint) = self.configured_parser(settings)?;
        let attributes = tokio::time::timeout(
            Duration::from_millis(self.extension.manifest.limits.timeout_ms),
            self.parse_steps(url, html, &settings),
        )
        .await
        .map_err(|_| Error::Limit(ArchiveReplayLimit::Timeout))??;
        Ok(ParsedArchivePage {
            fingerprint,
            attributes,
        })
    }

    pub(crate) fn fingerprint(
        &self,
        settings: Option<&Value>,
    ) -> Result<ArchiveParserFingerprint, ArchiveReplayError> {
        self.configured_parser(settings)
            .map(|(_, fingerprint)| fingerprint)
    }

    fn configured_parser(
        &self,
        settings: Option<&Value>,
    ) -> Result<(Value, ArchiveParserFingerprint), ArchiveReplayError> {
        use ArchiveReplayError as Error;
        let settings = self
            .extension
            .settings
            .effective(settings)
            .map_err(|_| Error::InvalidSettings)?;
        let mut settings = self.extension.settings.guest_settings(&settings);
        settings.sort_all_objects();
        let settings_bytes = serde_json::to_vec(&settings).map_err(|_| Error::InvalidSettings)?;
        let manifest = &self.extension.manifest;
        let fingerprint = ArchiveParserFingerprint {
            extension_id: manifest.id.clone(),
            version: manifest.version.clone(),
            module_sha256: manifest.sha256.to_ascii_lowercase(),
            settings_sha256: format!("{:x}", Sha256::digest(settings_bytes)),
        };
        Ok((settings, fingerprint))
    }

    async fn execute(&self, request: Request) -> Result<Action, ArchiveReplayError> {
        use ArchiveReplayError as Error;
        let action = self.wasm.execute(request).await.map_err(|error| {
            if error.is::<WasmFuelExhausted>() {
                Error::Limit(ArchiveReplayLimit::WasmFuel)
            } else {
                Error::ParseFailed
            }
        })?;
        check_json_size(&action, self.extension.manifest.limits.max_output_bytes)
            .map_err(|_| Error::Limit(ArchiveReplayLimit::OutputBytes))?;
        Ok(action)
    }

    async fn parse_steps(
        &self,
        url: &str,
        html: String,
        settings: &Value,
    ) -> Result<Vec<Attribute>, ArchiveReplayError> {
        use ArchiveReplayError as Error;
        let request = |response, state| -> Result<Request, Error> {
            Ok(Request {
                api_version: API_VERSION,
                operation: Operation::Content,
                url: url.to_owned(),
                response,
                state: self
                    .extension
                    .configured_state(settings, state, &[])
                    .map_err(|_| Error::InvalidSettings)?,
            })
        };
        let fetch = match self.execute(request(None, None)?).await? {
            Action::Fetch(fetch) => fetch,
            Action::Content(_) => return Err(Error::CaptureNotUsed),
            Action::Listing(_) => return Err(Error::WrongOperation),
        };
        let state = initial_get_state(url, fetch)?;
        if self.extension.manifest.limits.max_steps < 2 {
            return Err(Error::Limit(ArchiveReplayLimit::Steps));
        }
        let response = HttpResponse {
            url: url.to_owned(),
            status: 200,
            content_type: Some("text/html; charset=utf-8".into()),
            body: html,
        };
        match self.execute(request(Some(response), state)?).await? {
            Action::Fetch(_) => Err(Error::NeedsLiveFetch),
            Action::Listing(_) => Err(Error::WrongOperation),
            Action::Content(content) if content.attributes.len() <= 1000 => Ok(content.attributes),
            Action::Content(_) => Err(Error::Limit(ArchiveReplayLimit::Metadata)),
        }
    }
}

fn initial_get_state(url: &str, fetch: FetchRequest) -> Result<Option<String>, ArchiveReplayError> {
    use ArchiveReplayError as Error;
    if fetch.url != url
        || fetch.method != HttpMethod::Get
        || fetch.body.is_some()
        || fetch
            .headers
            .iter()
            .any(|header| header.name.eq_ignore_ascii_case(VIEWER_HEADER))
    {
        return Err(Error::InitialRequestMismatch);
    }
    if fetch
        .state
        .as_ref()
        .is_some_and(|state| state.len() > MAX_CONTINUATION_BYTES)
    {
        return Err(Error::Limit(ArchiveReplayLimit::ContinuationBytes));
    }
    Ok(fetch.state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_refresh_only_accepts_the_exact_first_get_and_bounded_state() {
        let url = "https://example.test/galleries/1/";
        let mut fetch = FetchRequest::get(url);
        fetch.state = Some("opaque continuation".into());
        assert_eq!(
            initial_get_state(url, fetch.clone()).unwrap().as_deref(),
            Some("opaque continuation")
        );
        fetch.state = Some("x".repeat(MAX_CONTINUATION_BYTES + 1));
        assert_eq!(
            initial_get_state(url, fetch),
            Err(ArchiveReplayError::Limit(
                ArchiveReplayLimit::ContinuationBytes
            ))
        );
        for fetch in [
            FetchRequest::get("https://example.test/galleries/2/"),
            FetchRequest {
                method: HttpMethod::Post,
                ..FetchRequest::get(url)
            },
            FetchRequest {
                body: Some("unexpected".into()),
                ..FetchRequest::get(url)
            },
            FetchRequest {
                headers: vec![archive_sift_scraper_api::Header {
                    name: VIEWER_HEADER.to_ascii_uppercase(),
                    value: "1".into(),
                }],
                ..FetchRequest::get(url)
            },
        ] {
            assert_eq!(
                initial_get_state(url, fetch),
                Err(ArchiveReplayError::InitialRequestMismatch)
            );
        }
    }
}
