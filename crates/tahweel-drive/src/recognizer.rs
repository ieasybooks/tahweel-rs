use std::{collections::HashSet, fmt, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use reqwest::{RequestBuilder, Url};
use serde::Deserialize;
use tahweel::{BoxError, PageImage, Recognition, Recognizer};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::auth::Credential;
use crate::owner::Owner;
use crate::request::{self, Retry};
use crate::scheduler::{Scheduler, Slot};
use crate::{DriveAuth, DriveConfig, DriveError};

const OWNER_KEY: &str = "tahweelOwner";
const TAG_KEY: &str = "tahweel";
const TAG_VALUE: &str = "ocr";

#[derive(Deserialize)]
struct DriveFile {
    id: String,
}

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestKind {
    Upload,
    File,
    Cleanup,
    Lookup,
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
    async fn request(
        &self,
        account: usize,
        request: &RequestBuilder,
        kind: RequestKind,
    ) -> Result<Option<Bytes>, DriveError> {
        // Only an upload may be skipped when another page disables its lane.
        let credential = &self.credentials[account];
        let remember_rejection = kind != RequestKind::Cleanup;
        let mut retry = Retry::new(&self.config);
        let mut rejected_generation = None;
        let upload = kind == RequestKind::Upload;
        let mut earliest = tokio::time::Instant::now();
        loop {
            if !self.scheduler.wait_ready(account, upload, earliest).await {
                return Ok(None);
            }
            let token = credential
                .token(
                    &self.client,
                    &self.config,
                    rejected_generation,
                    remember_rejection,
                )
                .await
                .inspect_err(|error| {
                    self.scheduler.failed(account, error);
                    if remember_rejection && error.is_run_level() {
                        self.scheduler.reject_credentials();
                    }
                })?;
            // A page using the previous token may have placed a hold during refresh.
            if !self.scheduler.wait_ready(account, upload, earliest).await {
                return Ok(None);
            }
            let result = request::send(
                request
                    .try_clone()
                    .expect("Drive request body is cloneable")
                    .bearer_auth(&token.value),
            )
            .await;
            let error = match result {
                Ok(bytes) => {
                    // A lookup is part of the failed upload attempt.
                    if kind != RequestKind::Lookup {
                        self.scheduler.succeeded(account);
                    }
                    return Ok(Some(bytes));
                }
                Err(error) => error,
            };
            self.scheduler.failed(account, &error);
            if upload && error.is_retryable() {
                // The create may have succeeded. Only the upload loop can decide
                // whether issuing another POST is necessary.
                return Err(error);
            }
            if error.is_unauthorized() {
                if rejected_generation.is_some() {
                    if remember_rejection {
                        self.scheduler.reject_credentials();
                    }
                    return Err(DriveError::Authentication(Box::new(error)));
                }
                rejected_generation = Some(token.generation);
            } else {
                earliest = self.scheduler.next_attempt(account, &mut retry, error)?;
            }
        }
    }

    async fn upload(self: &Arc<Self>, page: &PageImage) -> Result<UploadedFile, DriveError> {
        let name = format!("tahweel-{:032x}", rand::random::<u128>());
        let (body, content_type) = multipart(page, self.owner.as_ref(), &name);
        let mut request = self
            .client
            .post(files_url(&self.config.upload_base, &[]))
            .query(&[("uploadType", "multipart"), ("fields", "id")])
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body);
        if let Some(language) = &self.config.language {
            request = request.query(&[("ocrLanguage", language)]);
        }
        loop {
            let slot = self.scheduler.acquire().await?;
            let file = match self.create(slot.index, &request, &name).await {
                Ok(Some(file)) => file,
                Ok(None) => continue,
                Err(error)
                    if matches!(self.config.auth, DriveAuth::ServiceAccounts(_))
                        && error.is_storage_quota() =>
                {
                    if self.scheduler.disable(slot.index) {
                        tracing::warn!(
                            account = self.config.auth.account_name(slot.index),
                            "Google Drive account has no storage; disabling its lane"
                        );
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            // No await between learning the file ID and installing the cleanup guard.
            return Ok(UploadedFile {
                inner: self.clone(),
                slot: Some(slot),
                id: file.id,
            });
        }
    }

    async fn create(
        &self,
        account: usize,
        request: &RequestBuilder,
        name: &str,
    ) -> Result<Option<DriveFile>, DriveError> {
        let mut retry = Retry::new(&self.config);
        let mut uncertain = false;
        loop {
            let error = match self.request(account, request, RequestKind::Upload).await {
                Ok(Some(bytes)) => {
                    if let Ok(file) = serde_json::from_slice::<DriveFile>(&bytes)
                        && !file.id.is_empty()
                    {
                        return Ok(Some(file));
                    }
                    DriveError::InvalidResponse("upload did not return a file ID")
                }
                Ok(None) => return Ok(None),
                Err(error) => error,
            };
            let reconcile = match &error {
                DriveError::Request(source) => !source.is_connect(),
                DriveError::InvalidResponse(_) => true,
                _ => error.is_overloaded() || (uncertain && error.is_storage_quota()),
            };
            let next = self.scheduler.next_attempt(account, &mut retry, error);
            if reconcile {
                uncertain = true;
                if let Ok(earliest) = &next {
                    self.scheduler.wait_ready(account, false, *earliest).await;
                }
                if let Some(file) = self.find_upload(account, name).await? {
                    return Ok(Some(file));
                }
            }
            if !self.scheduler.wait_ready(account, true, next?).await {
                return Ok(None);
            }
        }
    }

    async fn find_upload(
        &self,
        account: usize,
        name: &str,
    ) -> Result<Option<DriveFile>, DriveError> {
        let query = format!(
            "name = '{name}' and appProperties has {{ key='{TAG_KEY}' and value='{TAG_VALUE}' }} and trashed = false"
        );
        let mut pages = FilePages::new(query);
        while let Some(files) = pages.next(self, account, RequestKind::Lookup).await? {
            for file in files {
                if file.name.as_deref() == Some(name)
                    && file.properties[TAG_KEY] == TAG_VALUE
                    && file.properties[OWNER_KEY].as_str()
                        == self.owner.as_ref().map(|o| o.id.as_str())
                    && !file.id.is_empty()
                {
                    return Ok(Some(DriveFile { id: file.id }));
                }
            }
        }
        Ok(None)
    }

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

    async fn cleanup_leftovers(&self, account: usize, owner: &Owner) {
        let owners = std::iter::once(&owner.id)
            .chain(&owner.others)
            .collect::<Vec<_>>();
        let mut deleted = 0;
        // Keep the query bounded even after a large burst of clients.
        for group in owners.chunks(16) {
            if let Err(error) = self
                .sweep_leftovers(account, owner, group, &mut deleted)
                .await
            {
                tracing::warn!(
                    account = self.config.auth.account_name(account),
                    error = %error,
                    "could not list leftover Google Drive files"
                );
                break;
            }
        }
        if deleted > 0 {
            tracing::warn!(
                account = self.config.auth.account_name(account),
                count = deleted,
                "deleted leftover Google Drive files"
            );
        }
    }

    async fn sweep_leftovers(
        &self,
        account: usize,
        owner: &Owner,
        owners: &[&String],
        deleted: &mut usize,
    ) -> Result<(), DriveError> {
        let scope = owners
            .iter()
            .map(|owner| format!("appProperties has {{ key='{OWNER_KEY}' and value='{owner}' }}"))
            .collect::<Vec<_>>()
            .join(" or ");
        let cutoff = (OffsetDateTime::now_utc() - time::Duration::hours(1))
            .format(&Rfc3339)
            .map_err(|_| DriveError::Config("could not format the cleanup cutoff time".into()))?;
        let query = format!(
            "appProperties has {{ key='{TAG_KEY}' and value='{TAG_VALUE}' }} \
             and ({scope}) and createdTime < '{cutoff}' and trashed = false"
        );
        let mut pages = FilePages::new(query);
        while let Some(files) = pages.next(self, account, RequestKind::Cleanup).await? {
            for file in files {
                if file.properties[TAG_KEY] != TAG_VALUE {
                    continue;
                }
                let Some(id) = file.properties[OWNER_KEY].as_str() else {
                    continue;
                };
                let Some(_lock) = owner.cleanup_lock(id) else {
                    continue;
                };
                if file.id.is_empty() {
                    return Err(DriveError::InvalidResponse(
                        "file list returned an empty ID",
                    ));
                }
                if self.delete(account, &file.id, RequestKind::Cleanup).await {
                    *deleted += 1;
                }
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct ListedFile {
    id: String,
    name: Option<String>,
    #[serde(rename = "appProperties", default)]
    properties: serde_json::Value,
}

struct FilePages {
    query: String,
    token: Option<String>,
    seen: HashSet<String>,
    done: bool,
}

impl FilePages {
    fn new(query: String) -> Self {
        Self {
            query,
            token: None,
            seen: HashSet::new(),
            done: false,
        }
    }

    async fn next(
        &mut self,
        inner: &Inner,
        account: usize,
        kind: RequestKind,
    ) -> Result<Option<Vec<ListedFile>>, DriveError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            incomplete_search: bool,
            next_page_token: Option<String>,
            #[serde(default)]
            files: Vec<ListedFile>,
        }
        if self.done {
            return Ok(None);
        }
        let mut request = inner
            .client
            .get(files_url(&inner.config.api_base, &[]))
            .query(&[
                ("q", self.query.as_str()),
                (
                    "fields",
                    "nextPageToken,incompleteSearch,files(id,name,appProperties)",
                ),
            ]);
        if let Some(token) = &self.token {
            if !self.seen.insert(token.clone()) {
                return Err(DriveError::InvalidResponse("repeated file list page token"));
            }
            request = request.query(&[("pageToken", token)]);
        }
        let bytes = inner
            .request(account, &request, kind)
            .await?
            .expect("only uploads can be skipped");
        let page: Page = serde_json::from_slice(&bytes)
            .map_err(|_| DriveError::InvalidResponse("invalid file list"))?;
        if page.incomplete_search {
            return Err(DriveError::InvalidResponse("incomplete file search"));
        }
        self.token = page.next_page_token.filter(|t| !t.is_empty());
        self.done = self.token.is_none();
        Ok(Some(page.files))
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
        let bytes = result?.expect("only uploads can be skipped");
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

fn multipart(page: &PageImage, owner: Option<&Owner>, name: &str) -> (Bytes, String) {
    let boundary = format!("tahweel-{:032x}", rand::random::<u128>());
    let mut metadata = serde_json::json!({
        "name": name,
        "mimeType": "application/vnd.google-apps.document",
        "appProperties": {(TAG_KEY): TAG_VALUE},
    });
    if let Some(owner) = owner {
        metadata["appProperties"][OWNER_KEY] = serde_json::json!(owner.id);
    }
    let metadata_part = format!(
        "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n"
    );
    let image_type = page.format.mime_type();
    let image_header = format!("--{boundary}\r\nContent-Type: {image_type}\r\n\r\n");
    let mut body = Vec::with_capacity(page.data.len() + 512);
    body.extend_from_slice(metadata_part.as_bytes());
    body.extend_from_slice(image_header.as_bytes());
    body.extend_from_slice(&page.data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (
        Bytes::from(body),
        format!("multipart/related; boundary={boundary}"),
    )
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
