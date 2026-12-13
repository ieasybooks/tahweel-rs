use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

use crate::{Error, PageOptions, Result};

#[derive(Debug, Clone)]
pub(crate) struct Checkpoint {
    path: PathBuf,
    owner: Arc<tempfile::NamedTempFile>,
}

const RUN_PREFIX: &str = ".tahweel-run-";
const RUN_SUFFIX_LEN: usize = 16;

/// Each producer keeps one locked file alive for all of its documents.
/// A crash releases the lock, making any unfinished claims resumable.
#[derive(Default)]
pub(crate) struct Run(Mutex<Option<Arc<tempfile::NamedTempFile>>>);

impl Run {
    fn owner(&self, directory: &Path) -> std::io::Result<Arc<tempfile::NamedTempFile>> {
        let mut owner = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = owner.as_ref() {
            return Ok(file.clone());
        }
        let file = Arc::new(
            tempfile::Builder::new()
                .prefix(RUN_PREFIX)
                .rand_bytes(RUN_SUFFIX_LEN)
                .tempfile_in(directory)?,
        );
        file.as_file().lock()?;
        *owner = Some(file.clone());
        Ok(file)
    }
}

// This file must stay in place across journal creation and removal. Locking
// the journal itself would leave waiters holding a handle to an unlinked file.
fn transaction(directory: &Path) -> std::io::Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".lock"))?;
    file.lock()?;
    Ok(file)
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Record<T> {
    page: usize,
    text: T,
}

impl Checkpoint {
    /// Opens or replaces a checkpoint on the producer's blocking thread.
    pub(crate) fn open(
        directory: &Path,
        input: &Path,
        options: &PageOptions,
        label: &str,
        pages: usize,
        access: &Run,
    ) -> Result<(Self, BTreeMap<usize, String>)> {
        let key = checkpoint_key(input, options, label)?;
        let path = directory.join(format!("{key}.jsonl"));
        let claims = directory.join(format!("{key}.claims"));
        fs::create_dir_all(directory)
            .map_err(|source| Error::io(format!("creating {}", directory.display()), source))?;
        let _guard =
            transaction(directory).map_err(|source| Error::io("locking checkpoints", source))?;
        let owner = access
            .owner(directory)
            .map_err(|source| Error::io("starting checkpoint run", source))?;
        claim(directory, &claims, &owner)
            .map_err(|source| Error::io("claiming checkpoint", source))?;
        let loaded = load(&path, pages).map_err(|source| {
            Error::io(format!("reading checkpoint {}", path.display()), source)
        })?;
        let texts = if let Some(texts) = loaded {
            texts
        } else {
            std::fs::File::create(&path).map_err(|source| {
                Error::io(format!("creating checkpoint {}", path.display()), source)
            })?;
            BTreeMap::new()
        };
        Ok((Self { path, owner }, texts))
    }

    pub(crate) async fn append(&self, page: usize, text: &str) -> Result<()> {
        let mut record =
            serde_json::to_vec(&Record { page, text }).map_err(|source| Error::Checkpoint {
                context: "encoding checkpoint page".into(),
                source: source.into(),
            })?;
        record.push(b'\n');
        self.update("appending a checkpoint page", move |path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| file.write_all(&record))
                .map_err(|source| {
                    Error::io(
                        format!("writing page {page} to checkpoint {}", path.display()),
                        source,
                    )
                })
        })
        .await
    }

    pub(crate) fn remove(&self) -> Result<()> {
        let retire = || -> std::io::Result<()> {
            let directory = self.path.parent().unwrap();
            let _guard = transaction(directory)?;
            let claims = self.path.with_extension("claims");
            let mine = claims.join(self.owner.path().file_name().unwrap());
            if mine.try_exists()? {
                fs::remove_file(mine)?;
            }
            // Only a later opener may reclaim an interrupted owner's claim.
            if claims.try_exists()? && fs::read_dir(&claims)?.next().is_none() {
                fs::remove_dir(&claims)?;
                fs::remove_file(&self.path)?;
            }
            Ok(())
        };
        retire().map_err(|source| {
            Error::io(
                format!("removing checkpoint {}", self.path.display()),
                source,
            )
        })
    }

    async fn update(
        &self,
        context: &'static str,
        operation: impl FnOnce(&Path) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let checkpoint = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = transaction(checkpoint.path.parent().unwrap())
                .map_err(|source| Error::io("locking checkpoints", source))?;
            operation(&checkpoint.path)
        })
        .await
        .map_err(|source| Error::Task {
            context: context.into(),
            source,
        })?
    }
}

fn claim(directory: &Path, claims: &Path, owner: &tempfile::NamedTempFile) -> std::io::Result<()> {
    fs::create_dir_all(claims)?;
    let mine = claims.join(owner.path().file_name().unwrap());
    // Repeated inputs in the same run share their original claim. Only a
    // fresh run can take over from an interrupted one.
    if mine.try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(claims)? {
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
        let path = directory.join(&id);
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

fn checkpoint_key(input: &Path, options: &PageOptions, label: &str) -> Result<String> {
    let context = |source| Error::io(format!("reading metadata for {}", input.display()), source);
    let canonical = dunce::canonicalize(input).map_err(context)?;
    let metadata = std::fs::metadata(&canonical).map_err(context)?;
    let modified = metadata.modified().map_err(context)?;
    let mut hash = Sha256::new();
    hash.update(b"tahweel-checkpoint-v1\0");
    let path_bytes = canonical.as_os_str().as_encoded_bytes();
    hash.update(path_bytes.len().to_le_bytes());
    hash.update(path_bytes);
    hash.update(metadata.len().to_le_bytes());
    match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => {
            hash.update([0]);
            hash.update(duration.as_nanos().to_le_bytes());
        }
        Err(error) => {
            hash.update([1]);
            hash.update(error.duration().as_nanos().to_le_bytes());
        }
    }
    let options = serde_json::to_vec(options).map_err(|source| Error::Checkpoint {
        context: "encoding checkpoint settings".into(),
        source: source.into(),
    })?;
    hash.update(options.len().to_le_bytes());
    hash.update(options);
    hash.update(label.as_bytes());
    let mut key = String::with_capacity(64);
    for byte in hash.finalize() {
        // String's fmt::Write implementation never returns an error.
        write!(&mut key, "{byte:02x}").expect("formatting into a String cannot fail");
    }
    Ok(key)
}

fn load(path: &Path, pages: usize) -> std::io::Result<Option<BTreeMap<usize, String>>> {
    let mut reader = match std::fs::File::open(path) {
        Ok(file) => BufReader::new(file),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(source),
    };
    let mut loaded = BTreeMap::new();
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        let Ok(record) = serde_json::from_slice::<Record<String>>(&line) else {
            return Ok(None);
        };
        if record.page == 0 || record.page > pages {
            return Ok(None);
        }
        // Repeated inputs can share a checkpoint; the latest recognized text wins.
        loaded.insert(record.page, record.text);
        if !line.ends_with(b"\n") {
            // A complete last record may have lost its delimiter during shutdown.
            std::fs::OpenOptions::new()
                .append(true)
                .open(path)?
                .write_all(b"\n")?;
            break;
        }
        line.clear();
    }
    Ok(Some(loaded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn successful_run_preserves_a_process_interrupted_before_it_finishes() {
        const CHILD: &str = "TAHWEEL_INTERRUPTED_CHECKPOINT_CHILD";
        let root;
        let parent = std::env::var_os(CHILD);
        let directory = if let Some(path) = &parent {
            Path::new(path)
        } else {
            root = tempfile::tempdir().unwrap();
            root.path()
        };
        let input = directory.join("input.png");
        let open = || {
            Checkpoint::open(
                directory,
                &input,
                &PageOptions::default(),
                "fake",
                2,
                &Run::default(),
            )
            .unwrap()
        };
        if parent.is_some() {
            let (checkpoint, resumed) = open();
            assert_eq!(resumed[&1], "first");
            checkpoint.append(2, "second").await.unwrap();
            // Exit without running destructors, leaving an abandoned claim.
            std::process::exit(0);
        }
        fs::write(&input, b"source").unwrap();
        let (checkpoint, _) = open();
        checkpoint.append(1, "first").await.unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("checkpoint::tests::successful_run_preserves_a_process_interrupted_before_it_finishes")
            .env(CHILD, directory)
            .status()
            .unwrap();
        assert!(status.success());
        checkpoint.remove().unwrap();
        let (resumed, texts) = open();
        assert_eq!(
            texts,
            BTreeMap::from([(1, "first".into()), (2, "second".into())])
        );
        resumed.remove().unwrap();
        assert!(!resumed.path.exists());
    }

    #[tokio::test]
    async fn appending_after_a_missing_final_newline_preserves_both_pages() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input.png");
        std::fs::write(&input, b"source").unwrap();
        let directory = root.path().join("checkpoints");
        let access = Run::default();
        let open = || {
            Checkpoint::open(
                &directory,
                &input,
                &PageOptions::default(),
                "fake",
                2,
                &access,
            )
            .unwrap()
        };
        let (checkpoint, _) = open();
        std::fs::write(&checkpoint.path, br#"{"page":1,"text":"first"}"#).unwrap();
        let (checkpoint, first) = open();
        assert_eq!(first[&1], "first");
        checkpoint.append(2, "second").await.unwrap();
        let (_, resumed) = open();
        assert_eq!(
            resumed,
            BTreeMap::from([(1, "first".into()), (2, "second".into())])
        );
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_read_errors_do_not_trigger_truncation() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input.png");
        std::fs::write(&input, b"source").unwrap();
        let options = PageOptions::default();
        let access = Run::default();
        let directory = root.path().join("cp");
        let open = || Checkpoint::open(&directory, &input, &options, "fake", 2, &access);
        let (checkpoint, _) = open().unwrap();
        std::fs::remove_file(&checkpoint.path).unwrap();
        std::fs::create_dir(&checkpoint.path).unwrap();
        let error = open().unwrap_err();
        assert!(
            matches!(error, Error::Io { ref context, .. } if context.starts_with("reading checkpoint")),
            "{error}"
        );
    }

    #[test]
    fn repeated_inputs_wait_for_a_complete_record_before_loading() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input.png");
        std::fs::write(&input, b"source").unwrap();
        let directory = root.path().join("cp");
        let options = PageOptions::default();
        let access = Run::default();
        let (checkpoint, _) =
            Checkpoint::open(&directory, &input, &options, "fake", 1, &access).unwrap();
        let guard = transaction(&directory).unwrap();
        // Model a record whose write has not finished yet. Opening another occurrence must
        // wait for it, rather than treating the partial record as a corrupt checkpoint.
        std::fs::write(&checkpoint.path, b"{\"page\":1,\"text\":").unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let shared = Run::default();
        let reader = std::thread::spawn(move || {
            let result = Checkpoint::open(&directory, &input, &options, "fake", 1, &shared);
            send.send(result).unwrap();
        });
        assert!(matches!(
            receive.recv_timeout(std::time::Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        std::fs::write(&checkpoint.path, b"{\"page\":1,\"text\":\"complete\"}\n").unwrap();
        drop(guard);
        let (_, texts) = receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(texts[&1], "complete");
        reader.join().unwrap();
    }

    #[tokio::test]
    async fn keys_cover_path_size_mtime_settings_and_label() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input.png");
        std::fs::write(&input, b"source bytes").unwrap();
        let checkpoints = root.path().join("cp");
        let options = PageOptions::default();
        let access = Run::default();
        let (original, _) =
            Checkpoint::open(&checkpoints, &input, &options, "drive:ar", 2, &access).unwrap();
        original.append(2, "second\npage").await.unwrap();
        original.append(1, "first").await.unwrap();
        let (same, texts) =
            Checkpoint::open(&checkpoints, &input, &options, "drive:ar", 2, &access).unwrap();
        assert_eq!(original.path, same.path);
        assert_eq!(texts[&1], "first");
        assert_eq!(texts[&2], "second\npage");
        let (other_language, texts) =
            Checkpoint::open(&checkpoints, &input, &options, "drive:en", 2, &access).unwrap();
        assert_ne!(original.path, other_language.path);
        assert_eq!(texts, BTreeMap::new());
        let mut changed = options.clone();
        changed.dpi += 1;
        assert_ne!(
            original.path,
            Checkpoint::open(&checkpoints, &input, &changed, "drive:ar", 2, &access)
                .unwrap()
                .0
                .path
        );
        let copy = root.path().join("another.png");
        std::fs::copy(&input, &copy).unwrap();
        assert_ne!(
            original.path,
            Checkpoint::open(&checkpoints, &copy, &options, "drive:ar", 2, &access)
                .unwrap()
                .0
                .path
        );
        let file = std::fs::File::options().write(true).open(&input).unwrap();
        file.set_times(
            std::fs::FileTimes::new().set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1)),
        )
        .unwrap();
        let timestamp_key =
            Checkpoint::open(&checkpoints, &input, &options, "drive:ar", 2, &access)
                .unwrap()
                .0
                .path;
        assert_ne!(original.path, timestamp_key);
        std::fs::write(&input, b"new longer source bytes").unwrap();
        file.set_times(
            std::fs::FileTimes::new().set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1)),
        )
        .unwrap();
        assert_ne!(
            timestamp_key,
            Checkpoint::open(&checkpoints, &input, &options, "drive:ar", 2, &access)
                .unwrap()
                .0
                .path
        );
    }

    #[test]
    fn invalid_records_reset_the_entire_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input.png");
        std::fs::write(&input, b"source").unwrap();
        let options = PageOptions::default();
        let access = Run::default();
        let directory = root.path().join("cp");
        let (checkpoint, _) =
            Checkpoint::open(&directory, &input, &options, "fake", 2, &access).unwrap();
        for invalid in [
            "{\"page\":0,\"text\":\"bad\"}\n",
            "{\"page\":3,\"text\":\"bad\"}\n",
            "{\"page\":1,\"text\":\"ok\"}\n{incomplete",
            "{\"page\":1,\"text\":\"ok\",\"unexpected\":true}\n",
        ] {
            std::fs::write(&checkpoint.path, invalid).unwrap();
            let (_, texts) =
                Checkpoint::open(&directory, &input, &options, "fake", 2, &access).unwrap();
            assert_eq!(texts, BTreeMap::new());
            assert_eq!(std::fs::read(&checkpoint.path).unwrap(), Vec::<u8>::new());
        }
        checkpoint.remove().unwrap();
        checkpoint.remove().unwrap();
    }
}
