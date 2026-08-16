use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use predicates::prelude::*;
use safe_trash::{ItemKind, TrashMetadata};
use tempfile::TempDir;

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;

struct TestLayout {
    _temporary: TempDir,
    home: PathBuf,
    work: PathBuf,
}

impl TestLayout {
    fn new() -> Self {
        let temporary = TempDir::new().unwrap();
        let home = temporary.path().join("home");
        let work = temporary.path().join("work");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&work).unwrap();
        Self {
            _temporary: temporary,
            home,
            work,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("safe-trash").unwrap();
        command.env("HOME", &self.home).current_dir(&self.work);
        command
    }

    fn containers(&self) -> Vec<PathBuf> {
        let items = self.home.join("safe-trash/items");
        let mut containers = fs::read_dir(items)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        containers.sort();
        containers
    }
}

fn read_metadata(container: &Path) -> TrashMetadata {
    serde_json::from_slice(&fs::read(container.join("metadata.json")).unwrap()).unwrap()
}

#[test]
fn moves_file_and_writes_recovery_metadata() {
    let layout = TestLayout::new();
    let source = layout.work.join("note.txt");
    fs::write(&source, "important").unwrap();
    let expected_original_path = fs::canonicalize(&source).unwrap();

    layout
        .command()
        .args(["-v", "note.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("moved 'note.txt'"));

    assert!(!source.exists());
    let containers = layout.containers();
    assert_eq!(containers.len(), 1);
    assert_eq!(
        fs::read_to_string(containers[0].join("payload")).unwrap(),
        "important"
    );

    let metadata = read_metadata(&containers[0]);
    assert_eq!(metadata.format_version, 1);
    assert_eq!(metadata.display_name, "note.txt");
    assert_eq!(metadata.item_kind, ItemKind::File);
    assert_eq!(
        metadata.id.to_string(),
        containers[0].file_name().unwrap().to_string_lossy()
    );
    assert_eq!(metadata.original_path.encoding, "unix-bytes-base64");
    #[cfg(unix)]
    assert_eq!(
        STANDARD_NO_PAD
            .decode(metadata.original_path.value)
            .unwrap(),
        expected_original_path.as_os_str().as_bytes()
    );
}

#[test]
fn moves_empty_and_populated_directories_without_recursive_flag() {
    let layout = TestLayout::new();
    let empty = layout.work.join("empty");
    let populated = layout.work.join("populated");
    fs::create_dir(&empty).unwrap();
    fs::create_dir(&populated).unwrap();
    fs::write(populated.join("child.txt"), "child").unwrap();

    layout
        .command()
        .args(["empty", "populated"])
        .assert()
        .success();

    assert!(!empty.exists());
    assert!(!populated.exists());
    let containers = layout.containers();
    assert_eq!(containers.len(), 2);
    assert!(containers.iter().all(|container| {
        read_metadata(container).item_kind == ItemKind::Directory
            && container.join("payload").is_dir()
    }));
    assert!(
        containers
            .iter()
            .any(|container| container.join("payload/child.txt").is_file())
    );
}

#[cfg(unix)]
#[test]
fn moves_symbolic_link_without_following_its_target() {
    let layout = TestLayout::new();
    let target = layout.work.join("target.txt");
    let link = layout.work.join("link.txt");
    fs::write(&target, "target").unwrap();
    symlink(&target, &link).unwrap();

    layout.command().arg("link.txt").assert().success();

    assert_eq!(fs::read_to_string(&target).unwrap(), "target");
    assert!(!link.exists());
    let container = layout.containers().pop().unwrap();
    assert!(
        fs::symlink_metadata(container.join("payload"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(read_metadata(&container).item_kind, ItemKind::SymbolicLink);
}

#[test]
fn duplicate_names_receive_distinct_containers() {
    let layout = TestLayout::new();
    fs::create_dir(layout.work.join("one")).unwrap();
    fs::create_dir(layout.work.join("two")).unwrap();
    fs::write(layout.work.join("one/same.txt"), "one").unwrap();
    fs::write(layout.work.join("two/same.txt"), "two").unwrap();

    layout
        .command()
        .args(["one/same.txt", "two/same.txt"])
        .assert()
        .success();

    let containers = layout.containers();
    assert_eq!(containers.len(), 2);
    assert_ne!(containers[0], containers[1]);
    let mut contents = containers
        .iter()
        .map(|container| fs::read_to_string(container.join("payload")).unwrap())
        .collect::<Vec<_>>();
    contents.sort();
    assert_eq!(contents, ["one", "two"]);
}

#[test]
fn force_ignores_missing_paths_and_last_prompt_flag_wins() {
    let force_layout = TestLayout::new();
    fs::write(force_layout.work.join("file.txt"), "file").unwrap();
    force_layout
        .command()
        .args(["-if", "missing.txt", "file.txt"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
    assert!(!force_layout.work.join("file.txt").exists());

    let interactive_layout = TestLayout::new();
    fs::write(interactive_layout.work.join("file.txt"), "file").unwrap();
    interactive_layout
        .command()
        .args(["-fi", "file.txt"])
        .write_stdin("n\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("[y/N]"));
    assert!(interactive_layout.work.join("file.txt").exists());
}

#[test]
fn failure_does_not_prevent_later_items_from_moving() {
    let layout = TestLayout::new();
    let good = layout.work.join("good.txt");
    fs::write(&good, "good").unwrap();

    layout
        .command()
        .arg(&layout.home)
        .arg("good.txt")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("refusing to move"));

    assert!(layout.home.exists());
    assert!(!good.exists());
    assert_eq!(layout.containers().len(), 1);
}

#[test]
fn rejects_the_trash_root_and_items_already_inside_it() {
    let layout = TestLayout::new();
    fs::write(layout.work.join("seed.txt"), "seed").unwrap();
    layout.command().arg("seed.txt").assert().success();

    let container = layout.containers().pop().unwrap();
    let payload = container.join("payload");
    let trash_root = layout.home.join("safe-trash");
    layout
        .command()
        .arg(&trash_root)
        .arg(&payload)
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("refusing to move").count(2));

    assert!(trash_root.exists());
    assert_eq!(fs::read_to_string(payload).unwrap(), "seed");
}

#[test]
fn missing_path_is_an_error_without_force() {
    let layout = TestLayout::new();

    layout
        .command()
        .arg("missing.txt")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("no such file or directory"));

    assert!(!layout.home.join("safe-trash").exists());
}

#[test]
fn recursive_flags_are_accepted_and_double_dash_allows_dash_paths() {
    let layout = TestLayout::new();
    let source = layout.work.join("-important");
    fs::write(&source, "important").unwrap();

    layout
        .command()
        .args(["-rR", "--", "-important"])
        .assert()
        .success();

    assert!(!source.exists());
}

#[test]
fn invalid_usage_returns_code_two() {
    let layout = TestLayout::new();
    layout
        .command()
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("Usage:"));

    layout.command().arg("--unknown").assert().failure().code(2);
}

#[cfg(unix)]
#[test]
fn rejects_a_symbolic_link_as_the_trash_root() {
    let layout = TestLayout::new();
    let redirected = layout.home.join("redirected");
    fs::create_dir(&redirected).unwrap();
    symlink(&redirected, layout.home.join("safe-trash")).unwrap();
    let source = layout.work.join("source.txt");
    fs::write(&source, "important").unwrap();

    layout
        .command()
        .arg("source.txt")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("must not be a symbolic link"));

    assert_eq!(fs::read_to_string(source).unwrap(), "important");
    assert!(fs::read_dir(redirected).unwrap().next().is_none());
}
