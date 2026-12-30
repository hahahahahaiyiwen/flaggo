use flaggo_evidence_store::{
    AuthorityScope, EvidenceSignal, EvidenceSourceSelector, EvidenceValue,
    telemetry::{ExactTarget, RESULT_FORMAT, TelemetryQueryScope},
};
use serde_json::Value;
use std::collections::BTreeMap;

#[test]
fn saved_telemetry_uses_application_scope_and_tagged_cells() {
    let saved: Value = serde_json::from_slice(include_bytes!(
        "../../../contracts/fixtures/telemetry-v2/saved-result.json"
    ))
    .unwrap();
    let mut scope = TelemetryQueryScope {
        authority: AuthorityScope::new("local".into(), "sender".into(), "test".into()).unwrap(),
        source: None,
        target: None,
        release: None,
    };
    assert_eq!(saved["resultFormat"], RESULT_FORMAT);
    assert_eq!(serde_json::to_value(&scope).unwrap(), saved["scope"]);
    let rows: Vec<BTreeMap<String, EvidenceValue>> =
        serde_json::from_value(saved["rows"].clone()).unwrap();
    assert_eq!(rows[0]["release"], EvidenceValue::Null {});
    let bytes: usize = rows
        .iter()
        .map(|row| serde_json::to_vec(row).unwrap().len())
        .sum();
    assert_eq!(saved["rowBytes"], bytes);

    let corpus: Value = serde_json::from_slice(include_bytes!(
        "../../../contracts/fixtures/telemetry-v2/application.json"
    ))
    .unwrap();
    scope.release = Some("A".into());
    scope.source = Some(EvidenceSourceSelector {
        signal: EvidenceSignal::Log,
        instrumentation_scope: "sender.web".into(),
        signal_name: "checkout".into(),
        metric_kind: None,
        metric_unit: None,
        parent_span_name: None,
    });
    scope.target = Some(ExactTarget {
        contract_name: "maxRetries".into(),
        contract_digest: corpus["targets"]["R1"]["contractDigest"]
            .as_str()
            .unwrap()
            .into(),
    });
    assert_eq!(
        serde_json::to_value(scope).unwrap(),
        serde_json::json!({
            "authority": corpus["authority"],
            "source": corpus["reads"]["sources"]["checkout"],
            "target": corpus["targets"]["R1"],
            "release": "A",
        })
    );
}
