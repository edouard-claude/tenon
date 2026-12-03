use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub version: u32,
    pub id: String,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub max_parallel: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_revision: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub id: String,
    pub kind: NodeKind,
    pub target: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, Binding>,
    #[serde(default)]
    pub join: Join,
    #[serde(default)]
    pub retries: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Agent,
    Tool,
    Gate,
    Verify,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Join {
    #[default]
    All,
    Any,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Binding {
    Literal { literal: Value },
    Input { input_pointer: String },
    Output { node: String, pointer: String },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub on: Condition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    Success,
    Failure,
    Always,
}

impl Binding {
    pub fn resolve<'a>(
        &'a self,
        inputs: &'a Value,
        outputs: &'a BTreeMap<String, Value>,
    ) -> Result<&'a Value, BindingMissing> {
        match self {
            Self::Literal { literal } => Ok(literal),
            Self::Input { input_pointer } => inputs.pointer(input_pointer).ok_or(BindingMissing),
            Self::Output { node, pointer } => outputs
                .get(node)
                .and_then(|output| output.pointer(pointer))
                .ok_or(BindingMissing),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct BindingMissing;

impl std::fmt::Display for BindingMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("binding_missing")
    }
}

impl std::error::Error for BindingMissing {}

#[cfg(test)]
mod tests {
    use super::{Binding, BindingMissing};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    #[test]
    fn input_pointer_distinguishes_null_absence_and_root() {
        let outputs = BTreeMap::new();
        let input = json!({"proposal": null});
        let binding = Binding::Input {
            input_pointer: "/proposal".into(),
        };
        assert_eq!(binding.resolve(&input, &outputs), Ok(&Value::Null));
        assert_eq!(binding.resolve(&json!({}), &outputs), Err(BindingMissing));
        let root = Binding::Input {
            input_pointer: String::new(),
        };
        assert_eq!(root.resolve(&input, &outputs), Ok(&input));
    }
}
