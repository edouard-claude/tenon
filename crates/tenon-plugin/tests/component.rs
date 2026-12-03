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

fn add_section(bytes: &mut Vec<u8>, section: &impl wasm_encoder::ComponentSection) {
    bytes.push(section.id());
    section.encode(bytes);
}

fn manifest_for(component: &[u8], limits: Limits) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all())
        .validate_all(component)
        .unwrap();
    let mut manifest: Value = serde_json::from_slice(MANIFEST).unwrap();
    manifest["sha256"] = json!(format!("{:x}", Sha256::digest(component)));
    manifest["limits"] = json!(limits);
    serde_json::to_vec(&manifest).unwrap()
}

#[test]
fn valid_component_requiring_an_unconfigured_host_interface_is_denied_at_staging() {
    use wasm_encoder::{ComponentImportSection, ComponentTypeRef};
    let mut bytes = COMPONENT.to_vec();
    let mut imports = ComponentImportSection::new();
    // Type zero in the pinned echo component is its imported types interface.
    imports.import("fixture:ambient/files@1.0.0", ComponentTypeRef::Instance(0));
    add_section(&mut bytes, &imports);
    let manifest = manifest_for(&bytes, ceiling());
    assert!(matches!(
        Plugin::stage(&manifest, &bytes, ceiling()),
        Err(Error::Component)
    ));
}

#[test]
fn wall_deadline_interrupts_guest_initialization_independently_of_fuel() {
    use wasm_encoder::{
        BlockType, CodeSection, Function, FunctionSection, InstanceSection, Instruction, Module,
        ModuleArg, ModuleSection, StartSection, TypeSection,
    };
    let mut types = TypeSection::new();
    types.ty().function([], []);
    let mut functions = FunctionSection::new();
    functions.function(0);
    let mut spin = Function::new([]);
    for op in [
        Instruction::Loop(BlockType::Empty),
        Instruction::Br(0),
        Instruction::End,
        Instruction::End,
    ] {
        spin.instruction(&op);
    }
    let mut code = CodeSection::new();
    code.function(&spin);
    let mut module = Module::new();
    module
        .section(&types)
        .section(&functions)
        .section(&StartSection { function_index: 0 })
        .section(&code);
    let mut bytes = COMPONENT.to_vec();
    add_section(&mut bytes, &ModuleSection(&module));
    // The original echo core module occupies index zero.
    let mut instances = InstanceSection::new();
    instances.instantiate(1, std::iter::empty::<(&str, ModuleArg)>());
    add_section(&mut bytes, &instances);
    let limits = Limits {
        fuel: 2_147_483_647,
        timeout_ms: 20,
        ..ceiling()
    };
    let mut plugin = Plugin::stage(&manifest_for(&bytes, limits), &bytes, limits).unwrap();
    plugin.activate();
    let start = Instant::now();
    assert!(matches!(
        plugin.invoke("echo", &json!({}), &BTreeSet::new(), Box::new(NoAccess)),
        Err(Error::Timeout)
    ));
    assert!(start.elapsed() < std::time::Duration::from_secs(3));
}
