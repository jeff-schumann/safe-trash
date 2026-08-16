# safe-trash

`safe-trash` is a macOS command-line utility that moves files and directories
into a private, recoverable folder instead of permanently deleting them. It
does not use the macOS Trash and requires no Full Disk Access, so it is equally
usable by a person at a terminal and by a coding agent running under
restrictions.

The goal is to replace both `rm` and the macOS Trash, so that anything deleted
stays recoverable for a set number of days regardless of who or what deleted
it. Safe Trash v1.1 can move, list, and restore items on a single filesystem.
Automatic expiry and cross-filesystem support are not built yet, so do not
alias it to `rm` today.

## Requirements

- Rust 1.85 or newer
- macOS 12 or newer

## Install and remove

From this repository, install the command with:

```sh
cargo install --path . --locked
```

Remove it with:

```sh
cargo uninstall safe-trash
```

For development, `cargo build --release` creates the executable at
`target/release/safe-trash`.

## Move items

```text
safe-trash [OPTIONS] <PATHS...>
```

- `-f` ignores missing paths and disables prompting.
- `-i` prompts before each item.
- `-v` reports each successful move.
- `-r` and `-R` are accepted for familiarity; directories are moved intact
  with or without them.
- `--` allows paths beginning with `-` and files literally named `list` or
  `restore`.

Examples:

```sh
safe-trash -v report.csv
safe-trash -i draft.txt archive
safe-trash -- list
```

When `-f` and `-i` are combined, the last one wins. Safe Trash continues after
an individual input fails, then returns a failure result after attempting every
item.

Safe Trash refuses to move anything that would take a folder you are standing
in or depend on along with it:

- The current working folder and any folder containing it.
- Your home folder and any folder containing it, wherever storage is located.
- Its own storage folder, anything inside it, and any folder containing it.

These hold however the path is written — `.`, `..`, an absolute path, or any
equivalent spelling. Items *inside* these folders remain removable as normal.

## Choose the storage folder

`~/safe-trash` is the default and the intended location for everyday use. Each
item receives a unique ID and a private folder containing the payload and its
recovery information.

`SAFE_TRASH_DIR` overrides that location for the cases where home is not
usable: a process restricted to a workspace folder, or files on a volume that
home is not on. It must be set for every move, list, and restore operation.

```sh
SAFE_TRASH_DIR=/approved/workspace/.safe-trash safe-trash report.csv
SAFE_TRASH_DIR=/approved/workspace/.safe-trash safe-trash list
```

`SAFE_TRASH_DIR` must be a non-empty absolute path. An existing folder must be
private to its owner, using permissions `700`, and must not be a symbolic link.
The storage folder is created only when the first item is moved. Listing an
unused location explains that nothing has been moved there and does not create
the folder.

Use the same `SAFE_TRASH_DIR` value when listing or restoring an item that was
moved with a custom location.

## List stored items

```text
safe-trash list
safe-trash list --json
```

The readable list shows newest items first and includes each item's ID, trash
time, type, health, name, original location, and any health details. The health
labels mean:

- `ready`: everything needed for restoration is present and trustworthy.
- `incomplete`: the payload or its recovery information is missing, possibly
  because an earlier operation was interrupted.
- `invalid`: recovery information exists but is damaged, unsupported, or
  cannot be trusted.

Listing never repairs, removes, or otherwise modifies stored entries. Files in
the storage area that are not Safe Trash item IDs are left alone and ignored.

`--json` returns a stable object containing `storage_status`, `storage_path`,
and `items`. Each item contains `id`, `trashed_at`, `type`, `status`,
`display_name`, `original_path`, and `details`. Original paths include their
lossless stored representation as well as a readable display value.

When a selected storage folder has never been created, JSON output reports
`"storage_status": "not_created"` and an empty `items` array.

## Restore an item

First copy the exact ID from `safe-trash list`, then run:

```text
safe-trash restore <ID>
```

Example:

```sh
safe-trash restore 550e8400-e29b-41d4-a716-446655440000
```

Restore returns the file, populated directory, or symbolic link to its exact
original path. It never overwrites an existing destination and does not create
a missing parent folder. In either case, the stored payload and recovery
information remain untouched.

After a successful restoration, Safe Trash removes that item's recovery
information and its empty item folder. If the payload is restored but this
cleanup cannot finish, the command clearly reports that restoration succeeded
and identifies the folder requiring manual review.

## Current limitations

- Moves and restores must remain on the same filesystem. Cross-filesystem
  operations fail without moving the source or stored payload. Support is
  planned.
- Nothing is ever removed from storage. Retention and automatic expiry are
  planned; until then the folder grows until you clear it yourself.
- Restore does not overwrite, choose an alternate destination, restore in bulk,
  or search by filename.
- Safe Trash does not bypass the permissions or sandbox of the calling process.
- Linux and Windows releases, Homebrew, downloadable executables, Finder
  integration, and a graphical interface are not included.

## Validate the project

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo build --release
```

Tests use temporary home and storage folders and never access the real
`~/safe-trash`.

## Inspired by
Safe Trash was inspired by JD Gadina's https://github.com/macmade/trash, an excellent macOS utility for routing command-line deletions to the system Trash. Safe Trash is an independent Rust implementation focused on configurable recovery storage, restoration, and retention for people and automated tools alike. It is not affiliated with or endorsed by the original project.
