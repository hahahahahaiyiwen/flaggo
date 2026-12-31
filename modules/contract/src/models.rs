use crate::JsonValue as Value;
use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize};

fn optional_double<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    Option::<crate::JsonNumber>::deserialize(deserializer)
        .map(|value| value.and_then(|value| value.as_f64()))
}

fn serialize_optional_double<S: serde::Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if value.is_some_and(|value| !value.is_finite()) {
        return Err(serde::ser::Error::custom("non-finite typed JSON number"));
    }
    value.serialize(serializer)
}

fn present_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

fn non_empty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    if value.is_empty() {
        return Err(serde::de::Error::custom(
            "expression/condition must not be empty",
        ));
    }
    Ok(value)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuthorityScope {
    // .NET defaults missing constructor parameters to null but rejects explicit nulls.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_string"
    )]
    pub tenant: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_string"
    )]
    pub application: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_string"
    )]
    pub environment: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionContract {
    pub authority: AuthorityScope,
    pub name: String,
    #[serde(rename = "expression_syntax")]
    pub expression_syntax: String,
    pub attributes: Vec<Option<ContractAttribute>>,
    pub result: ContractResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authored_executable: Option<AuthoredExecutable>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "IndexMap<String, Option<String>>")]
pub struct ApplicationObjective {
    pub declaration: Option<String>,
}

impl TryFrom<IndexMap<String, Option<String>>> for ApplicationObjective {
    type Error = &'static str;

    fn try_from(mut fields: IndexMap<String, Option<String>>) -> Result<Self, Self::Error> {
        // A positional array such as [null] must never clear owner intent.
        let declaration = fields
            .shift_remove("declaration")
            .ok_or("Missing objective declaration.")?;
        if !fields.is_empty() {
            return Err("Only declaration is allowed.");
        }
        Ok(Self { declaration })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContractAttribute {
    pub name: String,
    pub schema: ValueSchema,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContractResult {
    pub schema: ValueSchema,
    pub default: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ValueSchema {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(
        default,
        deserialize_with = "optional_double",
        serialize_with = "serialize_optional_double",
        skip_serializing_if = "Option::is_none"
    )]
    pub minimum: Option<f64>,
    #[serde(
        default,
        deserialize_with = "optional_double",
        serialize_with = "serialize_optional_double",
        skip_serializing_if = "Option::is_none"
    )]
    pub maximum: Option<f64>,
    #[serde(
        default,
        deserialize_with = "optional_double",
        serialize_with = "serialize_optional_double",
        skip_serializing_if = "Option::is_none"
    )]
    pub exclusive_minimum: Option<f64>,
    #[serde(
        default,
        deserialize_with = "optional_double",
        serialize_with = "serialize_optional_double",
        skip_serializing_if = "Option::is_none"
    )]
    pub exclusive_maximum: Option<f64>,
    #[serde(
        default,
        deserialize_with = "optional_double",
        serialize_with = "serialize_optional_double",
        skip_serializing_if = "Option::is_none"
    )]
    pub multiple_of: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_length: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_length: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<ValueSchema>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_items: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_items: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_items: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<IndexMap<String, Option<ValueSchema>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<Vec<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_properties: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_properties: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_properties: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuthoredExecutable {
    pub rules: Vec<Option<AuthoredRule>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuthoredRule {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub when: RuleWhen,
    #[serde(rename = "return")]
    pub result: RuleReturn,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RuleWhen {
    #[serde(rename = "condition")]
    Condition(#[serde(deserialize_with = "non_empty")] String),
    #[serde(rename = "expression")]
    Expression(#[serde(deserialize_with = "non_empty")] String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RuleReturn {
    #[serde(rename = "value")]
    Value(Value),
    #[serde(rename = "expression")]
    Expression(#[serde(deserialize_with = "non_empty")] String),
}

fn rules_kind() -> String {
    "rules".to_owned()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionExecutable {
    pub contract_digest: String,
    #[serde(default = "rules_kind")]
    pub kind: String,
    pub rules: Vec<Option<ExecutableRule>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExecutableRule {
    pub name: String,
    pub when: ExpressionWhen,
    #[serde(rename = "return")]
    pub result: RuleReturn,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExpressionWhen {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_string"
    )]
    pub expression: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeInput {
    pub attributes: IndexMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_exposure: Option<CurrentExposure>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CurrentExposure {
    pub exposure_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeDecision {
    pub contract_digest: String,
    pub executable_digest: String,
    pub result: Value,
    pub evaluation: EvaluationProvenance,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "camelCase", deny_unknown_fields)]
pub enum EvaluationProvenance {
    Rule {
        #[serde(deserialize_with = "evaluation_rule")]
        rule: String,
    },
    Default {},
}

impl EvaluationProvenance {
    pub fn source(&self) -> &'static str {
        match self {
            Self::Rule { .. } => "rule",
            Self::Default {} => "default",
        }
    }
}

fn evaluation_rule<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let rule = String::deserialize(deserializer)?;
    if rule.is_empty() {
        return Err(serde::de::Error::custom(
            "Evaluation rule must not be empty.",
        ));
    }
    Ok(rule)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ValidationIssue {
    pub code: String,
    pub severity: String,
    pub path: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionContractValidationResult {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_digest: Option<String>,
    pub issues: Vec<ValidationIssue>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnalysisCandidateSubmission {
    pub rules: Vec<Option<ExecutableRule>>,
    pub provenance: AnalysisCandidateProvenance,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnalysisCandidateProvenance {
    pub workspace_id: String,
    pub cycle_id: String,
    pub attempt_id: String,
    pub analysis_manifest_digest: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionExecutableActivationRequest {
    pub expected_active_executable_digest: String,
    pub expected_active_state_version: i64,
    pub expected_candidate_state_version: i64,
}
