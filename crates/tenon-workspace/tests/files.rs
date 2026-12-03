use std::{
    fs::{self, File},
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixListener,
    },
    path::Path,
    sync::{Arc, Barrier},
    thread,
};

use rustix::fs::{RenameFlags, renameat_with};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;
use tenon_effects::SealedEffect;
use tenon_workspace::{Outcome, Workspace, WorkspaceError};

const VECTOR: &[u8] = include_bytes!("../../../specification/examples/seal-input.json");
const ID: &str = "ws_01ARZ3NDEKTSV4RRFFQ69G5FAV";

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn root(path: &Path, limit: u32) -> Workspace {
    Workspace::from_directory(
        ID.parse().unwrap(),
        "0".repeat(64),
        File::open(path).unwrap(),
        limit,
    )
    .unwrap()
}
fn prepare(value: &Value) -> SealedEffect {
    SealedEffect::prepare_json(&serde_json::to_vec(value).unwrap(), 8_192).unwrap()
}
fn read(path: &str, limit: u32) -> SealedEffect {
    let mut value: Value = serde_json::from_slice(VECTOR).unwrap();
    value["operation"] = json!("workspace.read");
    value["capabilities"] = json!(["workspace_read"]);
    value["args"] = json!({"path":path,"max_bytes":limit});
    prepare(&value)
}
fn write(path: &str, bytes: &[u8], expected: Option<&str>) -> SealedEffect {
    let mut value: Value = serde_json::from_slice(VECTOR).unwrap();
    value["args"] = json!({"path":path,"content_ref":hash(bytes),"expected_digest":expected});
    prepare(&value)
}

#[test]
fn conditional_publish_checks_scoped_input_and_preserves_permissions() {
    let directory = tempdir().unwrap();
    let mut workspace = root(directory.path(), 32);
    let initial = write("note", b"initial", None);
    assert!(matches!(
        workspace.execute(&initial, Some(b"forged")),
        Err(WorkspaceError::Content)
    ));
    assert!(matches!(
        workspace.execute(&initial, Some(b"initial")).unwrap(),
        Outcome::Written {
            prior_digest: None,
            ..
        }
    ));
    assert!(matches!(
        workspace.execute(&initial, Some(b"initial")),
        Err(WorkspaceError::Conflict)
    ));
    let file = directory.path().join("note");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
    assert!(matches!(
        workspace.execute(&write("note", b"new", Some(&hash(b"stale"))), Some(b"new")),
        Err(WorkspaceError::Conflict)
    ));
    let mut wrong: Value = serde_json::from_slice(initial.canonical()).unwrap();
    wrong["workspace_revision"] = json!("1".repeat(64));
    assert!(matches!(
        workspace.execute(&prepare(&wrong), Some(b"initial")),
        Err(WorkspaceError::Denied)
    ));
    wrong = serde_json::from_slice(initial.canonical()).unwrap();
    wrong["capabilities"] = json!([]);
    assert!(matches!(
        workspace.execute(&prepare(&wrong), Some(b"initial")),
        Err(WorkspaceError::Denied)
    ));
    let previous = hash(b"initial");
    let Outcome::Written {
        prior_digest,
        digest,
    } = workspace
        .execute(&write("note", b"new", Some(&previous)), Some(b"new"))
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(prior_digest.as_deref(), Some(previous.as_str()));
    assert_eq!(digest, hash(b"new"));
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o640);
    let Outcome::Read { content, digest } = workspace.execute(&read("note", 3), None).unwrap()
    else {
        panic!()
    };
    assert_eq!(content, b"new");
    assert_eq!(digest, hash(b"new"));
    assert!(matches!(
        workspace.execute(&read("note", 2), None),
        Err(WorkspaceError::TooLarge)
    ));
    fs::write(&file, [0; 33]).unwrap();
    assert!(matches!(
        workspace.execute(&read("note", 64), None),
        Err(WorkspaceError::TooLarge)
    ));
    assert!(matches!(
        workspace.execute(&write("other", &[0; 33], None), Some(&[0; 33])),
        Err(WorkspaceError::TooLarge)
    ));
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn rejects_symlinks_hard_links_special_files_and_metadata() {
    let temp = tempdir().unwrap();
    let work = temp.path().join("work");
    fs::create_dir(&work).unwrap();
    let other = temp.path().join("other");
    fs::write(&other, b"private").unwrap();
    symlink(&other, work.join("link")).unwrap();
    fs::hard_link(&other, work.join("hard")).unwrap();
    symlink(temp.path(), work.join("redirect")).unwrap();
    let _socket = UnixListener::bind(work.join("sock")).unwrap();
    let metadata = work.join(".git");
    fs::create_dir(&metadata).unwrap();
    fs::write(metadata.join("config"), b"private").unwrap();
    let mut workspace = root(&work, 32);
    for path in [
        "link",
        "hard",
        "redirect/other",
        "sock",
        ".git/config",
        ".GIT/config",
        ".g\u{200c}it/config",
    ] {
        assert!(workspace.execute(&read(path, 32), None).is_err(), "{path}");
        assert!(
            workspace
                .execute(&write(path, b"new", Some(&hash(b"private"))), Some(b"new"))
                .is_err(),
            "{path}"
        );
    }
    assert_eq!(fs::read(&other).unwrap(), b"private");
    assert_eq!(fs::read(metadata.join("config")).unwrap(), b"private");
}

#[test]
fn root_path_replacement_cannot_redirect_a_pinned_handle() {
    let temp = tempdir().unwrap();
    let work = temp.path().join("work");
    let moved = temp.path().join("moved");
    let foreign = temp.path().join("foreign");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&foreign).unwrap();
    let mut workspace = root(&work, 32);
    fs::rename(&work, &moved).unwrap();
    symlink(&foreign, &work).unwrap();
    workspace
        .execute(&write("note", b"local", None), Some(b"local"))
        .unwrap();
    assert_eq!(fs::read(moved.join("note")).unwrap(), b"local");
    assert!(!foreign.join("note").exists());
}

#[test]
fn directory_link_swaps_never_expose_or_modify_external_files() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let temp = tempdir().unwrap();
    let work = temp.path().join("work");
    let real = work.join("slot");
    let external = temp.path().join("outside");
    fs::create_dir_all(&real).unwrap();
    fs::create_dir(&external).unwrap();
    fs::write(real.join("file"), b"inside").unwrap();
    fs::write(external.join("file"), b"private").unwrap();
    symlink(&external, work.join("swap")).unwrap();
    let mut workspace = root(&work, 32);
    let directory = File::open(&work).unwrap();
    let done = AtomicBool::new(false);
    let read = read("slot/file", 32);
    let write = write("slot/created", b"local", None);
    thread::scope(|s| {
        let thread = s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                renameat_with(
                    &directory,
                    "slot",
                    &directory,
                    "swap",
                    RenameFlags::EXCHANGE,
                )
                .unwrap();
            }
        });
        let mut disclosed = false;
        for _ in 0..256 {
            if let Ok(Outcome::Read { content, .. }) = workspace.execute(&read, None) {
                disclosed |= content != b"inside";
            }
            let _ = workspace.execute(&write, Some(b"local"));
        }
        done.store(true, Ordering::Relaxed);
        thread.join().unwrap();
        assert!(!disclosed);
    });
    assert_eq!(fs::read(external.join("file")).unwrap(), b"private");
    assert!(!external.join("created").exists());
}

#[test]
fn kernel_no_replace_gives_only_one_creator_the_name() {
    let temp = tempdir().unwrap();
    let gate = Arc::new(Barrier::new(2));
    let handles: Vec<_> = [b"a", b"b"]
        .into_iter()
        .map(|bytes| {
            let gate = gate.clone();
            let mut workspace = root(temp.path(), 16);
            let seal = write("result", bytes, None);
            thread::spawn(move || {
                gate.wait();
                workspace.execute(&seal, Some(bytes))
            })
        })
        .collect();
    let outcomes: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        outcomes
            .iter()
            .filter(|result| matches!(result, Err(WorkspaceError::Conflict)))
            .count(),
        1
    );
}

#[test]
fn custom_hooks_remain_protected_by_inode_after_directory_rename() {
    let temp = tempdir().unwrap();
    let hooks = temp.path().join("custom");
    fs::create_dir(&hooks).unwrap();
    fs::write(hooks.join("pre-commit"), b"existing hook").unwrap();
    let mut workspace = root(temp.path(), 32);
    workspace
        .protect_hook_directory(File::open(&hooks).unwrap())
        .unwrap();
    let replacement = temp.path().join("moved");
    fs::rename(hooks, &replacement).unwrap();
    assert!(matches!(
        workspace.execute(&read("moved/pre-commit", 32), None),
        Err(WorkspaceError::Path)
    ));
    assert!(matches!(
        workspace.execute(&write("moved/new", b"try", None), Some(b"try")),
        Err(WorkspaceError::Path)
    ));
    assert!(!replacement.join("new").exists());
}
