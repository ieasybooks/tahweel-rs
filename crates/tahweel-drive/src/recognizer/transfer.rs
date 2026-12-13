//! Scheduling and authorization for one account.
use super::Inner;
use crate::{
    DriveError,
    request::{self, Retry},
};
use bytes::Bytes;
use reqwest::RequestBuilder;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestKind {
    Upload,
    File,
    Cleanup,
    Lookup,
}

/// Only failures after sending a request can justify a retry or upload lookup.
/// Credential errors propagate directly to the caller.
pub(super) enum Attempt {
    Released,
    Received(Bytes),
    Failed(DriveError),
}

impl Inner {
    pub(super) async fn authorized_attempt(
        &self,
        account: usize,
        request: &RequestBuilder,
        kind: RequestKind,
        rejected_generation: &mut Option<u64>,
    ) -> Result<Attempt, DriveError> {
        // A rejected token can be refreshed once before this attempt completes.
        let credential = &self.credentials[account];
        let remember_rejection = kind != RequestKind::Cleanup;
        let upload = kind == RequestKind::Upload;
        let earliest = tokio::time::Instant::now();
        loop {
            if !self.scheduler.wait_ready(account, upload, earliest).await {
                return Ok(Attempt::Released);
            }
            let token = credential
                .token(
                    &self.client,
                    &self.config,
                    *rejected_generation,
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
                return Ok(Attempt::Released);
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
                    return Ok(Attempt::Received(bytes));
                }
                Err(error) => error,
            };
            self.scheduler.failed(account, &error);
            if error.is_unauthorized() {
                if rejected_generation.is_some() {
                    if remember_rejection {
                        self.scheduler.reject_credentials();
                    }
                    return Err(DriveError::Authentication(Box::new(error)));
                }
                *rejected_generation = Some(token.generation);
            } else {
                return Ok(Attempt::Failed(error));
            }
        }
    }

    pub(super) async fn request(
        &self,
        account: usize,
        request: &RequestBuilder,
        kind: RequestKind,
    ) -> Result<Bytes, DriveError> {
        let mut retry = Retry::new(&self.config);
        let mut rejected = None;
        loop {
            match self
                .authorized_attempt(account, request, kind, &mut rejected)
                .await?
            {
                Attempt::Received(bytes) => return Ok(bytes),
                Attempt::Released => {
                    unreachable!("only upload attempts can release a disabled lane")
                }
                Attempt::Failed(error) => {
                    let deadline = self.scheduler.next_attempt(account, &mut retry, error)?;
                    self.scheduler.wait_ready(account, false, deadline).await;
                }
            }
        }
    }
}
