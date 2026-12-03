//! Contract publication and evaluation against an immutable candidate.
use std::collections::{BTreeMap, BTreeSet};
use tenon_protocol::{
    contract::{Contract, Criterion},
    record::{Verdict, VerificationResult},
};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ContractError {
    #[error("unsupported version, verifier, revision or correction limit")]
    Definition,
    #[error("invalid or duplicate criterion {0}")]
    Criterion(String),
    #[error("at least one mandatory criterion is required")]
    NoMandatory,
}

pub fn validate(contract: &Contract) -> Result<(), ContractError> {
    if contract.version != 1
        || contract.max_corrections > 10
        || !valid_id(&contract.verifier)
        || !valid_digest(&contract.verifier_revision)
    {
        return Err(ContractError::Definition);
    }
    let mut ids = BTreeSet::new();
    for criterion in &contract.criteria {
        if !valid_id(&criterion.id)
            || !(1..=512).contains(&criterion.description.chars().count())
            || !(1..=512).contains(&criterion.evidence_schema.chars().count())
            || !ids.insert(&criterion.id)
        {
            return Err(ContractError::Criterion(criterion.id.clone()));
        }
    }
    if !contract
        .criteria
        .iter()
        .any(|criterion| criterion.mandatory)
    {
        return Err(ContractError::NoMandatory);
    }
    Ok(())
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn valid_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 64
        && bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Evaluation {
    Accepted,
    /// A report from another candidate, verifier or correction cycle cannot advance this one.
    Stale,
    Correct {
        next_ordinal: u8,
        criteria: Vec<String>,
    },
    Exhausted {
        criteria: Vec<String>,
    },
}

pub struct Candidate<'a> {
    pub contract_revision: &'a str,
    pub digest: &'a str,
    pub correction_ordinal: u8,
}

/// The caller resolves read-only evidence under the pinned schema and candidate.
/// A correction is a request for work; the coordinator still checks authority and budgets.
pub fn evaluate(
    contract: &Contract,
    candidate: Candidate<'_>,
    report: &VerificationResult,
    evidence_valid: impl Fn(&Criterion, &str) -> bool,
) -> Result<Evaluation, ContractError> {
    validate(contract)?;
    if !valid_digest(candidate.digest)
        || !valid_digest(candidate.contract_revision)
        || candidate.correction_ordinal > contract.max_corrections
    {
        return Err(ContractError::Definition);
    }
    if report.candidate_ref != candidate.digest
        || report.contract_revision != candidate.contract_revision
        || report.verifier_revision != contract.verifier_revision
        || report.correction_ordinal.get() != u64::from(candidate.correction_ordinal)
    {
        return Ok(Evaluation::Stale);
    }
    let mut verdicts = BTreeMap::new();
    let allowed: BTreeSet<_> = contract
        .criteria
        .iter()
        .map(|criterion| &criterion.id)
        .collect();
    for result in &report.criteria {
        if !allowed.contains(&result.criterion_id)
            || verdicts.insert(&result.criterion_id, result).is_some()
        {
            return Err(ContractError::Criterion(result.criterion_id.clone()));
        }
    }
    let mut outstanding = Vec::new();
    for criterion in contract
        .criteria
        .iter()
        .filter(|criterion| criterion.mandatory)
    {
        let passed = verdicts.get(&criterion.id).is_some_and(|result| {
            matches!(result.status, Verdict::Pass)
                && !result.evidence_refs.is_empty()
                && result
                    .evidence_refs
                    .iter()
                    .all(|digest| valid_digest(digest) && evidence_valid(criterion, digest))
        });
        if !passed {
            outstanding.push(criterion.id.clone());
        }
    }
    if outstanding.is_empty() {
        return Ok(Evaluation::Accepted);
    }
    if candidate.correction_ordinal < contract.max_corrections {
        Ok(Evaluation::Correct {
            next_ordinal: candidate.correction_ordinal + 1,
            criteria: outstanding,
        })
    } else {
        Ok(Evaluation::Exhausted {
            criteria: outstanding,
        })
    }
}
