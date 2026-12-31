use flaggo_evidence_store::{
    AuthorityScope, EvidenceDiagnostic, EvidenceMaterializationCommit, EvidenceObservation,
    EvidenceObservationWrite, ForwardMaterializationKey, MaterializerVersions, ObservationOrigin,
};
use flaggo_raw_otlp_inbox::{RawOtlpInboxBatch, ReportedSource};
use opentelemetry_proto::tonic::common::v1::{KeyValue, any_value};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    builtin::{BuiltInEvaluation, evaluate as evaluate_builtin},
    candidate::{AttributeLookupError, Candidate, lookup_attribute},
    decode_batch,
};

pub fn project_batch(
    batch: &RawOtlpInboxBatch,
    versions: &MaterializerVersions,
) -> EvidenceMaterializationCommit {
    let decoded = decode_batch(batch);
    let mut observations = Vec::new();
    let mut diagnostics = decoded
        .diagnostics
        .into_iter()
        .map(|diagnostic| {
            create_diagnostic(
                batch.inbox_batch_id.get(),
                diagnostic.candidate_ordinal,
                &diagnostic.code,
                diagnostic.message,
                Some(diagnostic.detail),
            )
        })
        .collect::<Vec<_>>();

    for candidate in decoded.candidates {
        let authority = match derive_authority(&candidate) {
            Ok(authority) => authority,
            Err(error) => {
                diagnostics.push(create_diagnostic(
                    batch.inbox_batch_id.get(),
                    Some(candidate.ordinal),
                    "observation.authority_unresolved",
                    "Authority scope could not be derived from Flaggo OTLP Resource attributes."
                        .to_owned(),
                    Some(json!({ "reason": error })),
                ));
                continue;
            }
        };

        let (origin, binding) = match batch.authorization.as_ref().and_then(|env| env.source()) {
            Some(ReportedSource::BrowserReported { records }) => {
                // decode_batch checked the entire binding vector before emitting candidates.
                let binding = &records[candidate.ordinal as usize];
                (
                    ObservationOrigin::BrowserReported {
                        contract_name: binding.resource.name.clone(),
                    },
                    Some(binding),
                )
            }
            Some(ReportedSource::BackendReported) => (ObservationOrigin::BackendReported, None),
            None => (ObservationOrigin::LegacyUnknown, None),
        };
        match evaluate_builtin(&candidate) {
            BuiltInEvaluation::Valid(decision) => {
                observations.push(create_observation(
                    candidate,
                    authority,
                    origin,
                    Some(decision.contract_name),
                    Some(decision.decision_id),
                    Some(decision.contract_digest),
                    versions,
                ));
                continue;
            }
            BuiltInEvaluation::Invalid(diagnostic) => {
                diagnostics.push(create_diagnostic(
                    batch.inbox_batch_id.get(),
                    Some(candidate.ordinal),
                    &diagnostic.code,
                    diagnostic.message,
                    Some(diagnostic.detail),
                ));
                continue;
            }
            BuiltInEvaluation::NotBuiltIn => {}
        }

        if candidate.instrumentation_scope.is_empty()
            || candidate.signal_name.is_empty()
            || candidate.parent_span_name.as_deref() == Some("")
        {
            diagnostics.push(create_diagnostic(
                batch.inbox_batch_id.get(),
                Some(candidate.ordinal),
                "observation.source_unresolved",
                "The signal has no complete source selector.".into(),
                None,
            ));
            continue;
        }
        observations.push(create_observation(
            candidate,
            authority,
            origin,
            None,
            None,
            binding.map(|b| b.contract_digest.clone()),
            versions,
        ));
    }

    EvidenceMaterializationCommit {
        key: ForwardMaterializationKey {
            versions: versions.clone(),
        },
        inbox_batch_id: batch.inbox_batch_id.get(),
        observations,
        diagnostics,
    }
}

fn create_observation(
    candidate: Candidate,
    authority: AuthorityScope,
    origin: ObservationOrigin,
    receipt_name: Option<String>,
    decision_id: Option<String>,
    contract_digest: Option<String>,
    versions: &MaterializerVersions,
) -> EvidenceObservationWrite {
    let payload_json = serde_json::to_vec(&candidate.canonical_payload())
        .expect("canonical candidate JSON must serialize");
    let content_digest = hash_bytes(&payload_json);
    let logical_source_id = if let Some(id) = &decision_id {
        hash_parts(&[
            b"flaggo-decision-receipt-v2",
            authority.tenant.as_bytes(),
            authority.application.as_bytes(),
            authority.environment.as_bytes(),
            id.as_bytes(),
        ])
    } else if candidate.identity_is_content_derived {
        hash_parts(&[
            b"flaggo-logical-source-content-v3",
            authority.tenant.as_bytes(),
            authority.application.as_bytes(),
            authority.environment.as_bytes(),
            content_digest.as_bytes(),
        ])
    } else {
        let identity_json = serde_json::to_vec(&candidate.canonical_identity())
            .expect("canonical identity JSON must serialize");
        hash_parts(&[
            b"flaggo-logical-source-v3",
            authority.tenant.as_bytes(),
            authority.application.as_bytes(),
            authority.environment.as_bytes(),
            &identity_json,
        ])
    };
    let logical_source_id = match &origin {
        ObservationOrigin::LegacyUnknown => logical_source_id,
        ObservationOrigin::BackendReported => hash_parts(&[
            b"flaggo-classified-logical-source-v1",
            origin.source_class().as_bytes(),
            logical_source_id.as_bytes(),
        ]),
        ObservationOrigin::BrowserReported { contract_name } => hash_parts(&[
            b"flaggo-classified-logical-source-v1",
            origin.source_class().as_bytes(),
            contract_name.as_bytes(),
            contract_digest
                .as_deref()
                .expect("browser binding supplies digest")
                .as_bytes(),
            logical_source_id.as_bytes(),
        ]),
    };
    let observation_id = hash_parts(&[
        b"flaggo-observation-v4",
        logical_source_id.as_bytes(),
        content_digest.as_bytes(),
    ]);

    EvidenceObservationWrite {
        candidate_ordinal: candidate.ordinal,
        observation: EvidenceObservation {
            contract_name: receipt_name.or_else(|| origin.bound_contract_name().map(str::to_owned)),
            service_version: required_resource_string(
                candidate.resource_attributes(),
                "service.version",
            )
            .ok(),
            origin,
            observation_id,
            logical_source_id,
            content_digest,
            authority,
            source: candidate.source_key(),
            observed_at_unix_nano: candidate.observed_at_unix_nano,
            observed_time_source: candidate.observed_time_source.to_owned(),
            protocol_kind: decision_id.as_ref().map(|_| "decision.received".to_owned()),
            decision_id,
            contract_digest,
            payload_json,
            versions: versions.clone(),
        },
    }
}

fn derive_authority(candidate: &Candidate) -> Result<AuthorityScope, String> {
    let tenant = required_resource_string(candidate.resource_attributes(), "flaggo.tenant")
        .map_err(|error| format!("tenant: {error}"))?;
    let application =
        required_resource_string(candidate.resource_attributes(), "flaggo.application")
            .map_err(|error| format!("application: {error}"))?;
    let environment =
        required_resource_string(candidate.resource_attributes(), "flaggo.environment")
            .map_err(|error| format!("environment: {error}"))?;
    AuthorityScope::new(tenant, application, environment).map_err(|error| error.to_string())
}

fn required_resource_string(attributes: &[KeyValue], key: &str) -> Result<String, String> {
    let value = lookup_attribute(attributes, key).map_err(|error| error.to_string())?;
    match &value.value {
        Some(any_value::Value::StringValue(value)) if !value.is_empty() => Ok(value.clone()),
        Some(any_value::Value::StringValue(_)) => {
            Err(format!("attribute '{key}' must not be empty"))
        }
        Some(_) => Err(format!("attribute '{key}' must be a string")),
        None => Err(AttributeLookupError::Empty(key.to_owned()).to_string()),
    }
}

fn create_diagnostic(
    inbox_batch_id: u64,
    candidate_ordinal: Option<u32>,
    code: &str,
    message: String,
    detail: Option<Value>,
) -> EvidenceDiagnostic {
    let detail_json = detail
        .map(|detail| serde_json::to_vec(&detail).expect("diagnostic detail JSON must serialize"));
    let ordinal = candidate_ordinal
        .map(|value| value.to_string())
        .unwrap_or_default();
    let diagnostic_id = hash_parts(&[
        b"flaggo-materializer-diagnostic-v2",
        inbox_batch_id.to_string().as_bytes(),
        ordinal.as_bytes(),
        code.as_bytes(),
        detail_json.as_deref().unwrap_or_default(),
    ]);
    EvidenceDiagnostic {
        diagnostic_id,
        inbox_batch_id,
        candidate_ordinal,
        code: code.to_owned(),
        message,
        detail_json,
    }
}

fn hash_bytes(value: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(value))
}

fn hash_parts(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(
            u64::try_from(part.len())
                .expect("identity component length must fit in u64")
                .to_be_bytes(),
        );
        hasher.update(part);
    }
    format!("sha256:{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use flaggo_evidence_store::{AuthorityScope, EvidenceSignal, MaterializerVersions};
    use serde_json::json;

    use super::{Candidate, create_observation};

    #[test]
    fn observation_identity_does_not_change_with_producing_versions() {
        let authority =
            AuthorityScope::new("local".to_owned(), "app".to_owned(), "test".to_owned()).unwrap();
        let first = create_observation(
            candidate(),
            authority.clone(),
            super::ObservationOrigin::LegacyUnknown,
            None,
            None,
            None,
            &versions("1"),
        );
        let second = create_observation(
            candidate(),
            authority,
            super::ObservationOrigin::LegacyUnknown,
            None,
            None,
            None,
            &versions("2"),
        );

        assert_eq!(
            first.observation.observation_id,
            second.observation.observation_id
        );
        assert_eq!(
            first.observation.logical_source_id,
            second.observation.logical_source_id
        );
        assert_eq!(
            first.observation.content_digest,
            second.observation.content_digest
        );
        assert_ne!(first.observation.versions, second.observation.versions);
    }

    fn candidate() -> Candidate {
        Candidate {
            ordinal: 0,
            signal: EvidenceSignal::Log,
            instrumentation_scope: "test".to_owned(),
            signal_name: "test.event".to_owned(),
            metric_kind: None,
            metric_unit: None,
            observed_at_unix_nano: 1,
            observed_time_source: "timeUnixNano",
            resource: None,
            resource_schema_url: String::new(),
            scope: None,
            scope_schema_url: String::new(),
            signal_attributes: Vec::new(),
            parent_span_name: None,
            payload: json!({ "body": "same" }),
            identity: json!({ "id": "same" }),
            identity_is_content_derived: false,
        }
    }

    #[test]
    fn classified_identities_are_disjoint_before_lookup_for_both_log_identity_modes() {
        use super::ObservationOrigin::*;
        for content_derived in [true, false] {
            let project = |origin, digest, version| {
                let mut record = candidate();
                record.identity_is_content_derived = content_derived;
                create_observation(
                    record,
                    AuthorityScope::new("local".into(), "app".into(), "test".into()).unwrap(),
                    origin,
                    None,
                    None,
                    digest,
                    &versions(version),
                )
                .observation
            };
            let browser = |name: &str, digit: char, version| {
                project(
                    BrowserReported {
                        contract_name: name.into(),
                    },
                    Some(format!("sha256:{}", digit.to_string().repeat(64))),
                    version,
                )
            };
            let first = browser("alpha", 'a', "1");
            let retry = browser("alpha", 'a', "2");
            assert_eq!(first.logical_source_id, retry.logical_source_id);
            assert_eq!(first.observation_id, retry.observation_id);
            for other in [
                browser("alpha", 'b', "1"),
                browser("beta", 'a', "1"),
                project(BackendReported, None, "1"),
                project(LegacyUnknown, None, "1"),
            ] {
                assert_eq!(first.content_digest, other.content_digest);
                assert_ne!(first.logical_source_id, other.logical_source_id);
                assert_ne!(first.observation_id, other.observation_id);
            }
        }
    }

    fn versions(value: &str) -> MaterializerVersions {
        MaterializerVersions {
            materializer: value.to_owned(),
            decoder: value.to_owned(),
            identity: value.to_owned(),
            projection: value.to_owned(),
            routing: value.to_owned(),
        }
    }
}
