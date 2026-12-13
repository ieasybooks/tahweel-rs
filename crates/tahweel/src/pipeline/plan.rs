//! Discover all inputs and reserve directories before assigning any output file.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{DocumentState, FailedInput};
use crate::output::Layout;
use crate::{Error, Input, OutputMode, OutputWriter, Result};

#[derive(Clone, Default)]
pub(super) struct Settings {
    pub(super) output: OutputWriter,
    pub(super) output_mode: OutputMode,
    pub(super) recursive: bool,
    pub(super) skip_existing: bool,
    pub(super) reserved_inputs: Vec<PathBuf>,
}

impl Settings {
    pub(super) async fn plan(
        self,
        inputs: Vec<Input>,
    ) -> Result<(Vec<DocumentState>, Vec<FailedInput>)> {
        tokio::task::spawn_blocking(move || self.discover(&inputs))
            .await
            .map_err(|source| Error::Task {
                context: "planning inputs".into(),
                source,
            })?
    }

    fn discover(self, inputs: &[Input]) -> Result<(Vec<DocumentState>, Vec<FailedInput>)> {
        let mut layout = Layout::new(self.output_mode.clone(), self.output.clone(), inputs);
        for file in &self.reserved_inputs {
            layout.reserve_input(file)?;
        }
        let mut failures = Vec::new();
        let mut discovered = Vec::new();
        for (index, input) in inputs.iter().enumerate() {
            match input.discover(self.recursive, self.output_mode.dir()) {
                Ok(documents) => {
                    for document in documents {
                        let dir = layout.directory(&document, index);
                        let reserved = layout.reserve_input(&document.path).and_then(|source| {
                            layout.require_directory(&dir).map(|dir| (source, dir))
                        });
                        discovered.push((document, reserved));
                    }
                }
                Err(error) => {
                    // Even an unrecognized explicit file can be another document's output.
                    if input.path().is_file() {
                        let _ = layout.reserve_input(input.path());
                    }
                    failures.push(FailedInput {
                        input: input.clone(),
                        error: Arc::new(error),
                    });
                }
            }
        }
        let mut copies = HashMap::<_, Arc<AtomicUsize>>::new();
        let mut states = Vec::with_capacity(discovered.len());
        for (document, reservation) in discovered {
            let state = match reservation {
                Ok((source, dir)) => {
                    let target = layout.assign(&document, dir);
                    let skip = self.skip_existing && target.exists(&self.output);
                    let remaining = copies.entry(source).or_default().clone();
                    if !skip {
                        remaining.fetch_add(1, Ordering::Relaxed);
                    }
                    DocumentState::planned(document, Ok(target), skip, remaining)
                }
                Err(error) => DocumentState::planned(document, Err(error), false, Arc::default()),
            };
            states.push(state);
        }
        Ok((states, failures))
    }
}
