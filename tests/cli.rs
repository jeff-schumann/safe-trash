use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use predicates::prelude::*;
use safe_trash::{ItemKind, TrashMetadata};
use tempfile::TempDir;
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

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
        command
            .env("HOME", &self.home)
            .env_remove("SAFE_TRASH_DIR")
            .current_dir(&self.work);
        command
    }

    fn command_with_root(&self, root: &Path) -> Command {
        let mut command = self.command();
        command.env("SAFE_TRASH_DIR", root);
        command
    }

    fn command_in(&self, directory: &Path) -> Command {
        let mut command = self.command();
        command.current_dir(directory);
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

#[cfg(unix)]
fn private_dir(path: &Path) {
    fs::create_dir(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn write_metadata(container: &Path, metadata: &TrashMetadata) {
    let path = container.join("metadata.json");
    fs::write(&path, serde_json::to_vec_pretty(metadata).unwrap()).unwrap();
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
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
    fs::write(layout.work.join("list"), "list").unwrap();
    fs::write(layout.work.join("restore"), "restore").unwrap();

    layout
        .command()
        .args(["-rR", "--", "-important", "list", "restore"])
        .assert()
        .success();

    assert!(!source.exists());
    assert!(!layout.work.join("list").exists());
    assert!(!layout.work.join("restore").exists());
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

#[test]
fn rejects_current_and_parent_folders_in_equivalent_spellings() {
    let layout = TestLayout::new();
    let parent = layout.work.parent().unwrap().to_path_buf();

    for path in [
        PathBuf::from("."),
        layout.work.clone(),
        layout.work.join("."),
        PathBuf::from(".."),
        parent.clone(),
        layout.work.join("../work/.."),
    ] {
        layout
            .command()
            .arg(path)
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains(
                "current folder or a folder that contains it",
            ));
    }

    assert!(layout.work.exists());
    assert!(parent.exists());
    assert!(!layout.home.join("safe-trash").exists());
}

#[test]
fn rejects_any_folder_containing_the_current_one_but_allows_folders_below_it() {
    let layout = TestLayout::new();
    let deep = layout.work.join("sub/deep");
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("file.txt"), "payload").unwrap();

    for path in [PathBuf::from("../.."), layout.work.clone()] {
        layout
            .command_in(&deep)
            .arg(path)
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains(
                "current folder or a folder that contains it",
            ));
    }
    assert_eq!(
        fs::read_to_string(deep.join("file.txt")).unwrap(),
        "payload"
    );

    // A folder below the current one is still removable.
    layout.command().arg("sub").assert().success();
    assert!(!layout.work.join("sub").exists());
}

#[test]
fn rejects_the_home_folder_even_when_storage_is_outside_it() {
    let layout = TestLayout::new();
    let store = layout.work.join("agent-store");
    let keepsake = layout.home.join("important.txt");
    fs::write(&keepsake, "documents").unwrap();

    layout
        .command_with_root(&store)
        .arg(&layout.home)
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("home folder"));

    assert_eq!(fs::read_to_string(&keepsake).unwrap(), "documents");
    assert!(!store.exists());

    // Items inside the home folder are still removable.
    layout
        .command_with_root(&store)
        .arg(&keepsake)
        .assert()
        .success();
    assert!(!keepsake.exists());
}

#[test]
fn missing_storage_is_explained_without_being_created() {
    let layout = TestLayout::new();
    let root = layout.home.join("agent-trash");

    layout
        .command_with_root(&root)
        .arg("list")
        .assert()
        .success()
        .stdout(
            predicate::str::contains("No Safe Trash storage exists").and(predicate::str::contains(
                "Nothing has been moved to this location yet",
            )),
        );
    assert!(!root.exists());

    let output = layout
        .command_with_root(&root)
        .args(["list", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["storage_status"], "not_created");
    assert_eq!(report["storage_path"], root.to_string_lossy().as_ref());
    assert_eq!(report["items"].as_array().unwrap().len(), 0);
    assert!(!root.exists());
}

#[test]
fn configured_storage_is_used_for_move_list_and_restore() {
    let layout = TestLayout::new();
    let root = layout.home.join("agent-trash");
    let source = layout.work.join("report.csv");
    fs::write(&source, "figures").unwrap();

    layout
        .command_with_root(&root)
        .arg("report.csv")
        .assert()
        .success();
    assert!(!source.exists());
    assert!(!layout.home.join("safe-trash").exists());

    let output = layout
        .command_with_root(&root)
        .args(["list", "--json"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let item = &report["items"][0];
    assert_eq!(report["storage_status"], "available");
    assert_eq!(item["status"], "ready");
    assert_eq!(item["display_name"], "report.csv");
    let id = item["id"].as_str().unwrap();

    layout
        .command_with_root(&root)
        .args(["restore", id])
        .assert()
        .success()
        .stdout(predicate::str::contains("restored item"));
    assert_eq!(fs::read_to_string(source).unwrap(), "figures");
    assert_eq!(fs::read_dir(root.join("items")).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn invalid_configured_storage_leaves_sources_untouched() {
    let empty = TestLayout::new();
    fs::write(empty.work.join("source.txt"), "important").unwrap();
    empty
        .command()
        .env("SAFE_TRASH_DIR", "")
        .arg("source.txt")
        .assert()
        .failure()
        .stderr(predicate::str::contains("must not be empty"));
    assert!(empty.work.join("source.txt").exists());

    let relative = TestLayout::new();
    fs::write(relative.work.join("source.txt"), "important").unwrap();
    relative
        .command()
        .env("SAFE_TRASH_DIR", "relative-trash")
        .arg("source.txt")
        .assert()
        .failure()
        .stderr(predicate::str::contains("absolute path"));
    assert!(relative.work.join("source.txt").exists());

    let file = TestLayout::new();
    let file_root = file.home.join("not-a-folder");
    fs::write(&file_root, "file").unwrap();
    fs::write(file.work.join("source.txt"), "important").unwrap();
    file.command_with_root(&file_root)
        .arg("source.txt")
        .assert()
        .failure()
        .stderr(predicate::str::contains("not a directory"));
    assert!(file.work.join("source.txt").exists());

    let public = TestLayout::new();
    let public_root = public.home.join("public-trash");
    fs::create_dir(&public_root).unwrap();
    fs::set_permissions(&public_root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(public.work.join("source.txt"), "important").unwrap();
    public
        .command_with_root(&public_root)
        .arg("source.txt")
        .assert()
        .failure()
        .stderr(predicate::str::contains("permissions 700"));
    assert!(public.work.join("source.txt").exists());

    let linked = TestLayout::new();
    let target = linked.home.join("target");
    private_dir(&target);
    let linked_root = linked.home.join("linked-trash");
    symlink(&target, &linked_root).unwrap();
    fs::write(linked.work.join("source.txt"), "important").unwrap();
    linked
        .command_with_root(&linked_root)
        .arg("source.txt")
        .assert()
        .failure()
        .stderr(predicate::str::contains("must not be a symbolic link"));
    assert!(linked.work.join("source.txt").exists());
}

#[test]
fn list_reports_newest_ready_items_first_in_table_and_json() {
    let layout = TestLayout::new();
    let expected_newer_path = fs::canonicalize(&layout.work).unwrap().join("newer.txt");
    fs::write(layout.work.join("older.txt"), "old").unwrap();
    fs::write(layout.work.join("newer.txt"), "new").unwrap();
    layout
        .command()
        .args(["older.txt", "newer.txt"])
        .assert()
        .success();

    for container in layout.containers() {
        let mut metadata = read_metadata(&container);
        metadata.trashed_at = if metadata.display_name == "older.txt" {
            "2026-01-01T00:00:00.000Z"
        } else {
            "2026-02-01T00:00:00.000Z"
        }
        .to_owned();
        write_metadata(&container, &metadata);
    }

    let output = layout.command().args(["list", "--json"]).output().unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["items"][0]["display_name"], "newer.txt");
    assert_eq!(report["items"][1]["display_name"], "older.txt");
    assert_eq!(report["items"][0]["type"], "file");
    assert_eq!(report["items"][0]["status"], "ready");
    assert_eq!(
        report["items"][0]["original_path"]["display"],
        expected_newer_path.to_string_lossy().as_ref()
    );

    layout.command().arg("list").assert().success().stdout(
        predicate::str::contains("TRASHED AT")
            .and(predicate::str::contains("ORIGINAL LOCATION"))
            .and(predicate::str::contains("newer.txt"))
            .and(predicate::str::contains("ready")),
    );
}

#[cfg(unix)]
#[test]
fn list_reports_unhealthy_entries_without_modifying_them_or_following_links() {
    let layout = TestLayout::new();
    let root = layout.home.join("agent-trash");
    fs::write(layout.work.join("seed.txt"), "seed").unwrap();
    layout
        .command_with_root(&root)
        .arg("seed.txt")
        .assert()
        .success();
    let ready_container = fs::read_dir(root.join("items"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let ready_metadata = read_metadata(&ready_container);

    let missing_metadata_id = Uuid::new_v4();
    let missing_metadata = root.join("items").join(missing_metadata_id.to_string());
    private_dir(&missing_metadata);
    fs::write(missing_metadata.join("payload"), "orphan").unwrap();

    let missing_payload_id = Uuid::new_v4();
    let missing_payload = root.join("items").join(missing_payload_id.to_string());
    private_dir(&missing_payload);
    let mut metadata = ready_metadata.clone();
    metadata.id = missing_payload_id;
    write_metadata(&missing_payload, &metadata);

    let malformed_id = Uuid::new_v4();
    let malformed = root.join("items").join(malformed_id.to_string());
    private_dir(&malformed);
    fs::write(malformed.join("metadata.json"), "{not json").unwrap();
    fs::write(malformed.join("payload"), "payload").unwrap();

    let mismatched_id = Uuid::new_v4();
    let mismatched = root.join("items").join(mismatched_id.to_string());
    private_dir(&mismatched);
    write_metadata(&mismatched, &ready_metadata);
    fs::write(mismatched.join("payload"), "payload").unwrap();

    let unsupported_id = Uuid::new_v4();
    let unsupported = root.join("items").join(unsupported_id.to_string());
    private_dir(&unsupported);
    let mut unsupported_metadata = ready_metadata.clone();
    unsupported_metadata.id = unsupported_id;
    unsupported_metadata.format_version = 99;
    write_metadata(&unsupported, &unsupported_metadata);
    fs::write(unsupported.join("payload"), "payload").unwrap();

    let linked_id = Uuid::new_v4();
    let outside = layout.home.join("outside");
    private_dir(&outside);
    fs::write(outside.join("do-not-read.txt"), "untouched").unwrap();
    symlink(&outside, root.join("items").join(linked_id.to_string())).unwrap();

    let output = layout
        .command_with_root(&root)
        .args(["list", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = report["items"].as_array().unwrap();
    let status = |id: Uuid| {
        items
            .iter()
            .find(|item| item["id"] == id.to_string())
            .unwrap()["status"]
            .as_str()
            .unwrap()
    };
    assert_eq!(status(missing_metadata_id), "incomplete");
    assert_eq!(status(missing_payload_id), "incomplete");
    assert_eq!(status(malformed_id), "invalid");
    assert_eq!(status(mismatched_id), "invalid");
    assert_eq!(status(unsupported_id), "invalid");
    assert_eq!(status(linked_id), "invalid");

    assert_eq!(
        fs::read_to_string(missing_metadata.join("payload")).unwrap(),
        "orphan"
    );
    assert!(missing_payload.join("metadata.json").exists());
    assert_eq!(
        fs::read_to_string(outside.join("do-not-read.txt")).unwrap(),
        "untouched"
    );
}

#[cfg(unix)]
#[test]
fn restore_returns_files_directories_and_symbolic_links_to_exact_paths() {
    let layout = TestLayout::new();
    let file = layout.work.join("note.txt");
    let directory = layout.work.join("folder");
    let target = layout.work.join("target.txt");
    let link = layout.work.join("shortcut");
    fs::write(&file, "note").unwrap();
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("child.txt"), "child").unwrap();
    fs::write(&target, "target").unwrap();
    symlink(&target, &link).unwrap();
    layout
        .command()
        .args(["note.txt", "folder", "shortcut"])
        .assert()
        .success();

    let records = layout
        .containers()
        .into_iter()
        .map(|container| (read_metadata(&container).id, container))
        .collect::<Vec<_>>();
    for (id, _) in &records {
        layout
            .command()
            .args(["restore", &id.to_string()])
            .assert()
            .success();
    }

    assert_eq!(fs::read_to_string(file).unwrap(), "note");
    assert_eq!(
        fs::read_to_string(directory.join("child.txt")).unwrap(),
        "child"
    );
    assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(target).unwrap(), "target");
    assert_eq!(layout.containers().len(), 0);
}

#[test]
fn restore_refuses_occupied_destination_and_keeps_recovery_item() {
    let layout = TestLayout::new();
    let source = layout.work.join("note.txt");
    fs::write(&source, "stored version").unwrap();
    layout.command().arg("note.txt").assert().success();
    let container = layout.containers().pop().unwrap();
    let id = read_metadata(&container).id;
    fs::write(&source, "new version").unwrap();

    layout
        .command()
        .args(["restore", &id.to_string()])
        .assert()
        .failure()
        .stderr(predicate::str::contains("already exists"));

    assert_eq!(fs::read_to_string(source).unwrap(), "new version");
    assert_eq!(
        fs::read_to_string(container.join("payload")).unwrap(),
        "stored version"
    );
    assert!(container.join("metadata.json").exists());
}

#[test]
fn restore_refuses_a_missing_original_parent_and_keeps_recovery_item() {
    let layout = TestLayout::new();
    let parent = layout.work.join("original-parent");
    fs::create_dir(&parent).unwrap();
    fs::write(parent.join("note.txt"), "stored version").unwrap();
    layout
        .command()
        .arg("original-parent/note.txt")
        .assert()
        .success();
    fs::remove_dir(&parent).unwrap();
    let container = layout.containers().pop().unwrap();
    let id = read_metadata(&container).id;

    layout
        .command()
        .args(["restore", &id.to_string()])
        .assert()
        .failure()
        .stderr(predicate::str::contains("parent folder"));

    assert_eq!(
        fs::read_to_string(container.join("payload")).unwrap(),
        "stored version"
    );
    assert!(container.join("metadata.json").exists());
}

#[test]
fn successful_restore_reports_cleanup_failure_without_losing_the_payload() {
    let layout = TestLayout::new();
    let source = layout.work.join("note.txt");
    fs::write(&source, "stored version").unwrap();
    layout.command().arg("note.txt").assert().success();
    let container = layout.containers().pop().unwrap();
    let id = read_metadata(&container).id;
    fs::write(container.join("unexpected-file"), "leave me alone").unwrap();

    layout
        .command()
        .args(["restore", &id.to_string()])
        .assert()
        .failure()
        .stdout(predicate::str::contains("restored item"))
        .stderr(predicate::str::contains(
            "restoration succeeded, but cleanup is required",
        ));

    assert_eq!(fs::read_to_string(source).unwrap(), "stored version");
    assert!(!container.join("metadata.json").exists());
    assert_eq!(
        fs::read_to_string(container.join("unexpected-file")).unwrap(),
        "leave me alone"
    );
}

#[test]
fn restore_rejects_unknown_and_unhealthy_ids() {
    let layout = TestLayout::new();
    let unknown = Uuid::new_v4();
    layout
        .command()
        .args(["restore", &unknown.to_string()])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no stored item has ID"));
    assert!(!layout.home.join("safe-trash").exists());

    layout
        .command()
        .args(["restore", "not-an-id"])
        .assert()
        .failure()
        .code(2);
}
