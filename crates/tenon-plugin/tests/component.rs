use serde_json::{Value, json};
use std::{collections::BTreeSet, time::Instant};
use tenon_plugin::{Denied, Error, Gate, Limits, Plugin};

const MANIFEST: &[u8] = include_bytes!("../../../examples/plugins/echo/manifest.json");
const COMPONENT: &[u8] = include_bytes!("../../../examples/plugins/echo/component.wasm");
struct NoAccess;
impl Gate for NoAccess {
    fn invoke(&mut self, _: &str, _: Value, _: Instant) -> Result<Value, Denied> {
        Err(Denied)
    }
}
fn ceiling() -> Limits {
    Limits {
        fuel: 500000,
        memory_bytes: 4 << 20,
        timeout_ms: 1000,
        max_output_bytes: 8192,
    }
}

#[test]
fn real_component_activation_revocation_and_output_schema() {
    let mut plugin = Plugin::stage(MANIFEST, COMPONENT, ceiling()).unwrap();
    let input = json!({"answer":42});
    let caps = BTreeSet::new();
    assert!(matches!(
        plugin.invoke("echo", &input, &caps, Box::new(NoAccess)),
        Err(Error::Disabled)
    ));
    plugin.activate();
    assert_eq!(
        plugin
            .invoke("echo", &input, &caps, Box::new(NoAccess))
            .unwrap(),
        input
    );
    assert!(matches!(
        plugin.invoke("echo", &Value::Null, &caps, Box::new(NoAccess)),
        Err(Error::Payload)
    ));
    plugin.revocation().disable();
    assert!(matches!(
        plugin.invoke("echo", &input, &caps, Box::new(NoAccess)),
        Err(Error::Disabled)
    ));
}

#[test]
fn bounds_and_corrupt_component_are_rejected() {
    assert!(matches!(
        Plugin::stage(MANIFEST, b"invalid", ceiling()),
        Err(Error::Digest)
    ));
    let mut manifest: Value = serde_json::from_slice(MANIFEST).unwrap();
    let caps = BTreeSet::new();
    for (field, limit) in [("fuel", 1), ("memory_bytes", 1024), ("max_output_bytes", 1)] {
        let mut limited = manifest.clone();
        limited["limits"][field] = json!(limit);
        let mut plugin =
            Plugin::stage(&serde_json::to_vec(&limited).unwrap(), COMPONENT, ceiling()).unwrap();
        plugin.activate();
        assert!(
            plugin
                .invoke("echo", &json!({"large":true}), &caps, Box::new(NoAccess))
                .is_err()
        );
    }
    manifest["operations"][0]["output_schema"] = json!({"type":"string"});
    let mut plugin = Plugin::stage(
        &serde_json::to_vec(&manifest).unwrap(),
        COMPONENT,
        ceiling(),
    )
    .unwrap();
    plugin.activate();
    assert!(matches!(
        plugin.invoke("echo", &json!({}), &caps, Box::new(NoAccess)),
        Err(Error::Payload)
    ));
}

#[test]
fn manifest_cannot_replace_host_quotas() {
    let limits = Limits {
        fuel: 1,
        ..ceiling()
    };
    assert!(matches!(
        Plugin::stage(MANIFEST, COMPONENT, limits),
        Err(Error::Limit)
    ));
}
