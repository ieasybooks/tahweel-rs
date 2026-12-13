//! Each live recognizer holds an exclusive OS lock through its last cleanup.
//! A later process can reuse its opaque Drive tag only after that lock is released.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io,
    path::Path,
};

#[derive(Debug)]
pub(crate) struct Owner {
    pub(crate) id: String,
    lock: File,
    pub(crate) others: Vec<String>,
    directory: std::path::PathBuf,
}

impl Owner {
    pub(crate) async fn acquire(origin: &str) -> Option<Self> {
        let namespace =
            URL_SAFE_NO_PAD.encode(Sha256::digest(origin.trim_end_matches('/').as_bytes()));
        let result = tokio::task::spawn_blocking(move || {
            let root = dirs::cache_dir().ok_or_else(|| io::Error::other("no cache directory"))?;
            Self::acquire_in(&root.join("tahweel/drive-owners").join(namespace))
        })
        .await;
        match result {
            Ok(Ok(owner)) => Some(owner),
            error => {
                tracing::warn!(
                    ?error,
                    "cannot reserve a Drive cleanup owner, skipping startup cleanup"
                );
                None
            }
        }
    }

    fn acquire_in(directory: &Path) -> io::Result<Self> {
        fs::create_dir_all(directory)?;
        // Reuse idle slots so the cache grows with overlapping clients, not pages.
        let mut slots = Vec::new();
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if id.len() == 32
                && id.bytes().all(|b| b.is_ascii_hexdigit())
                && entry.file_type()?.is_file()
            {
                slots.push(id);
            }
        }
        let owner = slots
            .iter()
            .enumerate()
            .find_map(|(index, id)| Self::reserve(directory, id).map(|file| (index, file)));
        let (id, file) = if let Some((index, file)) = owner {
            (slots.swap_remove(index), file)
        } else {
            let id = format!("{:032x}", rand::random::<u128>());
            let file = File::create_new(directory.join(&id))?;
            file.try_lock()?;
            (id, file)
        };
        Ok(Self {
            id,
            lock: file,
            others: slots,
            directory: directory.to_owned(),
        })
    }

    fn reserve(directory: &Path, id: &str) -> Option<File> {
        let file = File::options()
            .read(true)
            .write(true)
            .open(directory.join(id))
            .ok()?;
        file.try_lock().ok()?;
        Some(file)
    }

    pub(crate) fn cleanup_lock(&self, id: &str) -> Option<File> {
        if id == self.id {
            self.lock.try_clone().ok()
        } else if self.others.iter().any(|candidate| candidate == id) {
            Self::reserve(&self.directory, id)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Owner;

    #[test]
    fn owner_ids_are_reusable_only_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let first = Owner::acquire_in(dir.path()).unwrap();
        let second = Owner::acquire_in(dir.path()).unwrap();
        assert_ne!(first.id, second.id);
        assert!(second.cleanup_lock(&first.id).is_none());
        let id = first.id.clone();
        drop(first);
        let retired = second.cleanup_lock(&id).unwrap();
        drop(retired);
        let next = Owner::acquire_in(dir.path()).unwrap();
        assert_eq!(next.id, id);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
