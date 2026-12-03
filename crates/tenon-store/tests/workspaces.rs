use std::{fs, os::unix::fs::symlink};
use tenon_store::Store;

#[test]
fn workspace_capability_detects_root_substitution_and_protects_runtime_state() {
    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().join("home");
    let root = temporary.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let mut store = Store::open(&home).unwrap();
    let owner = store.owner_id().unwrap();
    assert!(
        store
            .register_workspace(temporary.path(), "parent")
            .is_err()
    );
    let registered = store.register_workspace(&root, "workspace").unwrap();
    assert_eq!(
        registered.id,
        store.register_workspace(&root, "workspace").unwrap().id
    );
    let old = temporary.path().join("old");
    fs::rename(&root, &old).unwrap();
    symlink(&old, &root).unwrap();
    assert!(store.open_workspace_root(&registered.id).is_err());
    fs::remove_file(&root).unwrap();
    fs::create_dir(&root).unwrap();
    assert!(store.open_workspace_root(&registered.id).is_err());
    drop(store);
    assert_eq!(Store::open(&home).unwrap().owner_id().unwrap(), owner);
}
