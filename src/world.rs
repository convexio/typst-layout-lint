// SPDX-License-Identifier: Apache-2.0
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use thiserror::Error;
use typst::diag::{FileError, FileResult, PackageError};
use typst::foundations::{Bytes, Datetime, Dict, Duration, IntoValue};
use typst::syntax::{FileId, RootedPath, Source, Span, VirtualPath, VirtualRoot, VirtualizeError};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World, WorldExt};
use typst_kit::datetime::Time;
use typst_kit::diagnostics::DiagnosticWorld;
use typst_kit::files::{FileLoader, FileStore, FsRoot};
use typst_kit::fonts::{self, FontStore};
use typst_kit::packages::FsPackages;

/// Configuration for font discovery.
#[derive(Debug, Clone, Default)]
pub struct FontConfig {
    pub font_paths: Vec<PathBuf>,
    pub ignore_system_fonts: bool,
    pub ignore_embedded_fonts: bool,
}

/// Discover fonts once and share across multiple compiled documents.
pub fn discover_fonts(config: &FontConfig) -> Arc<FontStore> {
    let mut store = FontStore::new();
    if !config.ignore_system_fonts {
        store.extend(fonts::system());
    }
    if !config.ignore_embedded_fonts {
        store.extend(fonts::embedded());
    }
    for path in &config.font_paths {
        store.extend(fonts::scan(path));
    }
    Arc::new(store)
}

/// Configuration for creating a [`LintWorld`].
#[derive(Debug, Clone, Default)]
pub struct WorldConfig {
    pub root: Option<PathBuf>,
    pub package_path: Option<PathBuf>,
    pub package_cache_path: Option<PathBuf>,
    pub inputs: Vec<(String, String)>,
}

/// Resolved source location for JSON / structured diagnostics.
#[derive(Debug, Clone, Serialize)]
pub struct SourceLocation {
    pub file: String,
    pub line: usize,
    pub column: usize,
}

/// Errors that can occur when constructing a [`LintWorld`].
#[derive(Debug, Error)]
pub enum WorldError {
    #[error("input file not found: {0}")]
    InputNotFound(PathBuf),
    #[error("root directory not found: {0}")]
    RootNotFound(PathBuf),
    #[error("invalid source path relative to root: {0:?}")]
    Virtualize(#[from] VirtualizeError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

enum LoaderKind {
    Fs(FsLoader),
    InMemory { main: FileId, content: Bytes },
}

struct FsLoader {
    main: FileId,
    project: FsRoot,
    data_packages: Option<FsPackages>,
    cache_packages: Option<FsPackages>,
}

impl FileLoader for LoaderKind {
    fn load(&self, id: FileId) -> FileResult<Bytes> {
        match self {
            LoaderKind::InMemory { main, content } => {
                if id == *main {
                    Ok(content.clone())
                } else {
                    Err(FileError::NotFound(PathBuf::from(id.vpath().get_without_slash())))
                }
            }
            LoaderKind::Fs(fs) => {
                let root = match id.root() {
                    VirtualRoot::Project => fs.project.clone(),
                    VirtualRoot::Package(spec) => fs
                        .data_packages
                        .as_ref()
                        .and_then(|p| p.obtain(spec))
                        .or_else(|| fs.cache_packages.as_ref().and_then(|p| p.obtain(spec)))
                        .ok_or_else(|| FileError::Package(PackageError::NotFound(spec.clone())))?,
                };
                root.load(id.vpath())
            }
        }
    }
}

/// Offline-capable Typst [`World`] implementing [`DiagnosticWorld`].
pub struct LintWorld {
    workdir: PathBuf,
    library: LazyHash<Library>,
    fonts: Arc<FontStore>,
    files: FileStore<LoaderKind>,
    now: Time,
}

impl LintWorld {
    /// Construct a [`LintWorld`] backed by the local filesystem and offline package directories.
    pub fn from_file(input: &Path, config: &WorldConfig, fonts: Arc<FontStore>) -> Result<Self, WorldError> {
        let input_path = input.canonicalize().map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => WorldError::InputNotFound(input.to_path_buf()),
            _ => WorldError::Io(err),
        })?;

        let root_raw = config.root.as_deref().or_else(|| input_path.parent()).unwrap_or_else(|| Path::new("."));
        let root = root_raw.canonicalize().map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => WorldError::RootNotFound(root_raw.to_path_buf()),
            _ => WorldError::Io(err),
        })?;

        let main = RootedPath::new(VirtualRoot::Project, VirtualPath::virtualize(&root, &input_path)?).intern();

        let data_packages =
            config.package_path.clone().map(FsPackages::new).or_else(|| dirs::data_dir().map(|d| FsPackages::new(d.join("typst").join("packages"))));
        let cache_packages =
            config.package_cache_path.clone().map(FsPackages::new).or_else(|| dirs::cache_dir().map(|d| FsPackages::new(d.join("typst").join("packages"))));

        let loader = LoaderKind::Fs(FsLoader { main, project: FsRoot::new(root), data_packages, cache_packages });

        Ok(Self {
            workdir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            library: build_library(&config.inputs),
            fonts,
            files: FileStore::new(loader),
            now: Time::system(),
        })
    }

    /// Construct an in-memory [`LintWorld`] for unit tests.
    pub fn from_source_string(source: &str, fonts: Arc<FontStore>) -> Self {
        let main = RootedPath::new(VirtualRoot::Project, VirtualPath::new("test.typ").unwrap()).intern();
        let loader = LoaderKind::InMemory { main, content: Bytes::from_string(source.to_string()) };
        Self { workdir: PathBuf::from("."), library: build_library(&[]), fonts, files: FileStore::new(loader), now: Time::system() }
    }

    /// Resolve a [`Span`] into a human-friendly `(file, 1-based line, 1-based column)`.
    pub fn resolve_span(&self, span: Span) -> Option<SourceLocation> {
        let id = span.id()?;
        let source = self.source(id).ok()?;
        let range = WorldExt::range(self, span)?;
        let (line_idx, col_idx) = source.lines().byte_to_line_column(range.start)?;
        Some(SourceLocation { file: self.name(id), line: line_idx + 1, column: col_idx + 1 })
    }
}

fn build_library(inputs: &[(String, String)]) -> LazyHash<Library> {
    let dict: Dict = inputs.iter().map(|(k, v)| (k.as_str().into(), v.as_str().into_value())).collect();
    let library = Library::builder().with_inputs(dict).build();
    LazyHash::new(library)
}

impl World for LintWorld {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        self.fonts.book()
    }

    fn main(&self) -> FileId {
        match self.files.loader() {
            LoaderKind::Fs(fs) => fs.main,
            LoaderKind::InMemory { main, .. } => *main,
        }
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        self.files.source(id)
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        self.files.file(id)
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.font(index)
    }

    fn today(&self, offset: Option<Duration>) -> Option<Datetime> {
        self.now.today(offset)
    }
}

impl DiagnosticWorld for LintWorld {
    fn name(&self, id: FileId) -> String {
        let vpath = id.vpath();
        match id.root() {
            VirtualRoot::Project => match self.files.loader() {
                LoaderKind::Fs(fs) => vpath
                    .realize(fs.project.path())
                    .ok()
                    .and_then(|rooted| pathdiff::diff_paths(rooted, &self.workdir))
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| vpath.get_without_slash().into()),
                LoaderKind::InMemory { .. } => vpath.get_without_slash().into(),
            },
            VirtualRoot::Package(package) => format!("{package}{}", vpath.get_with_slash()),
        }
    }
}
