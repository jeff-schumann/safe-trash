use std::env;
use std::io;
use std::process::ExitCode;

use safe_trash::{SafeTrash, default_trash_root, execute, parse_args};

fn main() -> ExitCode {
    let config = match parse_args(env::args_os().collect()) {
        Ok(config) => config,
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            return ExitCode::from(code as u8);
        }
    };

    let current_directory = match env::current_dir() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("safe-trash: cannot determine the current folder: {error}");
            return ExitCode::from(1);
        }
    };
    let trash_root = match default_trash_root() {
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

    ExitCode::from(execute(
        config,
        &current_directory,
        &trash,
        &mut input,
        &mut output,
        &mut errors,
    ) as u8)
}
