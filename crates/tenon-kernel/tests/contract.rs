use serde_json::json;
use tenon_kernel::contract::{Candidate, ContractError, Evaluation, evaluate, validate};
use tenon_protocol::{contract::Contract, record::VerificationResult};

fn contract() -> Contract {
    serde_json::from_str(include_str!(
        "../../../specification/examples/execution-contract.json"
    ))
    .unwrap()
}

#[test]
fn rejects_duplicate_and_optional_only_contracts() {
    let mut definition = contract();
    definition.criteria.push(contract().criteria.remove(0));
    assert!(matches!(
        validate(&definition),
        Err(ContractError::Criterion(_))
    ));
    definition.criteria.pop();
    definition.criteria[0].mandatory = false;
    assert_eq!(validate(&definition), Err(ContractError::NoMandatory));
}

#[test]
fn only_current_valid_evidence_satisfies_the_contract() {
    let definition = contract();
    let digest = "0".repeat(64);
    let candidate = |ordinal| Candidate {
        contract_revision: &digest,
        digest: &digest,
        correction_ordinal: ordinal,
    };
    let mut report: VerificationResult=serde_json::from_value(json!({
        "contract_revision":digest,"candidate_ref":digest,"verifier_revision":definition.verifier_revision,
        "correction_ordinal":"0","criteria":[{"criterion_id":"expected_output","status":"pass","evidence_refs":[digest]}]
    })).unwrap();
    assert_eq!(
        evaluate(&definition, candidate(0), &report, |_, _| true).unwrap(),
        Evaluation::Accepted
    );
    assert!(matches!(
        evaluate(&definition, candidate(0), &report, |_, _| false).unwrap(),
        Evaluation::Correct {
            next_ordinal: 1,
            ..
        }
    ));
    report.candidate_ref = "1".repeat(64);
    assert_eq!(
        evaluate(&definition, candidate(0), &report, |_, _| true).unwrap(),
        Evaluation::Stale
    );
    report.candidate_ref = digest.clone();
    report.correction_ordinal = "1".to_owned().try_into().unwrap();
    report.criteria.clear();
    assert!(matches!(
        evaluate(&definition, candidate(1), &report, |_, _| true).unwrap(),
        Evaluation::Exhausted { .. }
    ));
}
