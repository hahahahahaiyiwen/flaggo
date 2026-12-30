use flaggo_otlp_codec::decode_export_request;
use flaggo_raw_otlp_inbox::{
    OtlpAuthorizationEnvelope, OtlpSignal, OtlpWireEncoding, ReportedSource,
};
use serde_json::Value;

#[test]
fn forwarded_export_requires_authority_for_every_resource() {
    let fixture: Value = serde_json::from_slice(include_bytes!(
        "../../../contracts/fixtures/telemetry-v2/forwarded-logs.json"
    ))
    .unwrap();
    let mut body = fixture["request"]["body"].clone();
    let decode = |body: &Value| {
        decode_export_request(
            OtlpSignal::Logs,
            OtlpWireEncoding::ProtobufJson,
            &serde_json::to_vec(body).unwrap(),
        )
        .unwrap()
    };
    let export = decode(&body);
    let scopes = export.resource_scopes().unwrap();
    assert_eq!(scopes.len(), 1);
    let authorized = OtlpAuthorizationEnvelope::classified(
        "collector".into(),
        scopes,
        ReportedSource::BackendReported,
    )
    .unwrap();
    export.verify_authorization(&authorized).unwrap();
    assert!(export.browser_record_targets().is_err());

    let attributes = body["resourceLogs"][1]["resource"]["attributes"]
        .as_array_mut()
        .unwrap();
    let environment = attributes
        .iter_mut()
        .find(|a| a["key"] == "flaggo.environment")
        .unwrap();
    environment["value"]["stringValue"] = "prod".into();
    assert!(decode(&body).verify_authorization(&authorized).is_err());
}
