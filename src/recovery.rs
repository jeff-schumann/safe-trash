use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::{
    FORMAT_VERSION, ITEMS_DIRECTORY_NAME, ItemKind, METADATA_FILE_NAME, PAYLOAD_NAME, SafeTrash,
    StoredPath, TrashError, inspect_private_directory, is_missing_error, item_kind, metadata_path,
    read_metadata,
};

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

enum ItemsRoot {
    NotCreated,
    Empty,
    Available(PathBuf),
}

impl SafeTrash {
    pub fn list(&self) -> Result<ListReport, TrashError> {
        let storage_path = self.root().to_string_lossy().into_owned();
        let items_root = match self.existing_items_root()? {
            ItemsRoot::NotCreated => {
                return Ok(ListReport {
                    storage_status: StorageStatus::NotCreated,
                    storage_path,
                    items: Vec::new(),
                });
            }
            ItemsRoot::Empty => None,
            ItemsRoot::Available(path) => Some(path),
        };

        let mut entries = match items_root {
            Some(path) => scan_items(&path)?,
            None => Vec::new(),
        };
        entries.sort_by(|left, right| {
            right
                .sort_time
                .cmp(&left.sort_time)
                .then_with(|| left.entry.id.cmp(&right.entry.id))
        });

        Ok(ListReport {
            storage_status: StorageStatus::Available,
            storage_path,
            items: entries.into_iter().map(|item| item.entry).collect(),
        })
    }

    pub fn restore(&self, id: Uuid) -> Result<RestoreRecord, TrashError> {
        self.restore_with_rename(id, rename_without_overwrite)
    }

    pub(crate) fn restore_with_rename<F>(
        &self,
        id: Uuid,
        rename: F,
    ) -> Result<RestoreRecord, TrashError>
    where
        F: FnOnce(&Path, &Path) -> io::Result<()>,
    {
        let ItemsRoot::Available(items_root) = self.existing_items_root()? else {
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

    fn existing_items_root(&self) -> Result<ItemsRoot, TrashError> {
        let root = match inspect_private_directory(self.root(), "safe-trash folder")? {
            Some(path) => path,
            None => return Ok(ItemsRoot::NotCreated),
        };
        match inspect_private_directory(
            &root.join(ITEMS_DIRECTORY_NAME),
            "safe-trash items folder",
        )? {
            Some(path) => Ok(ItemsRoot::Available(path)),
            None => Ok(ItemsRoot::Empty),
        }
    }
}

fn scan_items(items_root: &Path) -> Result<Vec<InspectedEntry>, TrashError> {
    let mut items = Vec::new();
    let entries = fs::read_dir(items_root).map_err(|source| TrashError::Io {
        context: "cannot read the safe-trash items folder".to_owned(),
        source,
    })?;
    for entry in entries {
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
        items.push(inspect_entry(id, &entry.path()));
    }
    Ok(items)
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

fn write_human_list(output: &mut impl Write, report: &ListReport) -> Result<(), TrashError> {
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

    writeln!(
        output,
        "{:<36}  {:<24}  {:<13}  {:<10}  NAME  ORIGINAL LOCATION  DETAILS",
        "ID", "TRASHED AT", "TYPE", "STATUS"
    )
    .map_err(output_error)?;
    for entry in &report.items {
        let item_kind = entry
            .item_kind
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "-".to_owned());
        let original_path = entry
            .original_path
            .as_ref()
            .map(|path| path.display.as_str());
        writeln!(
            output,
            "{:<36}  {:<24}  {:<13}  {:<10}  {}  {}  {}",
            entry.id,
            entry.trashed_at.as_deref().unwrap_or("-"),
            item_kind,
            entry.status,
            display_cell(entry.display_name.as_deref()),
            display_cell(original_path),
            display_cell(entry.details.as_deref()),
        )
        .map_err(output_error)?;
    }
    Ok(())
}

fn output_error(source: io::Error) -> TrashError {
    TrashError::Io {
        context: "cannot write output".to_owned(),
        source,
    }
}

fn escape_for_table(value: &str) -> String {
    value.chars().flat_map(char::escape_default).collect()
}

fn display_cell(value: Option<&str>) -> String {
    value
        .map(escape_for_table)
        .unwrap_or_else(|| "-".to_owned())
}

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

    fn unhealthy(mut self, status: EntryStatus, details: &str) -> Self {
        self.entry.status = status;
        self.entry.details = Some(details.to_owned());
        self
    }

    fn incomplete(self, details: &str) -> Self {
        self.unhealthy(EntryStatus::Incomplete, details)
    }

    fn invalid(self, details: &str) -> Self {
        self.unhealthy(EntryStatus::Invalid, details)
    }
}

fn inspect_entry(id: Uuid, container: &Path) -> InspectedEntry {
    let mut inspected = InspectedEntry::new(id);
    let container_metadata = match fs::symlink_metadata(container) {
        Ok(metadata) => metadata,
        Err(error) if is_missing_error(&error) => {
            return inspected.incomplete("item container is missing");
        }
        Err(_) => return inspected.invalid("item container is unreadable"),
    };
    if container_metadata.file_type().is_symlink() {
        return inspected.invalid("item container is a symbolic link and was not followed");
    }
    if !container_metadata.is_dir() {
        return inspected.invalid("item container is not a folder");
    }
    #[cfg(unix)]
    if !private_permissions(&container_metadata, 0o700) {
        return inspected.invalid("item container is not private (expected permissions 700)");
    }

    let metadata_info = match fs::symlink_metadata(metadata_path(container)) {
        Ok(metadata) => metadata,
        Err(error) if is_missing_error(&error) => {
            return inspected.incomplete("recovery metadata is missing");
        }
        Err(_) => return inspected.invalid("recovery metadata is unreadable"),
    };
    if metadata_info.file_type().is_symlink() || !metadata_info.is_file() {
        return inspected.invalid("recovery metadata is not a regular file");
    }
    #[cfg(unix)]
    if !private_permissions(&metadata_info, 0o600) {
        return inspected.invalid("recovery metadata is not private (expected permissions 600)");
    }

    let metadata = match read_metadata(container) {
        Ok(metadata) => metadata,
        Err(_) => return inspected.invalid("recovery metadata is unreadable or malformed"),
    };
    inspected.entry.trashed_at = Some(metadata.trashed_at.clone());
    inspected.entry.item_kind = Some(metadata.item_kind.clone());
    inspected.entry.display_name = Some(metadata.display_name.clone());
    inspected.entry.original_path = Some(metadata.original_path.clone());
    inspected.sort_time = match DateTime::parse_from_rfc3339(&metadata.trashed_at) {
        Ok(time) => Some(time.with_timezone(&Utc)),
        Err(_) => return inspected.invalid("trash time is not valid"),
    };
    if metadata.id != id {
        return inspected.invalid("metadata ID does not match its item container");
    }
    if metadata.format_version != FORMAT_VERSION {
        return inspected
            .invalid("metadata version is not supported by this version of Safe Trash");
    }
    if metadata.item_kind == ItemKind::Other {
        return inspected.invalid("stored item type is not supported for restoration");
    }
    inspected.original_path = match metadata.original_path.to_path() {
        Ok(path) => Some(path),
        Err(_) => return inspected.invalid("stored original path cannot be decoded safely"),
    };
    let payload_metadata = match fs::symlink_metadata(container.join(PAYLOAD_NAME)) {
        Ok(metadata) => metadata,
        Err(error) if is_missing_error(&error) => {
            return inspected.incomplete("stored payload is missing");
        }
        Err(_) => return inspected.invalid("stored payload is unreadable"),
    };
    if item_kind(&payload_metadata) != metadata.item_kind {
        return inspected.invalid("stored payload type does not match its recovery metadata");
    }
    inspected.entry.status = EntryStatus::Ready;
    inspected.entry.details = None;
    inspected
}

#[cfg(unix)]
fn private_permissions(metadata: &fs::Metadata, expected: u32) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777 == expected
}

fn cleanup_restored_container(container: &Path) -> Result<(), String> {
    fs::remove_file(container.join(METADATA_FILE_NAME))
        .map_err(|error| format!("cannot remove recovery metadata: {error}"))?;
    fs::remove_dir(container).map_err(|error| format!("cannot remove item container: {error}"))
}

#[cfg(target_os = "macos")]
fn rename_without_overwrite(source: &Path, destination: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "source path contains NUL"))?;
    let destination = CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "destination path contains NUL")
    })?;

    // SAFETY: Both pointers remain valid for the call. RENAME_EXCL prevents overwrite.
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
