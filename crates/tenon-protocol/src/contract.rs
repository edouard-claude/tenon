use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Contract {
    pub version: u32,
    pub verifier: String,
    pub verifier_revision: String,
    pub criteria: Vec<Criterion>,
    pub max_corrections: u8,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Criterion {
    pub id: String,
    pub description: String,
    pub mandatory: bool,
    pub evidence_schema: String,
}
