//! Published deterministic predicates over content-addressed JSON candidates.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use tenon_kernel::contract;
use tenon_protocol::{contract::Contract, json as wire, record::VerificationResult};
use tenon_store::Store;
use thiserror::Error;
const VERIFIER: &str = "json_pointer_equals";
const EVIDENCE_SCHEMA: &str = "tenon.pointer-equality-evidence.v1";
const MAX: usize = 64 << 10;
#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid deterministic verifier rules, contract pin or evidence schema")]
    Definition,
    #[error(transparent)]
    Store(#[from] tenon_store::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Contract(#[from] contract::ContractError),
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    version: u32,
    verifier: String,
    criteria: BTreeMap<String, Rule>,
}
#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Rule {
    Equals { pointer: String, equals: Value },
    Schema { pointer: String, schema: Value },
}
impl Rule {
    fn pointer(&self) -> &str {
        match self {
            Self::Equals { pointer, .. } | Self::Schema { pointer, .. } => pointer,
        }
    }
    fn predicate(&self) -> &Value {
        match self {
            Self::Equals { equals, .. } => equals,
            Self::Schema { schema, .. } => schema,
        }
    }
    fn accepts(&self, value: &Value) -> Result<bool, Error> {
        match self {
            Self::Equals { equals, .. } => Ok(value == equals),
            Self::Schema { schema, .. } => Ok(jsonschema::validator_for(schema)
                .map_err(|_| Error::Definition)?
                .is_valid(value)),
        }
    }
}
// An offline structural subset bounds compilation and excludes external references and regexes.
fn structural(schema: &Value, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    let Some(map) = schema.as_object() else {
        return schema.is_boolean();
    };
    map.iter().all(|(key, value)| match key.as_str() {
        "type" | "required" | "const" | "enum" | "minimum" | "maximum" | "minLength"
        | "maxLength" | "minItems" | "maxItems" => true,
        "additionalProperties" => value.is_boolean(),
        "properties" => value.as_object().is_some_and(|props| {
            props.len() <= 64 && props.values().all(|v| structural(v, depth + 1))
        }),
        "items" => structural(value, depth + 1),
        _ => false,
    })
}
fn evidence_schema(verifier: &str) -> Option<&'static str> {
    match verifier {
        VERIFIER => Some(EVIDENCE_SCHEMA),
        "json_schema" => Some("tenon.json-schema-evidence.v1"),
        _ => None,
    }
}
pub(crate) struct Registered {
    pub contract: Contract,
    rules: Rules,
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn decode(bytes: &[u8]) -> Result<Value, Error> {
    if bytes.len() > MAX {
        return Err(Error::Definition);
    }
    Ok(wire::parse_strict(bytes)?)
}
fn rules(bytes: &[u8]) -> Result<Rules, Error> {
    let rules: Rules = serde_json::from_value(decode(bytes)?)?;
    if rules.version != 1
        || evidence_schema(&rules.verifier).is_none()
        || rules.criteria.is_empty()
        || rules.criteria.len() > 64
        || rules.criteria.values().any(|r| {
            !match r {
                Rule::Equals { .. } => rules.verifier == VERIFIER,
                Rule::Schema { schema, .. } => {
                    rules.verifier == "json_schema"
                        && structural(schema, 0)
                        && jsonschema::meta::is_valid(schema)
                }
            } || r.pointer().len() > 512
                || !(r.pointer().is_empty() || r.pointer().starts_with('/'))
                || r.pointer().as_bytes().iter().enumerate().any(|(i, b)| {
                    *b == b'~' && !matches!(r.pointer().as_bytes().get(i + 1), Some(b'0' | b'1'))
                })
        })
    {
        return Err(Error::Definition);
    }
    Ok(rules)
}
pub fn verifier_revision(bytes: &[u8]) -> Result<String, Error> {
    Ok(hash(&wire::canonical(&serde_json::to_value(rules(
        bytes,
    )?)?)?))
}
fn check(bytes: &[u8], predicates: &[u8]) -> Result<Registered, Error> {
    let contract: Contract = serde_json::from_value(decode(bytes)?)?;
    contract::validate(&contract)?;
    let rules = rules(predicates)?;
    if contract.verifier != rules.verifier
        || contract.verifier_revision != verifier_revision(predicates)?
        || contract.criteria.len() != rules.criteria.len()
        || contract.criteria.iter().any(|c| {
            Some(c.evidence_schema.as_str()) != evidence_schema(&rules.verifier)
                || !rules.criteria.contains_key(&c.id)
        })
    {
        return Err(Error::Definition);
    }
    Ok(Registered { contract, rules })
}
pub fn publish(store: &mut Store, definition: &[u8], predicates: &[u8]) -> Result<Value, Error> {
    let checked = check(definition, predicates)?;
    let rule = store.put_artifact(
        "application/json",
        &wire::canonical(&serde_json::to_value(checked.rules)?)?,
    )?;
    let envelope = store.put_artifact(
        "application/json",
        &wire::canonical(&serde_json::to_value(checked.contract)?)?,
    )?;
    Ok(json!({"contract_revision":envelope.digest,"verifier_revision":rule.digest}))
}
/// Validate a named contract against an installed immutable verifier, then materialize its CAS revision.
pub fn publish_with_registered_rules(
    store: &mut Store,
    definition: &[u8],
) -> Result<String, Error> {
    let contract: Contract = serde_json::from_value(decode(definition)?)?;
    let predicates = store
        .read_artifact_with_limit(&contract.verifier_revision, MAX as u32)?
        .ok_or(Error::Definition)?;
    let checked = check(definition, &predicates)?;
    Ok(store
        .put_artifact(
            "application/json",
            &wire::canonical(&serde_json::to_value(checked.contract)?)?,
        )?
        .digest)
}
pub(crate) fn load(store: &Store, revision: &str) -> Result<Registered, Error> {
    let bytes = store.read_artifact(revision)?;
    let c: Contract = serde_json::from_value(decode(&bytes)?)?;
    check(&bytes, &store.read_artifact(&c.verifier_revision)?)
}
pub(crate) struct Report {
    pub data: Value,
    pub evaluation: contract::Evaluation,
    pub evidence: Vec<String>,
}

pub(crate) fn evaluate(
    store: &mut Store,
    registered: &Registered,
    contract_ref: &str,
    candidate_ref: &str,
    cycle: u8,
) -> Result<Report, Error> {
    let candidate = decode(&store.read_artifact(candidate_ref)?)?;
    let c = &registered.contract;
    let mut results = Vec::new();
    let mut verified = BTreeSet::new();
    let mut evidence = Vec::new();
    for criterion in &c.criteria {
        let rule = registered
            .rules
            .criteria
            .get(&criterion.id)
            .ok_or(Error::Definition)?;
        let selected = candidate.pointer(rule.pointer());
        let status = match selected {
            Some(value) if rule.accepts(value)? => "pass",
            Some(_) => "fail",
            None => "inconclusive",
        };
        let record = json!({"version":1,"schema":criterion.evidence_schema,"criterion":criterion.id,"contract_revision":contract_ref,
            "verifier_revision":c.verifier_revision,"candidate_ref":candidate_ref,"correction_ordinal":cycle,"pointer":rule.pointer(),
            "actual_sha256":selected.map(wire::canonical).transpose()?.as_deref().map(hash),
            "expected_sha256":hash(&wire::canonical(rule.predicate())?),"status":status});
        let bytes = wire::canonical(&record)?;
        let digest = store.put_artifact("application/json", &bytes)?.digest;
        if store.read_artifact(&digest)? == bytes {
            verified.insert((criterion.id.clone(), digest.clone()));
        }
        results.push(json!({"criterion_id":criterion.id,"status":status,"evidence_refs":[digest]}));
        evidence.push(digest);
    }
    let data = json!({"contract_revision":contract_ref,"verifier_revision":c.verifier_revision,
        "candidate_ref":candidate_ref,"correction_ordinal":cycle.to_string(),"criteria":results});
    let typed: VerificationResult = serde_json::from_value(data.clone())?;
    let evaluation = contract::evaluate(
        c,
        contract::Candidate {
            contract_revision: contract_ref,
            digest: candidate_ref,
            correction_ordinal: cycle,
        },
        &typed,
        |criterion, digest| verified.contains(&(criterion.id.clone(), digest.to_owned())),
    )?;
    Ok(Report {
        data,
        evaluation,
        evidence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shipped_schema_validates_candidates_offline_and_excludes_external_refs() {
        let rules = include_bytes!("../../../examples/contracts/output.rules.json");
        let contract = include_bytes!("../../../examples/contracts/output.contract.json");
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let published = publish(&mut store, contract, rules).unwrap();
        let revision = published["contract_revision"].as_str().unwrap();
        let checked = load(&store, revision).unwrap();
        for (candidate, accepted) in [
            (json!({"answer":"yes"}), true),
            (json!({"answer":2}), false),
            (json!({}), false),
        ] {
            let digest = store
                .put_artifact("application/json", &wire::canonical(&candidate).unwrap())
                .unwrap()
                .digest;
            let report = evaluate(&mut store, &checked, revision, &digest, 0).unwrap();
            assert_eq!(
                report.evaluation == contract::Evaluation::Accepted,
                accepted
            );
        }
        let forbidden = json!({"version":1,"verifier":"json_schema","criteria":{"x":{"pointer":"","schema":{"properties":{"x":{"$ref":"https://invalid.example/schema"}}}}}});
        assert!(verifier_revision(&wire::canonical(&forbidden).unwrap()).is_err());
    }
}
