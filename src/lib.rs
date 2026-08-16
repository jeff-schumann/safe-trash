use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use chrono::{SecondsFormat, Utc};
use clap::{ArgAction, Parser};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

const FORMAT_VERSION: u32 = 1;
const TRASH_DIRECTORY_NAME: &str = "safe-trash";
const ITEMS_DIRECTORY_NAME: &str = "items";
const METADATA_FILE_NAME: &str = "metadata.json";
const METADATA_TEMP_FILE_NAME: &str = "metadata.json.tmp";
const PAYLOAD_NAME: &str = "payload";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMode {
    Normal,
    Force,
    Interactive,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub prompt_mode: PromptMode,
    pub verbose: bool,
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Parser)]
#[command(
    name = "safe-trash",
    version,
    about = "Move files into a recoverable, user-owned trash folder",
    disable_help_subcommand = true
)]
struct Cli {
    /// Ignore missing paths and disable interactive prompting
    #[arg(short = 'f', action = ArgAction::Count)]
    force: u8,

    /// Prompt before moving each item
    #[arg(short = 'i', action = ArgAction::Count)]
    interactive: u8,

    /// Report each item moved
    #[arg(short = 'v', action = ArgAction::Count)]
    verbose: u8,

    /// Accepted for familiarity; directories are always moved intact
    #[arg(short = 'r', visible_short_alias = 'R', action = ArgAction::Count)]
    recursive: u8,

    /// Files or directories to move
    #[arg(value_name = "PATH", required = true)]
    paths: Vec<PathBuf>,
}

pub fn parse_args(args: Vec<OsString>) -> Result<Config, clap::Error> {
    let prompt_mode = last_prompt_mode(&args);
    let cli = Cli::try_parse_from(args)?;

    let prompt_mode = prompt_mode.unwrap_or({
        if cli.interactive > 0 {
            PromptMode::Interactive
        } else if cli.force > 0 {
            PromptMode::Force
        } else {
            PromptMode::Normal
        }
    });

    Ok(Config {
        prompt_mode,
        verbose: cli.verbose > 0,
        paths: cli.paths,
    })
}

fn last_prompt_mode(args: &[OsString]) -> Option<PromptMode> {
    let mut mode = None;
    let mut options_enabled = true;

    for argument in args.iter().skip(1) {
        if !options_enabled {
            continue;
        }

        #[cfg(unix)]
        let bytes = argument.as_os_str().as_bytes();
        #[cfg(not(unix))]
        let bytes = argument.to_string_lossy().as_bytes();

        if bytes == b"--" {
            options_enabled = false;
            continue;
        }

        if bytes.len() < 2 || bytes[0] != b'-' || bytes[1] == b'-' {
            continue;
        }

        for option in &bytes[1..] {
            match option {
                b'f' => mode = Some(PromptMode::Force),
                b'i' => mode = Some(PromptMode::Interactive),
                _ => {}
            }
        }
    }

    mode
}

pub fn default_trash_root() -> Result<PathBuf, TrashError> {
    let home = env::var_os("HOME").ok_or(TrashError::HomeDirectoryUnavailable)?;
    if home.is_empty() {
        return Err(TrashError::HomeDirectoryUnavailable);
    }

    Ok(PathBuf::from(home).join(TRASH_DIRECTORY_NAME))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredPath {
    pub encoding: String,
    pub value: String,
    pub display: String,
}

impl StoredPath {
    fn from_path(path: &Path) -> Self {
        #[cfg(unix)]
        {
            Self {
                encoding: "unix-bytes-base64".to_owned(),
                value: STANDARD_NO_PAD.encode(path.as_os_str().as_bytes()),
                display: path.to_string_lossy().into_owned(),
            }
        }

        #[cfg(not(unix))]
        {
            let display = path.to_string_lossy().into_owned();
            Self {
                encoding: "utf-8".to_owned(),
                value: display.clone(),
                display,
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    File,
    Directory,
    SymbolicLink,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrashMetadata {
    pub format_version: u32,
    pub id: Uuid,
    pub original_path: StoredPath,
    pub display_name: String,
    pub item_kind: ItemKind,
    pub trashed_at: String,
}

#[derive(Debug, Clone)]
pub struct TrashRecord {
    pub id: Uuid,
    pub container_path: PathBuf,
    pub payload_path: PathBuf,
}

#[derive(Debug)]
pub enum TrashError {
    HomeDirectoryUnavailable,
    Missing(PathBuf),
    InvalidTrashRoot(String),
    ProtectedPath(PathBuf),
    CrossDevice(PathBuf),
    Io { context: String, source: io::Error },
    Metadata(serde_json::Error),
}

impl TrashError {
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing(_))
    }
}

impl fmt::Display for TrashError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HomeDirectoryUnavailable => {
                write!(formatter, "cannot determine the user's home folder")
            }
            Self::Missing(_) => write!(formatter, "no such file or directory"),
            Self::InvalidTrashRoot(reason) => {
                write!(formatter, "cannot use the safe-trash folder: {reason}")
            }
            Self::ProtectedPath(_) => write!(
                formatter,
                "refusing to move the safe-trash folder, its contents, or one of its ancestors"
            ),
            Self::CrossDevice(_) => write!(
                formatter,
                "item is on another drive; cross-drive moves are not supported in v1"
            ),
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            Self::Metadata(source) => write!(formatter, "cannot write recovery metadata: {source}"),
        }
    }
}

impl std::error::Error for TrashError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Metadata(source) => Some(source),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SafeTrash {
    root: PathBuf,
}

impl SafeTrash {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn trash(&self, input: &Path, current_directory: &Path) -> Result<TrashRecord, TrashError> {
        self.trash_with_rename(input, current_directory, |source, destination| {
            fs::rename(source, destination)
        })
    }

    fn trash_with_rename<F>(
        &self,
        input: &Path,
        current_directory: &Path,
        rename: F,
    ) -> Result<TrashRecord, TrashError>
    where
        F: FnOnce(&Path, &Path) -> io::Result<()>,
    {
        let supplied_path = absolute_path(input, current_directory);
        let source_metadata = match fs::symlink_metadata(&supplied_path) {
            Ok(metadata) => metadata,
            Err(error) if is_missing_error(&error) => {
                return Err(TrashError::Missing(supplied_path));
            }
            Err(source) => {
                return Err(TrashError::Io {
                    context: "cannot inspect item".to_owned(),
                    source,
                });
            }
        };

        let source_path = resolved_source_path(&supplied_path, &source_metadata)?;
        let trash_root = self.ensure_root()?;
        protect_trash_paths(&source_path, &trash_root)?;

        let item_kind = item_kind(&source_metadata);
        let display_name = source_path
            .file_name()
            .unwrap_or_else(|| source_path.as_os_str())
            .to_string_lossy()
            .into_owned();

        let (id, container_path) = create_unique_container(&trash_root.join(ITEMS_DIRECTORY_NAME))?;
        let payload_path = container_path.join(PAYLOAD_NAME);
        let metadata = TrashMetadata {
            format_version: FORMAT_VERSION,
            id,
            original_path: StoredPath::from_path(&supplied_path),
            display_name,
            item_kind,
            trashed_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        };

        if let Err(error) = write_metadata(&container_path, &metadata) {
            cleanup_container(&container_path);
            return Err(error);
        }

        if let Err(source) = rename(&source_path, &payload_path) {
            cleanup_container(&container_path);
            if source.raw_os_error() == Some(libc::EXDEV) {
                return Err(TrashError::CrossDevice(source_path));
            }
            return Err(TrashError::Io {
                context: "cannot move item".to_owned(),
                source,
            });
        }

        Ok(TrashRecord {
            id,
            container_path,
            payload_path,
        })
    }

    fn ensure_root(&self) -> Result<PathBuf, TrashError> {
        ensure_private_directory(&self.root, "safe-trash folder")?;

        let canonical_root = fs::canonicalize(&self.root).map_err(|source| TrashError::Io {
            context: "cannot resolve the safe-trash folder".to_owned(),
            source,
        })?;
        let items = canonical_root.join(ITEMS_DIRECTORY_NAME);
        ensure_private_directory(&items, "safe-trash items folder")?;

        Ok(canonical_root)
    }
}

pub fn execute<R, O, E>(
    config: Config,
    current_directory: &Path,
    trash: &SafeTrash,
    input: &mut R,
    output: &mut O,
    errors: &mut E,
) -> i32
where
    R: BufRead,
    O: Write,
    E: Write,
{
    let mut failed = false;

    for path in config.paths {
        if config.prompt_mode == PromptMode::Interactive {
            if !path_exists_without_following(&absolute_path(&path, current_directory)) {
                if config.prompt_mode == PromptMode::Force {
                    continue;
                }
            } else {
                let _ = write!(
                    output,
                    "safe-trash: move '{}'? [y/N] ",
                    path.to_string_lossy()
                );
                let _ = output.flush();

                let mut response = String::new();
                match input.read_line(&mut response) {
                    Ok(_) if is_yes(&response) => {}
                    Ok(_) => continue,
                    Err(error) => {
                        let _ = writeln!(
                            errors,
                            "safe-trash: {}: cannot read confirmation: {error}",
                            path.to_string_lossy()
                        );
                        failed = true;
                        continue;
                    }
                }
            }
        }

        match trash.trash(&path, current_directory) {
            Ok(record) => {
                if config.verbose {
                    let _ = writeln!(
                        output,
                        "moved '{}' to '{}'",
                        path.to_string_lossy(),
                        record.container_path.to_string_lossy()
                    );
                }
            }
            Err(error) if error.is_missing() && config.prompt_mode == PromptMode::Force => {}
            Err(error) => {
                let _ = writeln!(errors, "safe-trash: {}: {error}", path.to_string_lossy());
                failed = true;
            }
        }
    }

    i32::from(failed)
}

fn absolute_path(path: &Path, current_directory: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        current_directory.join(path)
    }
}

fn resolved_source_path(path: &Path, metadata: &fs::Metadata) -> Result<PathBuf, TrashError> {
    if metadata.file_type().is_symlink() {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path.file_name().ok_or_else(|| TrashError::Io {
            context: "cannot resolve symbolic link path".to_owned(),
            source: io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"),
        })?;
        let resolved_parent = fs::canonicalize(parent).map_err(|source| TrashError::Io {
            context: "cannot resolve the item's parent folder".to_owned(),
            source,
        })?;
        Ok(resolved_parent.join(name))
    } else {
        fs::canonicalize(path).map_err(|source| TrashError::Io {
            context: "cannot resolve item".to_owned(),
            source,
        })
    }
}

fn protect_trash_paths(source: &Path, trash_root: &Path) -> Result<(), TrashError> {
    if source.starts_with(trash_root) || trash_root.starts_with(source) {
        return Err(TrashError::ProtectedPath(source.to_path_buf()));
    }
    Ok(())
}

fn ensure_private_directory(path: &Path, label: &str) -> Result<(), TrashError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => validate_private_directory(path, label, &metadata),
        Err(error) if is_missing_error(&error) => {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            match builder.create(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let metadata = fs::symlink_metadata(path).map_err(|source| TrashError::Io {
                        context: format!("cannot inspect {label}"),
                        source,
                    })?;
                    validate_private_directory(path, label, &metadata)
                }
                Err(source) => Err(TrashError::Io {
                    context: format!("cannot create {label}"),
                    source,
                }),
            }
        }
        Err(source) => Err(TrashError::Io {
            context: format!("cannot inspect {label}"),
            source,
        }),
    }
}

fn validate_private_directory(
    _path: &Path,
    label: &str,
    metadata: &fs::Metadata,
) -> Result<(), TrashError> {
    if metadata.file_type().is_symlink() {
        return Err(TrashError::InvalidTrashRoot(format!(
            "{label} must not be a symbolic link"
        )));
    }
    if !metadata.is_dir() {
        return Err(TrashError::InvalidTrashRoot(format!(
            "{label} is not a directory"
        )));
    }

    #[cfg(unix)]
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(TrashError::InvalidTrashRoot(format!(
            "{label} must only be accessible by its owner (use permissions 700)"
        )));
    }

    Ok(())
}

fn create_unique_container(items_root: &Path) -> Result<(Uuid, PathBuf), TrashError> {
    for _ in 0..8 {
        let id = Uuid::new_v4();
        let path = items_root.join(id.to_string());
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);

        match builder.create(&path) {
            Ok(()) => return Ok((id, path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(TrashError::Io {
                    context: "cannot create item container".to_owned(),
                    source,
                });
            }
        }
    }

    Err(TrashError::Io {
        context: "cannot create a unique item container".to_owned(),
        source: io::Error::new(io::ErrorKind::AlreadyExists, "identifier collision"),
    })
}

fn write_metadata(container: &Path, metadata: &TrashMetadata) -> Result<(), TrashError> {
    let temporary_path = container.join(METADATA_TEMP_FILE_NAME);
    let final_path = container.join(METADATA_FILE_NAME);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);

    let mut file = options
        .open(&temporary_path)
        .map_err(|source| TrashError::Io {
            context: "cannot create recovery metadata".to_owned(),
            source,
        })?;

    serde_json::to_writer_pretty(&mut file, metadata).map_err(TrashError::Metadata)?;
    file.write_all(b"\n").map_err(|source| TrashError::Io {
        context: "cannot finish recovery metadata".to_owned(),
        source,
    })?;
    file.sync_all().map_err(|source| TrashError::Io {
        context: "cannot save recovery metadata".to_owned(),
        source,
    })?;
    fs::rename(&temporary_path, &final_path).map_err(|source| TrashError::Io {
        context: "cannot finalize recovery metadata".to_owned(),
        source,
    })?;
    Ok(())
}

fn cleanup_container(container: &Path) {
    let _ = fs::remove_file(container.join(METADATA_TEMP_FILE_NAME));
    let _ = fs::remove_file(container.join(METADATA_FILE_NAME));
    let _ = fs::remove_dir(container);
}

fn item_kind(metadata: &fs::Metadata) -> ItemKind {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        ItemKind::SymbolicLink
    } else if file_type.is_dir() {
        ItemKind::Directory
    } else if file_type.is_file() {
        ItemKind::File
    } else {
        ItemKind::Other
    }
}

fn is_missing_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn path_exists_without_following(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_yes(response: &str) -> bool {
    matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

pub fn metadata_path(container: &Path) -> PathBuf {
    container.join(METADATA_FILE_NAME)
}

pub fn read_metadata(container: &Path) -> Result<TrashMetadata, TrashError> {
    let file = File::open(metadata_path(container)).map_err(|source| TrashError::Io {
        context: "cannot read recovery metadata".to_owned(),
        source,
    })?;
    serde_json::from_reader(file).map_err(TrashError::Metadata)
}

pub fn display_path(path: &OsStr) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    use tempfile::TempDir;

    fn private_dir(path: &Path) {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(path).unwrap();
    }

    #[test]
    fn prompt_flags_use_the_last_occurrence() {
        let force_last = parse_args(
            ["safe-trash", "-if", "file"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        assert_eq!(force_last.prompt_mode, PromptMode::Force);

        let interactive_last = parse_args(
            ["safe-trash", "-fi", "file"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        assert_eq!(interactive_last.prompt_mode, PromptMode::Interactive);
    }

    #[cfg(unix)]
    #[test]
    fn stores_non_utf8_paths_losslessly() {
        let path = PathBuf::from(OsString::from_vec(vec![b'/', b'n', b'a', b'm', b'e', 0x80]));

        let stored = StoredPath::from_path(&path);

        assert_eq!(stored.encoding, "unix-bytes-base64");
        assert_eq!(
            STANDARD_NO_PAD.decode(stored.value).unwrap(),
            path.as_os_str().as_bytes()
        );
    }

    #[test]
    fn cross_device_error_keeps_source_and_cleans_container() {
        let temporary = TempDir::new().unwrap();
        let source = temporary.path().join("source.txt");
        fs::write(&source, "important").unwrap();
        let root = temporary.path().join("safe-trash");
        let trash = SafeTrash::new(root.clone());

        let error = trash
            .trash_with_rename(&source, temporary.path(), |_source, _destination| {
                Err(io::Error::from_raw_os_error(libc::EXDEV))
            })
            .unwrap_err();

        assert!(matches!(error, TrashError::CrossDevice(_)));
        assert_eq!(fs::read_to_string(&source).unwrap(), "important");
        assert_eq!(fs::read_dir(root.join("items")).unwrap().count(), 0);
    }

    #[test]
    fn interactive_decline_skips_and_continues() {
        let temporary = TempDir::new().unwrap();
        let first = temporary.path().join("first.txt");
        let second = temporary.path().join("second.txt");
        fs::write(&first, "first").unwrap();
        fs::write(&second, "second").unwrap();
        let trash = SafeTrash::new(temporary.path().join("safe-trash"));
        let config = Config {
            prompt_mode: PromptMode::Interactive,
            verbose: false,
            paths: vec![first.clone(), second.clone()],
        };
        let mut input = Cursor::new(b"n\ny\n");
        let mut output = Vec::new();
        let mut errors = Vec::new();

        let status = execute(
            config,
            temporary.path(),
            &trash,
            &mut input,
            &mut output,
            &mut errors,
        );

        assert_eq!(status, 0);
        assert!(first.exists());
        assert!(!second.exists());
        assert!(errors.is_empty());
    }

    #[test]
    fn existing_public_trash_directory_is_rejected() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().join("safe-trash");
        private_dir(&root);
        #[cfg(unix)]
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        let source = temporary.path().join("source.txt");
        fs::write(&source, "important").unwrap();

        let error = SafeTrash::new(root)
            .trash(&source, temporary.path())
            .unwrap_err();

        assert!(matches!(error, TrashError::InvalidTrashRoot(_)));
        assert!(source.exists());
    }
}
