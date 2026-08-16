use std::env;
use std::io;
use std::process::ExitCode;

use safe_trash::{
    ParsedCommand, SafeTrash, configured_trash_root, execute, execute_list, execute_restore,
    parse_args,
};

fn main() -> ExitCode {
    let command = match parse_args(env::args_os().collect()) {
        Ok(command) => command,
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            return ExitCode::from(code as u8);
        }
    };

    let trash_root = match configured_trash_root() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("safe-trash: {error}");
            return ExitCode::from(1);
        }
    };

    let trash = SafeTrash::new(trash_root);
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let stderr = io::stderr();
    let mut errors = stderr.lock();

    let status = match command {
        ParsedCommand::Move(config) => {
            let current_directory = match env::current_dir() {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("safe-trash: cannot determine the current folder: {error}");
                    return ExitCode::from(1);
                }
            };
            execute(
                config,
                &current_directory,
                &trash,
                &mut input,
                &mut output,
                &mut errors,
            )
        }
        ParsedCommand::List { json } => execute_list(&trash, json, &mut output, &mut errors),
        ParsedCommand::Restore { id } => execute_restore(&trash, id, &mut output, &mut errors),
    };

    ExitCode::from(status as u8)
}
