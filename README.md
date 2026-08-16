# safe-trash

`safe-trash` is a macOS command-line utility that moves files and directories
into a recoverable folder at `~/safe-trash`. It does not use the macOS Trash,
which makes it suitable as the foundation for tools that operate without Full
Disk Access.

This is an early v1. It supports same-drive moves only and intentionally does
not yet include restore, empty, expiration, or cleanup commands.

## Build

Rust 1.85 or newer and macOS 12 or newer are required.

```sh
cargo build --release
```

The executable is created at `target/release/safe-trash`.

## Usage

```text
safe-trash [OPTIONS] <PATHS...>
```

- `-f` ignores missing paths and disables prompting.
- `-i` prompts before each item.
- `-v` reports each successful move.
- `-r` and `-R` are accepted for familiarity; directories are moved intact
  with or without them.
- `--` allows paths beginning with `-`.

When `-f` and `-i` are combined, the last one wins. The command continues after
individual failures and returns a failure result after attempting every item.

Each item is stored in its own uniquely named folder under
`~/safe-trash/items`, together with JSON metadata that records its original
location. Files on another drive are left untouched because safe cross-drive
transfers are deferred to a later version.

## Test

```sh
cargo test
```

Tests use temporary directories and never access the real `~/safe-trash`.
