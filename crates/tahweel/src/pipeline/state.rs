use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::checkpoint::Checkpoint;
use crate::output::Target;
use crate::{BoxError, Document, Error, Event, OutputWriter, Progress, Recognition, Result};

use super::{DocumentReport, DocumentStatus};

pub(super) struct FinishedPage {
    pub(super) document: usize,
    pub(super) page: usize,
    pub(super) result: Option<std::result::Result<Recognition, BoxError>>,
}

pub(super) struct DocumentState {
    pub(super) document: Document,
    pub(super) status: Option<DocumentStatus>,
    pub(super) failed: Arc<AtomicBool>,
    target: Option<Target>,
    total: Option<usize>,
    texts: BTreeMap<usize, String>,
    checkpoint: Option<Checkpoint>,
    remaining: Arc<AtomicUsize>,
}

impl DocumentState {
    pub(super) fn planned(
        mut document: Document,
        target: Result<Target>,
        skip: bool,
        remaining: Arc<AtomicUsize>,
    ) -> Self {
        let (target, status) = match target {
            Ok(target) => {
                document.id.clone_from(&target.name);
                (Some(target), skip.then_some(DocumentStatus::Skipped))
            }
            Err(error) => (None, Some(DocumentStatus::Failed(Arc::new(error)))),
        };
        Self {
            document,
            status,
            target,
            remaining,
            failed: Arc::default(),
            total: None,
            texts: BTreeMap::new(),
            checkpoint: None,
        }
    }

    pub(super) fn report_planned(&self, progress: &dyn Progress) {
        match &self.status {
            Some(DocumentStatus::Skipped) => progress.report(Event::DocumentSkipped {
                document: self.document.clone(),
            }),
            Some(DocumentStatus::Failed(error)) => progress.report(Event::DocumentFailed {
                document: self.document.clone(),
                error: error.clone(),
            }),
            _ => {}
        }
    }

    pub(super) async fn started(
        &mut self,
        pages: usize,
        texts: BTreeMap<usize, String>,
        checkpoint: Option<Checkpoint>,
        writer: &OutputWriter,
        progress: &dyn Progress,
    ) {
        self.total = Some(pages);
        self.texts = texts;
        self.checkpoint = checkpoint;
        progress.report(Event::DocumentStarted {
            document: self.document.clone(),
            pages,
            resumed: self.texts.len(),
        });
        self.finish_if_ready(writer, progress).await;
    }

    pub(super) fn fail(&mut self, error: Error, progress: &dyn Progress) {
        if self.status.is_none() {
            let error = Arc::new(error);
            self.status = Some(DocumentStatus::Failed(error.clone()));
            self.failed.store(true, Ordering::Release);
            self.texts.clear();
            progress.report(Event::DocumentFailed {
                document: self.document.clone(),
                error,
            });
        }
    }

    pub(super) async fn recognized(
        &mut self,
        page: FinishedPage,
        writer: &OutputWriter,
        progress: &dyn Progress,
    ) -> Result<()> {
        let Some(result) = page.result else {
            return Ok(());
        };
        let text = match result {
            Ok(recognition) => recognition.text,
            Err(source) => {
                let fatal = recognizer_unavailable(source.as_ref());
                let error = Error::Recognition {
                    page: page.page,
                    source,
                };
                if fatal {
                    return Err(error);
                }
                self.fail(error, progress);
                return Ok(());
            }
        };
        if let Some(checkpoint) = &self.checkpoint
            && let Err(error) = checkpoint.append(page.page, &text).await
        {
            self.fail(error, progress);
            return Ok(());
        }
        if self.status.is_none() {
            self.texts.insert(page.page, text);
        }
        progress.report(Event::PageRecognized {
            document: self.document.clone(),
            page: page.page,
        });
        self.finish_if_ready(writer, progress).await;
        Ok(())
    }

    async fn finish_if_ready(&mut self, writer: &OutputWriter, progress: &dyn Progress) {
        if self.status.is_some() || self.total != Some(self.texts.len()) {
            return;
        }
        let Some(target) = self.target.take() else {
            return;
        };
        let pages: Vec<_> = std::mem::take(&mut self.texts).into_values().collect();
        let writer = writer.clone();
        let written = tokio::task::spawn_blocking(move || {
            let staged = writer.stage(&target.dir, &target.name, &pages)?;
            Ok::<_, Error>((pages, staged))
        })
        .await
        .map_err(|source| Error::Task {
            context: "writing outputs".into(),
            source,
        })
        // A detached blocking worker may finish staging, but only the live run
        // may replace destinations. No suspension point during publication.
        .and_then(|result| {
            let (pages, staged) = result?;
            Ok((pages, staged.publish()?))
        });
        match written {
            Ok((pages, outputs)) => {
                if !outputs.is_empty()
                    && let Err(error) = self.retire_checkpoint()
                {
                    self.fail(error, progress);
                    return;
                }
                progress.report(Event::DocumentFinished {
                    document: self.document.clone(),
                    pages: pages.len(),
                    outputs: outputs.clone(),
                });
                self.status = Some(DocumentStatus::Converted { pages, outputs });
            }
            Err(error) => self.fail(error, progress),
        }
    }

    fn retire_checkpoint(&self) -> Result<()> {
        if let Some(checkpoint) = &self.checkpoint
            && self.remaining.fetch_sub(1, Ordering::AcqRel) == 1
        {
            checkpoint.remove()?;
        }
        Ok(())
    }

    pub(super) fn into_report(mut self) -> DocumentReport {
        let status = self.status.take().unwrap_or(DocumentStatus::Cancelled);
        // For memory-only conversions, the report is the first durable handoff.
        if matches!(&status, DocumentStatus::Converted { outputs, .. } if outputs.is_empty()) {
            // Cleanup cannot undo a completed handoff or discard its only copy.
            let _ = self.retire_checkpoint();
        }
        DocumentReport {
            document: self.document,
            status,
        }
    }
}

fn recognizer_unavailable(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if matches!(
            error.downcast_ref::<Error>(),
            Some(Error::RecognizerUnavailable { .. })
        ) {
            return true;
        }
        cause = error.source();
    }
    false
}
