use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

const FORMAT_VERSION: u32 = 1;
const ITEMS_DIRECTORY_NAME: &str = "items";
const METADATA_FILE_NAME: &str = "metadata.json";
const METADATA_TEMP_FILE_NAME: &str = "metadata.json.tmp";
const PAYLOAD_NAME: &str = "payload";

mod cli;
mod recovery;

pub use cli::{
    Config, ParsedCommand, PromptMode, configured_trash_root, default_trash_root, parse_args,
};
pub use recovery::{
    EntryStatus, ListEntry, ListReport, RestoreRecord, StorageStatus, execute_list, execute_restore,
};

fn home_directory() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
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

    fn to_path(&self) -> Result<PathBuf, TrashError> {
        #[cfg(unix)]
        {
            if self.encoding != "unix-bytes-base64" {
                return Err(TrashError::InvalidStoredPath(
                    "unsupported original-path encoding".to_owned(),
                ));
            }
            let bytes = STANDARD_NO_PAD.decode(&self.value).map_err(|_| {
                TrashError::InvalidStoredPath("original path is not valid base64".to_owned())
            })?;
            let path = PathBuf::from(OsString::from_vec(bytes));
            if !path.is_absolute() {
                return Err(TrashError::InvalidStoredPath(
                    "original path is not absolute".to_owned(),
                ));
            }
            Ok(path)
        }
        #[cfg(not(unix))]
        {
            if self.encoding != "utf-8" {
                return Err(TrashError::InvalidStoredPath(
                    "unsupported original-path encoding".to_owned(),
                ));
            }
            let path = PathBuf::from(&self.value);
            if !path.is_absolute() {
                return Err(TrashError::InvalidStoredPath(
                    "original path is not absolute".to_owned(),
                ));
            }
            Ok(path)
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

impl fmt::Display for ItemKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::SymbolicLink => "symbolic_link",
            Self::Other => "other",
        })
    }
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
    ProtectedWorkingDirectory(PathBuf),
    ProtectedHomeDirectory(PathBuf),
    CrossDevice(PathBuf),
    EntryNotFound(Uuid),
    UnhealthyEntry {
        id: Uuid,
        status: EntryStatus,
        details: String,
    },
    DestinationExists(PathBuf),
    MissingDestinationParent(PathBuf),
    InvalidStoredPath(String),
    Io {
        context: String,
        source: io::Error,
    },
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
            Self::ProtectedWorkingDirectory(_) => write!(
                formatter,
                "refusing to move the current folder or a folder that contains it"
            ),
            Self::ProtectedHomeDirectory(_) => write!(
                formatter,
                "refusing to move the home folder or a folder that contains it"
            ),
            Self::CrossDevice(_) => write!(
                formatter,
                "operation crosses filesystems; cross-filesystem moves are not supported in v1.1"
            ),
            Self::EntryNotFound(id) => write!(formatter, "no stored item has ID {id}"),
            Self::UnhealthyEntry {
                id,
                status,
                details,
            } => write!(formatter, "item {id} is {status}: {details}"),
            Self::DestinationExists(path) => write!(
                formatter,
                "cannot restore because '{}' already exists",
                path.to_string_lossy()
            ),
            Self::MissingDestinationParent(path) => write!(
                formatter,
                "cannot restore because the original parent folder '{}' does not exist",
                path.to_string_lossy()
            ),
            Self::InvalidStoredPath(reason) => {
                write!(formatter, "cannot use the stored original path: {reason}")
            }
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            Self::Metadata(source) => write!(formatter, "cannot process JSON data: {source}"),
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
        protect_working_directory(&source_path, current_directory)?;
        protect_home_directory(&source_path)?;
        let prospective_trash_root = resolved_destination_path(&self.root)?;
        protect_trash_paths(&source_path, &prospective_trash_root)?;
        let trash_root = self.ensure_root()?;
        protect_trash_paths(&source_path, &trash_root)?;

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
            item_kind: item_kind(&source_metadata),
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
        ensure_private_directory(
            &canonical_root.join(ITEMS_DIRECTORY_NAME),
            "safe-trash items folder",
        )?;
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
        if config.prompt_mode == PromptMode::Interactive
            && path_exists_without_following(&absolute_path(&path, current_directory))
        {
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
        match trash.trash(&path, current_directory) {
            Ok(record) if config.verbose => {
                let _ = writeln!(
                    output,
                    "moved '{}' to '{}'",
                    path.to_string_lossy(),
                    record.container_path.to_string_lossy()
                );
            }
            Ok(_) => {}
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

fn resolved_destination_path(path: &Path) -> Result<PathBuf, TrashError> {
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if is_missing_error(&error) => {
            let parent = path.parent().ok_or_else(|| {
                TrashError::InvalidTrashRoot("storage path has no parent folder".to_owned())
            })?;
            let name = path.file_name().ok_or_else(|| {
                TrashError::InvalidTrashRoot("storage path has no folder name".to_owned())
            })?;
            let parent = fs::canonicalize(parent).map_err(|source| TrashError::Io {
                context: "cannot resolve the safe-trash folder's parent".to_owned(),
                source,
            })?;
            Ok(parent.join(name))
        }
        Err(source) => Err(TrashError::Io {
            context: "cannot resolve the safe-trash folder".to_owned(),
            source,
        }),
    }
}

// Rejects the current folder and every folder above it. Moving any of them
// would take the current folder along with it.
fn protect_working_directory(source: &Path, current_directory: &Path) -> Result<(), TrashError> {
    let current = fs::canonicalize(current_directory).map_err(|source| TrashError::Io {
        context: "cannot resolve the current folder".to_owned(),
        source,
    })?;
    if current.starts_with(source) {
        return Err(TrashError::ProtectedWorkingDirectory(source.to_path_buf()));
    }
    Ok(())
}

// Rejects the home folder and every folder above it. Items inside home stay
// removable. Without this, pointing SAFE_TRASH_DIR outside home would leave
// home unprotected, because the trash-root rules would no longer cover it.
fn protect_home_directory(source: &Path) -> Result<(), TrashError> {
    let Some(home) = home_directory() else {
        return Ok(());
    };
    let Ok(home) = fs::canonicalize(&home) else {
        return Ok(());
    };
    if home.starts_with(source) {
        return Err(TrashError::ProtectedHomeDirectory(source.to_path_buf()));
    }
    Ok(())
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

fn inspect_private_directory(path: &Path, label: &str) -> Result<Option<PathBuf>, TrashError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if is_missing_error(&error) => return Ok(None),
        Err(source) => {
            return Err(TrashError::Io {
                context: format!("cannot inspect {label}"),
                source,
            });
        }
    };
    validate_private_directory(path, label, &metadata)?;
    fs::canonicalize(path)
        .map(Some)
        .map_err(|source| TrashError::Io {
            context: format!("cannot resolve {label}"),
            source,
        })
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
    #[cfg(unix)]
    File::open(container)
        .and_then(|directory| directory.sync_all())
        .map_err(|source| TrashError::Io {
            context: "cannot save the recovery metadata directory entry".to_owned(),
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
    use tempfile::TempDir;

    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    #[cfg(unix)]
    #[test]
    fn stores_non_utf8_paths_losslessly() {
        let path = PathBuf::from(OsString::from_vec(vec![b'/', b'n', b'a', b'm', b'e', 0x80]));
        let stored = StoredPath::from_path(&path);
        assert_eq!(
            STANDARD_NO_PAD.decode(&stored.value).unwrap(),
            path.as_os_str().as_bytes()
        );
        assert_eq!(stored.to_path().unwrap(), path);
    }

    #[test]
    fn cross_device_trash_error_keeps_source_and_cleans_container() {
        let temporary = TempDir::new().unwrap();
        let source = temporary.path().join("source.txt");
        fs::write(&source, "important").unwrap();
        let trash = SafeTrash::new(temporary.path().join("safe-trash"));
        let error = trash
            .trash_with_rename(&source, temporary.path(), |_, _| {
                Err(io::Error::from_raw_os_error(libc::EXDEV))
            })
            .unwrap_err();
        assert!(matches!(error, TrashError::CrossDevice(_)));
        assert_eq!(fs::read_to_string(&source).unwrap(), "important");
        assert_eq!(fs::read_dir(trash.root().join("items")).unwrap().count(), 0);
    }

    #[test]
    fn cross_device_restore_error_keeps_payload_and_metadata() {
        let temporary = TempDir::new().unwrap();
        let source = temporary.path().join("source.txt");
        fs::write(&source, "important").unwrap();
        let trash = SafeTrash::new(temporary.path().join("safe-trash"));
        let record = trash.trash(&source, temporary.path()).unwrap();
        let error = trash
            .restore_with_rename(record.id, |_, _| {
                Err(io::Error::from_raw_os_error(libc::EXDEV))
            })
            .unwrap_err();
        assert!(matches!(error, TrashError::CrossDevice(_)));
        assert!(record.payload_path.exists());
        assert!(metadata_path(&record.container_path).exists());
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
        let status = execute(
            config,
            temporary.path(),
            &trash,
            &mut input,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        assert_eq!(status, 0);
        assert!(first.exists());
        assert!(!second.exists());
    }
}
