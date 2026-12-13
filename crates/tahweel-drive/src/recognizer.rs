mod files;
mod transfer;

use std::{fmt, sync::Arc};
use transfer::RequestKind;

use async_trait::async_trait;
use reqwest::Url;
use tahweel::{BoxError, PageImage, Recognition, Recognizer};

use crate::auth::Credential;
use crate::owner::Owner;
use crate::request;
use crate::scheduler::{Scheduler, Slot};
use crate::{DriveConfig, DriveError};

fn files_url(base: &str, segments: &[&str]) -> Url {
    let mut url = Url::parse(base.trim_end_matches('/')).expect("configuration URLs are validated");
    url.path_segments_mut()
        .expect("HTTP URLs support path segments")
        .pop_if_empty()
        .extend(["drive", "v3", "files"])
        .extend(segments);
    url
}

/// A shared Google Drive OCR client with per-account scheduling and token caching.
///
/// Dropping a recognition after upload schedules a best-effort delete on the current
/// Tokio runtime. Keep that runtime alive for cleanup; graceful callers should await
/// in-flight recognitions. A later client holding the same exclusive cache lock can
/// clean up tagged leftovers from earlier runs once they are over an hour old.
#[derive(Clone)]
pub struct DriveRecognizer {
    inner: Arc<Inner>,
}

struct Inner {
    client: reqwest::Client,
    config: DriveConfig,
    credentials: Vec<Credential>,
    scheduler: Arc<Scheduler>,
    owner: Option<Owner>,
}

impl fmt::Debug for DriveRecognizer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriveRecognizer")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

impl DriveRecognizer {
    /// Validates settings and fetches an initial token for every account before any OCR.
    /// Also attempts to delete idle local owners' tagged files over an hour old. Cleanup
    /// failures are logged and do not prevent recognition.
    pub async fn new(config: DriveConfig) -> Result<Self, DriveError> {
        config.validate()?;
        let client = request::client(config.request_timeout)?;
        let credentials = Credential::for_auth(&config.auth)?;
        let scheduler = Scheduler::new(credentials.len(), config.concurrency_per_account);
        let recognizer = Self {
            inner: Arc::new(Inner {
                owner: Owner::acquire(&config.api_base).await,
                client,
                config,
                credentials,
                scheduler,
            }),
        };
        for (account, credential) in recognizer.inner.credentials.iter().enumerate() {
            credential
                .token(
                    &recognizer.inner.client,
                    &recognizer.inner.config,
                    None,
                    true,
                )
                .await?;
            if let Some(owner) = &recognizer.inner.owner {
                recognizer.inner.cleanup_leftovers(account, owner).await;
            }
        }
        Ok(recognizer)
    }

    /// Initial configuration. Refreshed tokens are kept internally and written to their
    /// saved file; credentials remain redacted in `Debug`.
    pub fn config(&self) -> &DriveConfig {
        &self.inner.config
    }

    /// Recognizes one encoded image, returning a typed Drive error.
    pub async fn recognize_page(&self, page: &PageImage) -> Result<Recognition, DriveError> {
        if page.data.len() > self.inner.config.max_image_bytes {
            return Err(DriveError::ImageTooLarge {
                bytes: page.data.len(),
                limit: self.inner.config.max_image_bytes,
            });
        }
        self.inner.upload(page).await?.recognize().await
    }
}

#[async_trait]
impl Recognizer for DriveRecognizer {
    async fn recognize(&self, page: &PageImage) -> Result<Recognition, BoxError> {
        self.recognize_page(page).await.map_err(|error| {
            if error.is_run_level() {
                Box::new(tahweel::Error::RecognizerUnavailable {
                    source: Box::new(error),
                }) as BoxError
            } else {
                Box::new(error) as BoxError
            }
        })
    }

    fn max_image_bytes(&self) -> Option<usize> {
        Some(self.inner.config.max_image_bytes)
    }

    fn max_in_flight(&self) -> usize {
        self.inner.credentials.len() * self.inner.config.concurrency_per_account
    }
}

impl Inner {
    async fn delete(&self, account: usize, id: &str, kind: RequestKind) -> bool {
        let request = self.client.delete(files_url(&self.config.api_base, &[id]));
        if let Err(error) = self.request(account, &request, kind).await {
            // A repeated delete after cancellation can find the file already gone.
            if !matches!(error, DriveError::Status { status: 404, .. }) {
                tracing::warn!(file_id = id, error = %error, "could not delete temporary Google Drive file");
                return false;
            }
        }
        true
    }
}

struct UploadedFile {
    inner: Arc<Inner>,
    slot: Option<Slot>,
    id: String,
}

impl UploadedFile {
    async fn recognize(mut self) -> Result<Recognition, DriveError> {
        let account = self
            .slot
            .as_ref()
            .expect("file owns its account until cleanup")
            .index;
        let request = self
            .inner
            .client
            .get(files_url(
                &self.inner.config.api_base,
                &[&self.id, "export"],
            ))
            .query(&[("mimeType", "text/plain")]);
        let result = self
            .inner
            .request(account, &request, RequestKind::File)
            .await;
        self.inner
            .delete(account, &self.id, RequestKind::File)
            .await;
        self.slot.take();
        let bytes = result?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| DriveError::InvalidResponse("export was not UTF-8 text"))?;
        Ok(Recognition::new(clean_text(text)))
    }
}

impl Drop for UploadedFile {
    fn drop(&mut self) {
        let Some(slot) = self.slot.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                file_id = self.id,
                "no Tokio runtime available to delete temporary Google Drive file"
            );
            return;
        };
        let inner = self.inner.clone();
        let id = self.id.clone();
        runtime.spawn(async move {
            inner.delete(slot.index, &id, RequestKind::File).await;
            drop(slot);
        });
    }
}

fn clean_text(text: &str) -> String {
    let text = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let content = text
        .strip_prefix("________________")
        .filter(|rest| rest.is_empty() || rest.starts_with('\n'))
        .unwrap_or(&text);
    content.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::clean_text;

    #[test]
    fn only_removes_the_leading_drive_header() {
        assert_eq!(
            clean_text("\u{feff}________________\r\n\r\n بسم الله\r\nسطر\rآخر \r\n"),
            "بسم الله\nسطر\nآخر"
        );
        assert_eq!(
            clean_text("\u{feff}hello\n________________\n\nend"),
            "hello\n________________\n\nend"
        );
        assert_eq!(
            clean_text("________________content"),
            "________________content"
        );
        assert_eq!(
            clean_text("_________________\ncontent"),
            "_________________\ncontent"
        );
    }

    #[test]
    fn removes_header_with_any_number_of_line_breaks_and_handles_blank_pages() {
        for text in [
            "",
            "\u{feff}",
            "\r\n",
            "________________",
            "\u{feff}________________",
            "________________\n",
            "________________\r\n\r\n\r\n",
        ] {
            assert_eq!(clean_text(text), "", "{text:?}");
        }
        for breaks in ["\n", "\n\n", "\n\n\n", "\r", "\r\n", "\r\n\r\n\r\n"] {
            assert_eq!(
                clean_text(&format!("\u{feff}________________{breaks}نص")),
                "نص"
            );
        }
    }
}
