use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use chrono::{DateTime, SecondsFormat, Utc};
use clap::error::ErrorKind;
use clap::{ArgAction, CommandFactory, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

const FORMAT_VERSION: u32 = 1;
const TRASH_DIRECTORY_NAME: &str = "safe-trash";
const ITEMS_DIRECTORY_NAME: &str = "items";
const METADATA_FILE_NAME: &str = "metadata.json";
const METADATA_TEMP_FILE_NAME: &str = "metadata.json.tmp";
const PAYLOAD_NAME: &str = "payload";
const SAFE_TRASH_DIR_ENV: &str = "SAFE_TRASH_DIR";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMode {
    Normal,
    Force,
    Interactive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub prompt_mode: PromptMode,
    pub verbose: bool,
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedCommand {
    Move(Config),
    List { json: bool },
    Restore { id: Uuid },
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
    #[command(subcommand)]
    command: Option<CliSubcommand>,
    /// Files or directories to move
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum CliSubcommand {
    /// Show stored items, newest first
    List {
        /// Produce stable, machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Return one stored item to its original location
    Restore {
        /// Exact item ID shown by `safe-trash list`
        #[arg(value_name = "ID")]
        id: Uuid,
    },
}

pub fn parse_args(args: Vec<OsString>) -> Result<ParsedCommand, clap::Error> {
    let prompt_mode = last_prompt_mode(&args);
    let cli = Cli::try_parse_from(args)?;
    match cli.command {
        Some(CliSubcommand::List { json }) => Ok(ParsedCommand::List { json }),
        Some(CliSubcommand::Restore { id }) => Ok(ParsedCommand::Restore { id }),
        None if cli.paths.is_empty() => Err(Cli::command().error(
            ErrorKind::MissingRequiredArgument,
            "the following required arguments were not provided:\n  <PATH>...",
        )),
        None => Ok(ParsedCommand::Move(Config {
            prompt_mode: prompt_mode.unwrap_or(if cli.interactive > 0 {
                PromptMode::Interactive
            } else if cli.force > 0 {
                PromptMode::Force
            } else {
                PromptMode::Normal
            }),
            verbose: cli.verbose > 0,
            paths: cli.paths,
        })),
    }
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

pub fn configured_trash_root() -> Result<PathBuf, TrashError> {
    match env::var_os(SAFE_TRASH_DIR_ENV) {
        Some(value) => {
            if value.is_empty() {
                return Err(TrashError::InvalidTrashRoot(format!(
                    "{SAFE_TRASH_DIR_ENV} must not be empty"
                )));
            }
            let path = PathBuf::from(value);
            if !path.is_absolute() {
                return Err(TrashError::InvalidTrashRoot(format!(
                    "{SAFE_TRASH_DIR_ENV} must contain an absolute path"
                )));
            }
            Ok(path)
        }
        None => default_trash_root(),
    }
}

pub fn default_trash_root() -> Result<PathBuf, TrashError> {
    let home = home_directory().ok_or(TrashError::HomeDirectoryUnavailable)?;
    Ok(home.join(TRASH_DIRECTORY_NAME))
}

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

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    Ready,
    Incomplete,
    Invalid,
}

impl fmt::Display for EntryStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Ready => "ready",
            Self::Incomplete => "incomplete",
            Self::Invalid => "invalid",
        })
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ListEntry {
    pub id: Uuid,
    pub trashed_at: Option<String>,
    #[serde(rename = "type")]
    pub item_kind: Option<ItemKind>,
    pub status: EntryStatus,
    pub display_name: Option<String>,
    pub original_path: Option<StoredPath>,
    pub details: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StorageStatus {
    Available,
    NotCreated,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ListReport {
    pub storage_status: StorageStatus,
    pub storage_path: String,
    pub items: Vec<ListEntry>,
}

#[derive(Debug, Clone)]
pub struct RestoreRecord {
    pub id: Uuid,
    pub destination: PathBuf,
    pub container_path: PathBuf,
    pub cleanup_warning: Option<String>,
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

    pub fn list(&self) -> Result<ListReport, TrashError> {
        let storage_path = self.root.to_string_lossy().into_owned();
        let Some(items_root) = self.existing_items_root()? else {
            return Ok(ListReport {
                storage_status: StorageStatus::NotCreated,
                storage_path,
                items: Vec::new(),
            });
        };
        let mut inspected = Vec::new();
        if let Some(items_root) = items_root {
            for entry in fs::read_dir(items_root).map_err(|source| TrashError::Io {
                context: "cannot read the safe-trash items folder".to_owned(),
                source,
            })? {
                let entry = entry.map_err(|source| TrashError::Io {
                    context: "cannot read an item in the safe-trash folder".to_owned(),
                    source,
                })?;
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let Ok(id) = Uuid::parse_str(&name) else {
                    continue;
                };
                inspected.push(inspect_entry(id, &entry.path()));
            }
        }
        inspected.sort_by(|left, right| {
            right
                .sort_time
                .cmp(&left.sort_time)
                .then_with(|| left.entry.id.cmp(&right.entry.id))
        });
        Ok(ListReport {
            storage_status: StorageStatus::Available,
            storage_path,
            items: inspected.into_iter().map(|item| item.entry).collect(),
        })
    }

    pub fn restore(&self, id: Uuid) -> Result<RestoreRecord, TrashError> {
        self.restore_with_rename(id, rename_without_overwrite)
    }

    fn restore_with_rename<F>(&self, id: Uuid, rename: F) -> Result<RestoreRecord, TrashError>
    where
        F: FnOnce(&Path, &Path) -> io::Result<()>,
    {
        let Some(Some(items_root)) = self.existing_items_root()? else {
            return Err(TrashError::EntryNotFound(id));
        };
        let container_path = items_root.join(id.to_string());
        match fs::symlink_metadata(&container_path) {
            Ok(_) => {}
            Err(error) if is_missing_error(&error) => return Err(TrashError::EntryNotFound(id)),
            Err(source) => {
                return Err(TrashError::Io {
                    context: "cannot inspect the item container".to_owned(),
                    source,
                });
            }
        }
        let inspected = inspect_entry(id, &container_path);
        if inspected.entry.status != EntryStatus::Ready {
            return Err(TrashError::UnhealthyEntry {
                id,
                status: inspected.entry.status,
                details: inspected
                    .entry
                    .details
                    .unwrap_or_else(|| "recovery information cannot be trusted".to_owned()),
            });
        }
        let destination = inspected
            .original_path
            .ok_or_else(|| TrashError::InvalidStoredPath("original path is missing".to_owned()))?;
        let parent = destination.parent().ok_or_else(|| {
            TrashError::InvalidStoredPath("original path has no parent folder".to_owned())
        })?;
        match fs::metadata(parent) {
            Ok(metadata) if metadata.is_dir() => {}
            _ => return Err(TrashError::MissingDestinationParent(parent.to_path_buf())),
        }
        match fs::symlink_metadata(&destination) {
            Ok(_) => return Err(TrashError::DestinationExists(destination)),
            Err(error) if is_missing_error(&error) => {}
            Err(source) => {
                return Err(TrashError::Io {
                    context: "cannot inspect the original destination".to_owned(),
                    source,
                });
            }
        }
        let payload_path = container_path.join(PAYLOAD_NAME);
        if let Err(source) = rename(&payload_path, &destination) {
            if source.raw_os_error() == Some(libc::EXDEV) {
                return Err(TrashError::CrossDevice(payload_path));
            }
            if source.kind() == io::ErrorKind::AlreadyExists
                || source.raw_os_error() == Some(libc::EEXIST)
            {
                return Err(TrashError::DestinationExists(destination));
            }
            return Err(TrashError::Io {
                context: "cannot restore item".to_owned(),
                source,
            });
        }
        let cleanup_warning = cleanup_restored_container(&container_path).err();
        Ok(RestoreRecord {
            id,
            destination,
            container_path,
            cleanup_warning,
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

    // None: storage is absent. Some(None): storage exists but has no items folder.
    fn existing_items_root(&self) -> Result<Option<Option<PathBuf>>, TrashError> {
        let root_metadata = match fs::symlink_metadata(&self.root) {
            Ok(metadata) => metadata,
            Err(error) if is_missing_error(&error) => return Ok(None),
            Err(source) => {
                return Err(TrashError::Io {
                    context: "cannot inspect the safe-trash folder".to_owned(),
                    source,
                });
            }
        };
        validate_private_directory(&self.root, "safe-trash folder", &root_metadata)?;
        let root = fs::canonicalize(&self.root).map_err(|source| TrashError::Io {
            context: "cannot resolve the safe-trash folder".to_owned(),
            source,
        })?;
        let items = root.join(ITEMS_DIRECTORY_NAME);
        let items_metadata = match fs::symlink_metadata(&items) {
            Ok(metadata) => metadata,
            Err(error) if is_missing_error(&error) => return Ok(Some(None)),
            Err(source) => {
                return Err(TrashError::Io {
                    context: "cannot inspect the safe-trash items folder".to_owned(),
                    source,
                });
            }
        };
        validate_private_directory(&items, "safe-trash items folder", &items_metadata)?;
        Ok(Some(Some(items)))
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

pub fn execute_list<O: Write, E: Write>(
    trash: &SafeTrash,
    json: bool,
    output: &mut O,
    errors: &mut E,
) -> i32 {
    let report = match trash.list() {
        Ok(report) => report,
        Err(error) => {
            let _ = writeln!(errors, "safe-trash: {error}");
            return 1;
        }
    };
    let result = if json {
        serde_json::to_writer_pretty(&mut *output, &report)
            .map_err(TrashError::Metadata)
            .and_then(|()| writeln!(output).map_err(output_error))
    } else {
        write_human_list(output, &report)
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(errors, "safe-trash: {error}");
            1
        }
    }
}

pub fn execute_restore<O: Write, E: Write>(
    trash: &SafeTrash,
    id: Uuid,
    output: &mut O,
    errors: &mut E,
) -> i32 {
    match trash.restore(id) {
        Ok(record) => {
            let _ = writeln!(
                output,
                "restored item {} to '{}'",
                record.id,
                record.destination.to_string_lossy()
            );
            if let Some(warning) = record.cleanup_warning {
                let _ = writeln!(
                    errors,
                    "safe-trash: restoration succeeded, but cleanup is required in '{}': {warning}",
                    record.container_path.to_string_lossy()
                );
                1
            } else {
                0
            }
        }
        Err(error) => {
            let _ = writeln!(errors, "safe-trash: {error}");
            1
        }
    }
}

fn write_human_list<O: Write>(output: &mut O, report: &ListReport) -> Result<(), TrashError> {
    if report.storage_status == StorageStatus::NotCreated {
        writeln!(
            output,
            "No Safe Trash storage exists at '{}'.",
            escape_for_table(&report.storage_path)
        )
        .map_err(output_error)?;
        writeln!(output, "Nothing has been moved to this location yet.").map_err(output_error)?;
        return Ok(());
    }
    if report.items.is_empty() {
        writeln!(
            output,
            "Safe Trash storage exists at '{}', but it contains no stored items.",
            escape_for_table(&report.storage_path)
        )
        .map_err(output_error)?;
        return Ok(());
    }
    let headers = [
        "ID",
        "TRASHED AT",
        "TYPE",
        "STATUS",
        "NAME",
        "ORIGINAL LOCATION",
        "DETAILS",
    ];
    let rows = report
        .items
        .iter()
        .map(|entry| {
            [
                entry.id.to_string(),
                entry.trashed_at.clone().unwrap_or_else(|| "-".to_owned()),
                entry
                    .item_kind
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "-".to_owned()),
                entry.status.to_string(),
                entry
                    .display_name
                    .as_deref()
                    .map(escape_for_table)
                    .unwrap_or_else(|| "-".to_owned()),
                entry
                    .original_path
                    .as_ref()
                    .map(|path| escape_for_table(&path.display))
                    .unwrap_or_else(|| "-".to_owned()),
                entry
                    .details
                    .as_deref()
                    .map(escape_for_table)
                    .unwrap_or_else(|| "-".to_owned()),
            ]
        })
        .collect::<Vec<_>>();
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (index, value) in row.iter().enumerate() {
            widths[index] = widths[index].max(value.len());
        }
    }
    write_table_row(output, &headers, &widths)?;
    let divider = widths.map(|width| "-".repeat(width));
    write_table_row(output, &divider.each_ref().map(String::as_str), &widths)?;
    for row in rows {
        write_table_row(output, &row.each_ref().map(String::as_str), &widths)?;
    }
    Ok(())
}

fn write_table_row<O: Write>(
    output: &mut O,
    values: &[&str; 7],
    widths: &[usize; 7],
) -> Result<(), TrashError> {
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            write!(output, "  ").map_err(output_error)?;
        }
        write!(output, "{value:<width$}", width = widths[index]).map_err(output_error)?;
    }
    writeln!(output).map_err(output_error)
}

fn output_error(source: io::Error) -> TrashError {
    TrashError::Io {
        context: "cannot write output".to_owned(),
        source,
    }
}

fn escape_for_table(value: &str) -> String {
    value
        .chars()
        .flat_map(|character| match character {
            '\n' => "\\n".chars().collect::<Vec<_>>(),
            '\r' => "\\r".chars().collect(),
            '\t' => "\\t".chars().collect(),
            character if character.is_control() => {
                format!("\\u{{{:x}}}", character as u32).chars().collect()
            }
            character => vec![character],
        })
        .collect()
}

#[derive(Debug)]
struct InspectedEntry {
    entry: ListEntry,
    original_path: Option<PathBuf>,
    sort_time: Option<DateTime<Utc>>,
}

impl InspectedEntry {
    fn new(id: Uuid) -> Self {
        Self {
            entry: ListEntry {
                id,
                trashed_at: None,
                item_kind: None,
                status: EntryStatus::Invalid,
                display_name: None,
                original_path: None,
                details: None,
            },
            original_path: None,
            sort_time: None,
        }
    }

    fn with_status(mut self, status: EntryStatus, details: &str) -> Self {
        self.entry.status = status;
        self.entry.details = Some(details.to_owned());
        self
    }
}

fn inspect_entry(id: Uuid, container: &Path) -> InspectedEntry {
    let mut inspected = InspectedEntry::new(id);
    let container_metadata = match fs::symlink_metadata(container) {
        Ok(metadata) => metadata,
        Err(error) if is_missing_error(&error) => {
            return inspected.with_status(EntryStatus::Incomplete, "item container is missing");
        }
        Err(_) => {
            return inspected.with_status(EntryStatus::Invalid, "item container is unreadable");
        }
    };
    if container_metadata.file_type().is_symlink() {
        return inspected.with_status(
            EntryStatus::Invalid,
            "item container is a symbolic link and was not followed",
        );
    }
    if !container_metadata.is_dir() {
        return inspected.with_status(EntryStatus::Invalid, "item container is not a folder");
    }
    #[cfg(unix)]
    if container_metadata.permissions().mode() & 0o077 != 0 {
        return inspected.with_status(
            EntryStatus::Invalid,
            "item container is not private (expected permissions 700)",
        );
    }
    let metadata_info = match fs::symlink_metadata(metadata_path(container)) {
        Ok(metadata) => metadata,
        Err(error) if is_missing_error(&error) => {
            return inspected.with_status(EntryStatus::Incomplete, "recovery metadata is missing");
        }
        Err(_) => {
            return inspected.with_status(EntryStatus::Invalid, "recovery metadata is unreadable");
        }
    };
    if metadata_info.file_type().is_symlink() || !metadata_info.is_file() {
        return inspected.with_status(
            EntryStatus::Invalid,
            "recovery metadata is not a regular file",
        );
    }
    #[cfg(unix)]
    if metadata_info.permissions().mode() & 0o077 != 0 {
        return inspected.with_status(
            EntryStatus::Invalid,
            "recovery metadata is not private (expected permissions 600)",
        );
    }
    let metadata = match read_metadata(container) {
        Ok(metadata) => metadata,
        Err(_) => {
            return inspected.with_status(
                EntryStatus::Invalid,
                "recovery metadata is unreadable or malformed",
            );
        }
    };
    inspected.entry.trashed_at = Some(metadata.trashed_at.clone());
    inspected.entry.item_kind = Some(metadata.item_kind.clone());
    inspected.entry.display_name = Some(metadata.display_name.clone());
    inspected.entry.original_path = Some(metadata.original_path.clone());
    inspected.sort_time = match DateTime::parse_from_rfc3339(&metadata.trashed_at) {
        Ok(time) => Some(time.with_timezone(&Utc)),
        Err(_) => return inspected.with_status(EntryStatus::Invalid, "trash time is not valid"),
    };
    if metadata.id != id {
        return inspected.with_status(
            EntryStatus::Invalid,
            "metadata ID does not match its item container",
        );
    }
    if metadata.format_version != FORMAT_VERSION {
        return inspected.with_status(
            EntryStatus::Invalid,
            "metadata version is not supported by this version of Safe Trash",
        );
    }
    if metadata.item_kind == ItemKind::Other {
        return inspected.with_status(
            EntryStatus::Invalid,
            "stored item type is not supported for restoration",
        );
    }
    inspected.original_path = match metadata.original_path.to_path() {
        Ok(path) => Some(path),
        Err(_) => {
            return inspected.with_status(
                EntryStatus::Invalid,
                "stored original path cannot be decoded safely",
            );
        }
    };
    let payload_metadata = match fs::symlink_metadata(container.join(PAYLOAD_NAME)) {
        Ok(metadata) => metadata,
        Err(error) if is_missing_error(&error) => {
            return inspected.with_status(EntryStatus::Incomplete, "stored payload is missing");
        }
        Err(_) => {
            return inspected.with_status(EntryStatus::Invalid, "stored payload is unreadable");
        }
    };
    if item_kind(&payload_metadata) != metadata.item_kind {
        return inspected.with_status(
            EntryStatus::Invalid,
            "stored payload type does not match its recovery metadata",
        );
    }
    inspected.entry.status = EntryStatus::Ready;
    inspected.entry.details = None;
    inspected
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

fn cleanup_restored_container(container: &Path) -> Result<(), String> {
    fs::remove_file(metadata_path(container))
        .map_err(|error| format!("cannot remove recovery metadata: {error}"))?;
    fs::remove_dir(container).map_err(|error| format!("cannot remove item container: {error}"))
}

#[cfg(target_os = "macos")]
fn rename_without_overwrite(source: &Path, destination: &Path) -> io::Result<()> {
    use std::ffi::CString;

    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "source path contains NUL"))?;
    let destination = CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "destination path contains NUL")
    })?;

    // SAFETY: Both pointers come from live CString values and remain valid for
    // the duration of the call. RENAME_EXCL provides atomic no-overwrite behavior.
    let result =
        unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn rename_without_overwrite(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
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

    fn move_config(command: ParsedCommand) -> Config {
        match command {
            ParsedCommand::Move(config) => config,
            _ => panic!("expected move command"),
        }
    }

    #[test]
    fn prompt_flags_use_the_last_occurrence() {
        let parse = |args: &[&str]| parse_args(args.iter().map(OsString::from).collect()).unwrap();
        assert_eq!(
            move_config(parse(&["safe-trash", "-if", "file"])).prompt_mode,
            PromptMode::Force
        );
        assert_eq!(
            move_config(parse(&["safe-trash", "-fi", "file"])).prompt_mode,
            PromptMode::Interactive
        );
    }

    #[test]
    fn command_names_can_be_moved_after_double_dash() {
        for name in ["list", "restore"] {
            let command = parse_args(
                ["safe-trash", "--", name]
                    .into_iter()
                    .map(OsString::from)
                    .collect(),
            )
            .unwrap();
            assert_eq!(move_config(command).paths, [PathBuf::from(name)]);
        }
    }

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
