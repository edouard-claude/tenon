#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tenon_protocol::workflow::{Condition, Edge, Node, NodeKind, Workflow};

#[cfg(target_arch = "wasm32")]
mod atelier;
#[cfg(target_arch = "wasm32")]
mod browser;
#[cfg(target_arch = "wasm32")]
mod live;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Layout {
    pub workflow_revision: String,
    pub positions: BTreeMap<String, Position>,
}

pub enum Edit {
    Add {
        id: String,
        kind: NodeKind,
        target: String,
    },
    Remove(String),
    Connect {
        from: String,
        to: String,
        on: Condition,
    },
    Disconnect {
        from: String,
        to: String,
        on: Condition,
    },
}
pub fn parse(source: &str) -> Result<Workflow, String> {
    let raw = tenon_protocol::json::parse_strict(source.as_bytes()).map_err(|e| e.to_string())?;
    serde_json::from_value(raw).map_err(|e| e.to_string())
}
/// Work on a fresh copy so rejected edits never alter the editor's source.
pub fn edited(source: &str, edit: Edit) -> Result<String, String> {
    let mut wf = parse(source)?;
    match edit {
        Edit::Add { id, kind, target } => {
            if target.trim().is_empty() || target.chars().count() > 512 {
                return Err("Enter a target containing 1 to 512 characters.".into());
            }
            wf.nodes.push(Node {
                id,
                kind,
                target,
                inputs: BTreeMap::new(),
                join: Default::default(),
                retries: 0,
                timeout_seconds: None,
            });
        }
        Edit::Remove(id) => {
            if !wf.nodes.iter().any(|n| n.id == id) {
                return Err("Select an existing node.".into());
            }
            if wf.nodes.len() == 1 {
                return Err("A workflow must contain at least one node.".into());
            }
            wf.nodes.retain(|n| n.id != id);
            wf.edges.retain(|e| e.from != id && e.to != id);
        }
        Edit::Connect { from, to, on } => wf.edges.push(Edge { from, to, on }),
        Edit::Disconnect { from, to, on } => {
            let count = wf.edges.len();
            wf.edges
                .retain(|e| !(e.from == from && e.to == to && e.on == on));
            if count == wf.edges.len() {
                return Err("That connection does not exist.".into());
            }
        }
    }
    tenon_kernel::workflow::order(&wf).map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&wf).map_err(|e| e.to_string())
}
pub fn coordinate(raw: &str) -> Result<i32, String> {
    raw.parse::<i32>()
        .ok()
        .filter(|v| (-100_000..=100_000).contains(v))
        .ok_or_else(|| "Enter an integer position between -100000 and 100000.".into())
}
pub fn position(layout: &Layout, id: &str, index: usize) -> Position {
    layout.positions.get(id).copied().unwrap_or(Position {
        x: 30 + (index % 3) as i32 * 220,
        y: 30 + (index / 3) as i32 * 110,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const WF: &str = include_str!("../../../specification/examples/workflow.json");
    #[test]
    fn graph_edits_preserve_bindings_limits_and_edge_conditions() {
        let old = parse(WF).unwrap();
        let added = edited(
            WF,
            Edit::Add {
                id: "post".into(),
                kind: NodeKind::Gate,
                target: "Next?".into(),
            },
        )
        .unwrap();
        let linked = edited(
            &added,
            Edit::Connect {
                from: "summary".into(),
                to: "post".into(),
                on: Condition::Failure,
            },
        )
        .unwrap();
        assert!(
            edited(
                &linked,
                Edit::Connect {
                    from: "post".into(),
                    to: "review".into(),
                    on: Condition::Always
                }
            )
            .is_err()
        );
        assert!(edited(&linked, Edit::Remove("review".into())).is_err());
        let removed = edited(&linked, Edit::Remove("post".into())).unwrap();
        assert_eq!(
            serde_json::to_value(parse(&removed).unwrap()).unwrap(),
            serde_json::to_value(old).unwrap()
        );
    }
}
