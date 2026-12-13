//! Coordinate journal access and retain unfinished work across processes.
use std::cell::OnceCell;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::Checkpoint;
use crate::{Error, Result};

const RUN_PREFIX: &str = ".tahweel-run-";
const RUN_SUFFIX_LEN: usize = 16;

/// Each producer keeps one locked file alive for all of its documents.
/// A crash releases the lock, making any unfinished claims resumable.
#[derive(Default)]
pub(crate) struct Run(OnceCell<Arc<tempfile::NamedTempFile>>);

impl Run {
    pub(super) fn owner(&self, directory: &Path) -> std::io::Result<Arc<tempfile::NamedTempFile>> {
        if let Some(file) = self.0.get() {
            return Ok(file.clone());
        }
        let file = Arc::new(
            tempfile::Builder::new()
                .prefix(RUN_PREFIX)
                .rand_bytes(RUN_SUFFIX_LEN)
                .tempfile_in(directory)?,
        );
        file.as_file().lock()?;
        Ok(self.0.get_or_init(|| file).clone())
    }
}

// This file must stay in place across journal creation and removal. Locking
// the journal itself would leave waiters holding a handle to an unlinked file.
pub(super) fn transaction(directory: &Path) -> std::io::Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".lock"))?;
    file.lock()?;
    Ok(file)
}

impl Checkpoint {
    pub(super) fn directory(&self) -> &Path {
        self.path.parent().expect("checkpoint path has a directory")
    }

    fn claims(&self) -> (PathBuf, PathBuf) {
        let claims = self.path.with_extension("claims");
        let mine = claims.join(self.owner.path().file_name().expect("run has a name"));
        (claims, mine)
    }

    pub(super) fn claim(&self) -> std::io::Result<()> {
        let (claims, mine) = self.claims();
        fs::create_dir_all(&claims)?;
        // Repeated inputs in the same run share their original claim. Only a
        // fresh run can take over from an interrupted one.
        if mine.try_exists()? {
            return Ok(());
        }
        for entry in fs::read_dir(&claims)? {
            let entry = entry?;
            let id = entry.file_name();
            if !id
                .to_str()
                .and_then(|s| s.strip_prefix(RUN_PREFIX))
                .is_some_and(|s| {
                    s.len() == RUN_SUFFIX_LEN && s.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            {
                continue;
            }
            let path = self.directory().join(&id);
            match File::options().read(true).write(true).open(&path) {
                Ok(file) => {
                    if file.try_lock().is_err() {
                        continue;
                    }
                    if let Err(error) = fs::remove_file(path)
                        && error.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(error);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            fs::remove_file(entry.path())?;
        }
        File::create_new(mine)?;
        Ok(())
    }

    pub(crate) fn remove(&self) -> Result<()> {
        self.release().map_err(|source| {
            Error::io(
                format!("removing checkpoint {}", self.path.display()),
                source,
            )
        })
    }

    fn release(&self) -> std::io::Result<()> {
        let _guard = transaction(self.directory())?;
        let (claims, mine) = self.claims();
        if mine.try_exists()? {
            fs::remove_file(mine)?;
        }
        // Only a later opener may reclaim an interrupted owner's claim.
        if claims.try_exists()? && fs::read_dir(&claims)?.next().is_none() {
            fs::remove_dir(&claims)?;
            fs::remove_file(&self.path)?;
        }
        Ok(())
    }
}
