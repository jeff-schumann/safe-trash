use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;

use clap::error::ErrorKind;
use clap::{ArgAction, CommandFactory, Parser, Subcommand};
use uuid::Uuid;

use crate::TrashError;

const SAFE_TRASH_DIR_ENV: &str = "SAFE_TRASH_DIR";
const TRASH_DIRECTORY_NAME: &str = "safe-trash";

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
    let home = crate::home_directory().ok_or(TrashError::HomeDirectoryUnavailable)?;
    Ok(home.join(TRASH_DIRECTORY_NAME))
}
