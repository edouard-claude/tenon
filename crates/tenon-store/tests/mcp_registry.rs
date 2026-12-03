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
    let copy = temp.path().join("restored");
    Store::restore(&snap, &copy).unwrap();
    assert_eq!(
        Store::open(&copy).unwrap().mcp_catalog("local").unwrap()["tools"],
        first
    );
}
