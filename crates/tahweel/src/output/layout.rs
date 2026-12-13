use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::OutputWriter;
use crate::{Document, Input};
use crate::{Error, Result};

/// Where a run puts document outputs. Defaults to side-by-side output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OutputMode {
    /// Beside each input file.
    #[default]
    SideBySide,
    /// Mirror input directories under this directory, with all formats together. Several
    /// directory inputs are kept apart by name; explicit files go directly in it.
    TreeToTree(PathBuf),
    /// Put every output directly in this directory.
    Flat(PathBuf),
}

impl OutputMode {
    /// The output directory; `None` in side-by-side mode.
    pub fn dir(&self) -> Option<&Path> {
        match self {
            Self::SideBySide => None,
            Self::TreeToTree(dir) | Self::Flat(dir) => Some(dir),
        }
    }
}

/// One document's output directory and reserved name.
pub(crate) struct Target {
    dir: PathBuf,
    writer: Arc<OutputWriter>,
    pub(crate) name: String,
}

impl Target {
    pub(crate) fn exists(&self) -> bool {
        self.writer.exists(&self.dir, &self.name)
    }

    pub(crate) async fn write(self, pages: Vec<String>) -> Result<(Vec<String>, Vec<PathBuf>)> {
        if self.writer.formats.is_empty() {
            return Ok((pages, Vec::new()));
        }
        let (pages, staged) = tokio::task::spawn_blocking(move || {
            let staged = self.writer.stage(&self.dir, &self.name, &pages)?;
            Ok::<_, Error>((pages, staged))
        })
        .await
        .map_err(|source| Error::Task {
            context: "writing outputs".into(),
            source,
        })??;
        // A detached worker may finish staging. Only the live run can publish.
        Ok((pages, staged.publish()?))
    }
}

/// Run-wide layout and reservations for output files and their parent directories.
pub(crate) struct Layout {
    mode: OutputMode,
    writer: Arc<OutputWriter>,
    roots: Vec<Option<(PathBuf, PathBuf)>>,
    directories: HashSet<String>,
    reserved: HashSet<String>,
    names: HashSet<String>,
}

impl Layout {
    pub(crate) fn new(mode: OutputMode, writer: OutputWriter, inputs: &[Input]) -> Self {
        let separate_roots = inputs
            .iter()
            .filter(|input| matches!(input, Input::Path(path) if path.is_dir()))
            .count()
            > 1;
        let mut names = HashSet::new();
        // Allocate roots before discovery: a failed input still owns its directory name.
        let roots: Vec<_> = inputs
            .iter()
            .map(|input| {
                let OutputMode::TreeToTree(output_dir) = &mode else {
                    return None;
                };
                let Input::Path(path) = input;
                if !path.is_dir() {
                    return None;
                }
                let mut destination = output_dir.clone();
                if separate_roots {
                    let root = dunce::canonicalize(path).unwrap_or_else(|_| path.clone());
                    let name = root
                        .file_name()
                        .unwrap_or_else(|| "root".as_ref())
                        .to_string_lossy();
                    destination.push(unique_name(&name, 255, |name| {
                        names.insert(name.to_lowercase())
                    }));
                }
                Some((path.clone(), destination))
            })
            .collect();
        let mut directories = HashSet::new();
        for (_, destination) in roots.iter().flatten() {
            // Even empty or undiscoverable roots keep their directory paths. Unusable
            // destinations are diagnosed later, for each affected document.
            if let Ok(dir) = normalize_dir(destination) {
                directories.extend(dir.ancestors().map(path_key));
            }
        }
        Self {
            mode,
            writer: Arc::new(writer),
            roots,
            directories,
            reserved: HashSet::new(),
            names: HashSet::new(),
        }
    }

    /// The output directory for a document discovered from this input.
    pub(crate) fn directory(&self, document: &Document, input: usize) -> PathBuf {
        match &self.mode {
            OutputMode::SideBySide => parent(&document.path).to_owned(),
            OutputMode::TreeToTree(output_dir) => match &self.roots[input] {
                Some((source, destination)) => {
                    // Discovery preserves the input path prefix.
                    let relative = document
                        .path
                        .strip_prefix(source)
                        .expect("discovered file is inside its input root");
                    destination.join(parent(relative))
                }
                None => output_dir.clone(),
            },
            OutputMode::Flat(output_dir) => output_dir.clone(),
        }
    }

    /// Explicit inputs can use an output extension, so reserve their paths too.
    pub(crate) fn reserve_input(&mut self, path: &Path) -> Result<PathBuf> {
        let canonical = dunce::canonicalize(path)
            .map_err(|source| Error::io(format!("resolving {}", path.display()), source))?;
        let named = normalize_dir(parent(path))?.join(path.file_name().unwrap_or(path.as_os_str()));
        self.reserved.insert(path_key(&canonical));
        self.reserved.insert(path_key(&named));
        Ok(canonical)
    }

    /// Register all known directories before any document claims a file name.
    pub(crate) fn require_directory(&mut self, dir: &Path) -> Result<PathBuf> {
        let dir = normalize_dir(dir)?;
        self.directories.extend(dir.ancestors().map(path_key));
        Ok(dir)
    }

    /// Assign a name after all directories and input files have been reserved.
    pub(crate) fn assign(&mut self, document: &Document, dir: PathBuf) -> Target {
        let name = &document.id;
        let writer = &self.writer;
        let files = |name: &str| writer.outputs(&dir, name);
        let name = unique_name(name, writer.stem_limit(), |candidate| {
            !self.names.contains(&path_key(&dir.join(candidate)))
                && files(candidate).iter().all(|path| self.is_free(path))
        });
        self.reserved
            .extend(files(&name).iter().map(|path| path_key(path)));
        self.names.insert(path_key(&dir.join(&name)));
        Target {
            dir,
            name,
            writer: self.writer.clone(),
        }
    }

    /// Whether nothing in this run and no existing directory uses `path`.
    fn is_free(&self, path: &Path) -> bool {
        let key = path_key(path);
        !self.reserved.contains(&key) && !self.directories.contains(&key) && !path.is_dir()
    }
}

/// Leave room for extensions and numeric suffixes without cutting a Unicode character.
pub(super) fn fit_name(name: &str, limit: usize) -> std::borrow::Cow<'_, str> {
    use sha2::{Digest, Sha256};

    #[cfg(not(windows))]
    let end = |n| name.floor_char_boundary(n);
    #[cfg(windows)]
    let end = |n| {
        let mut units = 0;
        name.char_indices()
            .find_map(|(index, ch)| {
                units += ch.len_utf16();
                (units > n).then_some(index)
            })
            .unwrap_or(name.len())
    };
    if end(limit) == name.len() {
        return name.into();
    }
    let hash = Sha256::digest(name.as_bytes());
    let suffix = format!(
        "-{:016x}",
        u64::from_be_bytes(hash.first_chunk().copied().unwrap())
    );
    format!("{}{suffix}", &name[..end(limit - suffix.len())]).into()
}

fn unique_name(name: &str, limit: usize, mut claim: impl FnMut(&str) -> bool) -> String {
    let mut candidate = fit_name(name, limit).into_owned();
    let mut suffix = 2;
    while !claim(&candidate) {
        let tail = format!("-{suffix}");
        candidate = format!("{}{tail}", fit_name(name, limit - tail.len()));
        suffix += 1;
    }
    candidate
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Resolve existing symlinks and normalize relative paths, including directories not created yet.
fn normalize_dir(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)
        .map_err(|err| Error::io(format!("resolving {}", path.display()), err))?;
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
                continue;
            }
            Component::CurDir => continue,
            // A drive or root alone needs no resolving; on Windows, canonicalizing `\\?\C:`
            // fails and `C:` would name the drive's current directory.
            Component::Prefix(_) | Component::RootDir => {
                normalized.push(component);
                continue;
            }
            Component::Normal(_) => normalized.push(component),
        }
        match dunce::canonicalize(&normalized) {
            Ok(path) => {
                if !path.is_dir() {
                    return Err(Error::io(
                        format!("resolving {}", path.display()),
                        std::io::ErrorKind::NotADirectory.into(),
                    ));
                }
                normalized = path;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(Error::io(
                    format!("resolving {}", normalized.display()),
                    err,
                ));
            }
        }
    }
    Ok(normalized)
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DocumentKind, Format};

    #[test]
    fn reserves_case_insensitive_names_and_all_directories_before_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let writer = OutputWriter::new().formats([Format::Txt]);
        let mut layout = Layout::new(OutputMode::Flat(dir.into()), writer.clone(), &[]);
        let root = layout.require_directory(dir).unwrap();
        layout.require_directory(&dir.join("book-2.txt")).unwrap();
        let document = Document::new(Path::new("book.pdf"), DocumentKind::Pdf);
        let first = layout.assign(&document, root.clone());
        assert_eq!(first.name, "book");
        let second = layout.assign(
            &Document::new(Path::new("BOOK.jpg"), DocumentKind::Image),
            root.clone(),
        );
        assert_eq!(second.name, "BOOK-3");
        assert_eq!(layout.assign(&document, root.clone()).name, "book-4");
        assert!(!first.exists());
        writer
            .write(&first.dir, &first.name, &["text".into()])
            .unwrap();
        assert!(first.exists());
        // Existing files retain their names, so skip_existing can find them on the next run.
        let mut next = Layout::new(OutputMode::Flat(dir.into()), writer, &[]);
        assert_eq!(next.assign(&document, root).name, "book");
    }

    #[test]
    fn explicit_inputs_with_output_extensions_are_not_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("book.txt");
        std::fs::write(&input, b"%PDF-1.7").unwrap();
        let mut layout = Layout::new(OutputMode::SideBySide, OutputWriter::new(), &[]);
        layout.reserve_input(&input).unwrap();
        let document = Document::new(&input, DocumentKind::Pdf);
        assert_eq!(
            layout
                .assign(&document, normalize_dir(temp.path()).unwrap())
                .name,
            "book-2"
        );
    }

    #[test]
    fn names_are_distinct_when_only_in_memory_results_are_requested() {
        let temp = tempfile::tempdir().unwrap();
        let mut layout = Layout::new(OutputMode::SideBySide, OutputWriter::new().formats([]), &[]);
        let document = Document::new(Path::new("book.pdf"), DocumentKind::Pdf);
        assert_eq!(
            layout
                .assign(&document, normalize_dir(temp.path()).unwrap())
                .name,
            "book"
        );
        assert_eq!(
            layout
                .assign(&document, normalize_dir(temp.path()).unwrap())
                .name,
            "book-2"
        );
    }

    #[test]
    fn tree_to_tree_mirrors_one_root_and_separates_multiple_roots() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("a/books");
        let second = temp.path().join("b/books");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let out = temp.path().join("out");
        let document = Document::new(&first.join("nested/book.pdf"), DocumentKind::Pdf);
        let single = Layout::new(
            OutputMode::TreeToTree(out.clone()),
            OutputWriter::new(),
            &[Input::from(&first)],
        );
        assert_eq!(single.directory(&document, 0), out.join("nested"));
        let multiple = Layout::new(
            OutputMode::TreeToTree(out.clone()),
            OutputWriter::new(),
            &[Input::from(&first), Input::from(&second)],
        );
        assert_eq!(multiple.directory(&document, 0), out.join("books/nested"));
        let document = Document::new(&second.join("book.pdf"), DocumentKind::Pdf);
        assert_eq!(multiple.directory(&document, 1), out.join("books-2"));
        let adjacent = Layout::new(OutputMode::SideBySide, OutputWriter::new(), &[]);
        assert_eq!(adjacent.directory(&document, 0), second);
    }

    #[cfg(unix)]
    #[test]
    fn input_file_symlinks_are_reserved_as_well_as_their_targets() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original.pdf");
        let alias = temp.path().join("book.txt");
        std::fs::write(&original, b"%PDF-1.7").unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let mut layout = Layout::new(OutputMode::SideBySide, OutputWriter::new(), &[]);
        layout.reserve_input(&alias).unwrap();
        let document = Document::new(&alias, DocumentKind::Pdf);
        assert_eq!(
            layout
                .assign(&document, normalize_dir(temp.path()).unwrap())
                .name,
            "book-2"
        );
    }

    #[cfg(unix)]
    #[test]
    fn directory_aliases_share_reservations() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("out");
        std::fs::create_dir(&dir).unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&dir, &alias).unwrap();
        let mut layout = Layout::new(OutputMode::Flat(dir.clone()), OutputWriter::new(), &[]);
        let document = Document::new(Path::new("book.pdf"), DocumentKind::Pdf);
        let direct = layout.require_directory(&dir).unwrap();
        let linked = layout.require_directory(&alias.join("nested/..")).unwrap();
        assert_eq!(layout.assign(&document, direct).name, "book");
        assert_eq!(layout.assign(&document, linked).name, "book-2");
    }
}
