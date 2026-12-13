//! The upload request and the exact identity used to find it after an ambiguous create.
use super::transfer::Attempt;
use super::{Inner, RequestKind, UploadedFile, files_url};
use crate::{DriveAuth, DriveError, owner::Owner, request::Retry};
use bytes::Bytes;
use reqwest::RequestBuilder;
use serde::Deserialize;
use std::{collections::HashSet, sync::Arc};
use tahweel::PageImage;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const OWNER_KEY: &str = "tahweelOwner";
const TAG_KEY: &str = "tahweel";
const TAG_VALUE: &str = "ocr";

#[derive(Deserialize)]
struct DriveFile {
    id: String,
}

struct Upload {
    name: String,
    request: RequestBuilder,
}

impl Upload {
    fn new(inner: &Inner, page: &PageImage) -> Self {
        let name = format!("tahweel-{:032x}", rand::random::<u128>());
        let (body, content_type) = multipart(page, inner.owner.as_ref(), &name);
        let mut request = inner
            .client
            .post(files_url(&inner.config.upload_base, &[]))
            .query(&[("uploadType", "multipart"), ("fields", "id")])
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body);
        if let Some(language) = &inner.config.language {
            request = request.query(&[("ocrLanguage", language)]);
        }
        Self { name, request }
    }
}

impl Inner {
    pub(super) async fn upload(
        self: &Arc<Self>,
        page: &PageImage,
    ) -> Result<UploadedFile, DriveError> {
        let upload = Upload::new(self, page);
        loop {
            let slot = self.scheduler.acquire().await?;
            let file = match self.create(slot.index, &upload).await {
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
        upload: &Upload,
    ) -> Result<Option<DriveFile>, DriveError> {
        let mut retry = Retry::new(&self.config);
        let mut uncertain = false;
        loop {
            let mut rejected = None;
            let error = match self
                .authorized_attempt(account, &upload.request, RequestKind::Upload, &mut rejected)
                .await?
            {
                Attempt::Received(bytes) => {
                    if let Ok(file) = serde_json::from_slice::<DriveFile>(&bytes)
                        && !file.id.is_empty()
                    {
                        return Ok(Some(file));
                    }
                    DriveError::InvalidResponse("upload did not return a file ID")
                }
                Attempt::Released => return Ok(None),
                Attempt::Failed(error) => error,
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
                if let Some(file) = self.find_upload(account, &upload.name).await? {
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
        let mut pages = FilePages::new(
            self,
            account,
            RequestKind::Lookup,
            &format!("name = '{name}'"),
        );
        while let Some(files) = pages.next().await? {
            for file in files {
                if file.name.as_deref() == Some(name)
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

    pub(super) async fn cleanup_leftovers(&self, account: usize, owner: &Owner) {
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
        let filter = format!("({scope}) and createdTime < '{cutoff}'");
        let mut pages = FilePages::new(self, account, RequestKind::Cleanup, &filter);
        while let Some(files) = pages.next().await? {
            for file in files {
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

struct FilePages<'a> {
    inner: &'a Inner,
    account: usize,
    kind: RequestKind,
    query: String,
    token: Option<String>,
    seen: HashSet<String>,
    done: bool,
}

impl<'a> FilePages<'a> {
    fn new(inner: &'a Inner, account: usize, kind: RequestKind, filter: &str) -> Self {
        let query = format!(
            "appProperties has {{ key='{TAG_KEY}' and value='{TAG_VALUE}' }} and {filter} and trashed = false"
        );
        Self {
            inner,
            account,
            kind,
            query,
            token: None,
            seen: HashSet::new(),
            done: false,
        }
    }

    async fn next(&mut self) -> Result<Option<Vec<ListedFile>>, DriveError> {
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
        let mut request = self
            .inner
            .client
            .get(files_url(&self.inner.config.api_base, &[]))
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
        let bytes = self
            .inner
            .request(self.account, &request, self.kind)
            .await?;
        let mut page: Page = serde_json::from_slice(&bytes)
            .map_err(|_| DriveError::InvalidResponse("invalid file list"))?;
        if page.incomplete_search {
            return Err(DriveError::InvalidResponse("incomplete file search"));
        }
        self.token = page.next_page_token.filter(|t| !t.is_empty());
        self.done = self.token.is_none();
        page.files
            .retain(|file| file.properties[TAG_KEY] == TAG_VALUE);
        Ok(Some(page.files))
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
