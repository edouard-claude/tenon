use serde_json::json;
use tenon_store::{Error, Store, mcp::Definition};
#[test]
fn descriptor_snapshot_is_atomic_revocable_and_survives_verified_restore() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let mut db = Store::open(&home).unwrap();
    let def = Definition::StreamableHttp {
        url: "http://127.0.0.1:8080/mcp".into(),
        secret_ref: Some("provider".into()),
    };
    let granted = db.mcp_register("local", &def, None).unwrap();
    let first =
        json!([{"name":"local.echo","revision":"a".repeat(64),"descriptor":{"name":"echo"}}]);
    let registered = db.mcp_publish(&granted, &first).unwrap();
    assert_eq!(db.mcp_catalog("local").unwrap()["tools"], first);
    assert_eq!(
        db.mcp_publish(&granted, &first).unwrap().catalog_ref,
        registered.catalog_ref
    );
    let snap = temp.path().join("backup");
    db.backup(&snap).unwrap();
    let second = json!([{"name":"local.echo","revision":"b".repeat(64),"descriptor":{"name":"echo","description":"new"}}]);
    let changed = db.mcp_publish(&granted, &second).unwrap();
    assert_ne!(changed.epoch, granted.epoch);
    assert_ne!(changed.catalog_ref, registered.catalog_ref);
    let reverted = db.mcp_publish(&changed, &first).unwrap();
    assert_ne!(reverted.epoch, changed.epoch);
    assert_ne!(reverted.catalog_ref, registered.catalog_ref);
    let revoked = db.mcp_revoke("local", &reverted.epoch).unwrap();
    assert!(db.mcp_catalog("local").is_err());
    assert!(matches!(
        db.mcp_publish(&granted, &first),
        Err(Error::Stale)
    ));
    assert!(matches!(
        db.mcp_register("local", &def, Some(&granted.epoch)),
        Err(Error::Stale)
    ));
    let new = db
        .mcp_register("local", &def, Some(&revoked.epoch))
        .unwrap();
    assert_ne!(new.epoch, granted.epoch);
    assert_eq!(new.revision, granted.revision);
    assert!(matches!(
        db.mcp_revoke("local", &granted.epoch),
        Err(Error::Stale)
    ));
    assert!(
        db.mcp_register(
            "bad",
            &Definition::StreamableHttp {
                url: "https://secret:token@peer.invalid/mcp".into(),
                secret_ref: None
            },
            None
        )
        .is_err()
    );
    let older = temp.path().join("pre-approval-backup");
    std::fs::copy(&snap, &older).unwrap();
    rusqlite::Connection::open(&older).unwrap().execute_batch(
        "DROP TABLE session_profiles; DROP TABLE mcp_approved_profiles; PRAGMA user_version=13;"
    ).unwrap();
    for (source, dest) in [(&snap, "restored"), (&older, "restored-v13")] {
        let copy = temp.path().join(dest);
        Store::restore(source, &copy).unwrap();
        let mut restored = Store::open(&copy).unwrap();
        let history = restored
            .read_artifact(registered.catalog_ref.as_deref().unwrap())
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&history).unwrap()["tools"],
            first
        );
        let info = restored.mcp_connection("local").unwrap().info;
        assert!(!info.enabled);
        assert_ne!(info.epoch, registered.epoch);
        assert!(info.catalog_ref.is_none());
        assert!(matches!(restored.mcp_catalog("local"), Err(Error::Stale)));
        assert!(matches!(
            restored.mcp_publish(&registered, &first),
            Err(Error::Stale)
        ));
        assert!(matches!(
            restored.mcp_reactivate("local", &info.epoch),
            Err(Error::Stale)
        ));
        let granted = restored
            .mcp_register("local", &def, Some(&info.epoch))
            .unwrap();
        assert!(restored.mcp_catalog("local").is_err());
        let rediscovered = restored.mcp_publish(&granted, &first).unwrap();
        assert_ne!(rediscovered.catalog_ref, registered.catalog_ref);
        assert_eq!(restored.mcp_catalog("local").unwrap()["tools"], first);
    }
}
