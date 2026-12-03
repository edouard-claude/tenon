use tenon_store::{
    Store,
    integrations::{Change, ProfileSelection, Registry},
    mcp::Definition,
    resources::ResourceError,
    runs::RunError,
};

#[test]
fn withdrawing_local_approval_or_restoring_a_backup_fences_remote_reactivation() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let mut db = Store::open(&home).unwrap();
    let name = "private";
    let def = Definition::Stdio {
        command: "/private/local-only".into(),
        args: vec![],
    };
    let initial = db.mcp_register(name, &def, None).unwrap();
    let selection = Change::McpProfile(ProfileSelection {
        revision: initial.revision.clone(),
        enabled: true,
    });
    let backup = dir.path().join("snapshot.sqlite");
    db.backup(&backup).unwrap();
    db.forget_mcp_profile(name, &initial.revision).unwrap();
    for mut db in [db, {
        let dest = dir.path().join("restored");
        Store::restore(&backup, &dest).unwrap();
        Store::open(&dest).unwrap()
    }] {
        let info = db.mcp_connection(name).unwrap().info;
        assert!(!info.enabled);
        assert_ne!(info.epoch, initial.epoch);
        assert!(db.mcp_reactivate(name, &info.epoch).is_err());
        let tag = db
            .integration_snapshot(Registry::Mcp, name)
            .unwrap()
            .revision;
        assert!(matches!(
            db.mutate_integration(
                name,
                &selection,
                Some(&tag),
                "fresh-key-after-changed-approval"
            ),
            Err(ResourceError::Run(RunError::Denied))
        ));
    }
}
