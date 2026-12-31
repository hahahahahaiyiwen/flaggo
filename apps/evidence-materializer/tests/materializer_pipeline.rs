use flaggo_evidence_store::telemetry::*;
use std::{
    num::{NonZeroU16, NonZeroU32},
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use flaggo_evidence_materializer::{EvidenceMaterializer, decode_batch};
use flaggo_evidence_store::{
    AuthorityScope, EvidenceMaterializationCommit, EvidenceQueryLimits, EvidenceQueryRequest,
    EvidenceSignal, EvidenceSourceSelector, EvidenceStore, ForwardMaterializationKey,
    MaterializerVersions, SqliteEvidenceAnalysisStore, SqliteEvidenceStore,
};
use flaggo_raw_otlp_inbox::{
    DEFAULT_OTLP_PROFILE_VERSION, InboxClock, NewRawOtlpBatch, OtlpProfileVersion, OtlpSignal,
    OtlpTransportCompression, OtlpWireEncoding, RawOtlpInbox, RawOtlpInboxLimits,
    SqliteRawOtlpInbox,
};
use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value},
    logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
    metrics::v1::{
        ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram, HistogramDataPoint,
        Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum, Summary, SummaryDataPoint,
        metric, number_data_point,
    },
    resource::v1::Resource,
    trace::v1::{ResourceSpans, ScopeSpans, Span, span},
};
use prost::Message;
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const CONTRACT_DIGEST_ONE: &str =
    "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const CONTRACT_DIGEST_TWO: &str =
    "sha256:2222222222222222222222222222222222222222222222222222222222222222";

#[tokio::test]
async fn retained_non_exact_browser_name_is_diagnosed_and_checkpointed() {
    let corpus = include_str!("../../../contracts/fixtures/browser-record-bindings-v1.json");
    let fixture = Fixture::new().await;
    let materializer = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(1).unwrap(),
    )
    .await
    .unwrap();
    let original: serde_json::Value = serde_json::from_str(corpus).unwrap();
    for (name, valid) in [("alpha\n".to_owned(), false), ("a".repeat(128), true)] {
        let changed: serde_json::Value = serde_json::from_str(
            &corpus.replace("\"demo.contract\"", &serde_json::to_string(&name).unwrap()),
        )
        .unwrap();
        let payload = serde_json::to_vec(&changed["payload"]).unwrap();
        let request = flaggo_otlp_codec::decode_export_request(
            OtlpSignal::Traces,
            OtlpWireEncoding::ProtobufJson,
            &payload,
        )
        .unwrap();
        assert_eq!(request.browser_record_targets().is_ok(), valid);
        let envelope: flaggo_raw_otlp_inbox::OtlpAuthorizationEnvelope =
            serde_json::from_value(changed["authorization"].clone()).unwrap();
        assert_eq!(envelope.validate().is_ok(), valid);
        let receipt = fixture
            .inbox
            .append(NewRawOtlpBatch::new(
                OtlpSignal::Traces,
                OtlpWireEncoding::ProtobufJson,
                OtlpTransportCompression::Identity,
                DEFAULT_OTLP_PROFILE_VERSION.parse().unwrap(),
                payload,
                if valid {
                    envelope
                } else {
                    serde_json::from_value(original["authorization"].clone()).unwrap()
                },
            ))
            .await
            .unwrap();
        if !valid {
            // Recreate a previously accepted row without weakening append validation.
            let pool = sqlx::SqlitePool::connect(&format!(
                "sqlite://{}",
                fixture._directory.path().join("telemetry.db").display()
            ))
            .await
            .unwrap();
            sqlx::query("UPDATE raw_otlp_inbox_batches SET authorization_json = ?")
                .bind(changed["authorization"].to_string())
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
            let rows = fixture
                .inbox
                .read_after(None, NonZeroU16::new(1).unwrap())
                .await
                .unwrap();
            let decoded = decode_batch(&rows[0]);
            assert_eq!(decoded.candidate_count(), 0);
            assert_eq!(decoded.diagnostics[0].code, "otlp.authorization_failed");
        }
        let committed = materializer.run_once().await.unwrap();
        assert_eq!(committed.observations_created, if valid { 3 } else { 0 });
        assert_eq!(committed.diagnostics_created, u64::from(!valid));
        assert_eq!(
            materializer.inspect().await.unwrap().checkpoint_batch_id,
            Some(receipt.inbox_batch_id.get())
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn browser_receipts_require_the_attested_name_and_digest() {
    let fixture = Fixture::new().await;
    fixture
        .append_logs(OtlpWireEncoding::ProtobufJson, vec![valid_decision_log()])
        .await;
    let mut batch = fixture
        .inbox
        .read_after(None, NonZeroU16::new(1).unwrap())
        .await
        .unwrap()
        .pop()
        .unwrap();
    let corpus: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../contracts/fixtures/browser-record-bindings-v1.json"
    ))
    .unwrap();
    let mut envelope = corpus["authorization"].clone();
    envelope["source"]["records"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    for (name, digest, valid) in [
        ("other", CONTRACT_DIGEST_ONE, false),
        ("demo.contract", CONTRACT_DIGEST_TWO, false),
        ("demo.contract", CONTRACT_DIGEST_ONE, true),
    ] {
        let binding = &mut envelope["source"]["records"][0];
        binding["resource"]["name"] = json!(name);
        binding["contractDigest"] = json!(digest);
        batch.authorization = Some(serde_json::from_value(envelope.clone()).unwrap());
        let decoded = decode_batch(&batch);
        assert_eq!(decoded.candidate_count(), usize::from(valid));
        if !valid {
            assert_eq!(decoded.diagnostics[0].code, "otlp.authorization_failed");
        }
    }
    fixture.close().await;
}

#[tokio::test]
async fn ordered_browser_bindings_survive_replay_and_scoped_queries() {
    use flaggo_evidence_store::EvidenceValue;
    use flaggo_raw_otlp_inbox::{OtlpAuthorizationEnvelope, ReportedSource};
    let corpus: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../contracts/fixtures/browser-record-bindings-v1.json"
    ))
    .unwrap();
    let fixture = Fixture::new().await;
    let materializer = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(10).unwrap(),
    )
    .await
    .unwrap();
    let append = |payload, authorization| {
        fixture.inbox.append(NewRawOtlpBatch::new(
            OtlpSignal::Traces,
            OtlpWireEncoding::ProtobufJson,
            OtlpTransportCompression::Identity,
            DEFAULT_OTLP_PROFILE_VERSION.parse().unwrap(),
            payload,
            authorization,
        ))
    };
    for case in corpus["cases"].as_array().unwrap() {
        let mut payload = corpus["payload"].clone();
        if let Some(pointer) = case["removeRecordAttributesAt"].as_str() {
            payload
                .pointer_mut(pointer)
                .unwrap()
                .as_array_mut()
                .unwrap()
                .clear();
        }
        let payload = serde_json::to_vec(&payload).unwrap();
        let request = flaggo_otlp_codec::decode_export_request(
            OtlpSignal::Traces,
            OtlpWireEncoding::ProtobufJson,
            &payload,
        )
        .unwrap();
        let targets = request.browser_record_targets();
        assert_eq!(targets.is_ok(), case["receiverTargets"] == "valid");
        let mut envelope = corpus["authorization"].clone();
        envelope["source"]["records"] = case["recordIndexes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|index| {
                corpus["authorization"]["source"]["records"][index.as_u64().unwrap() as usize]
                    .clone()
            })
            .collect();
        let envelope: OtlpAuthorizationEnvelope = serde_json::from_value(envelope).unwrap();
        let expected = case["projectionCount"].as_u64().unwrap();
        assert_eq!(
            request.verify_authorization(&envelope).is_ok(),
            expected != 0,
            "{case}"
        );
        append(payload, envelope).await.unwrap();
        let committed = materializer.run_once().await.unwrap();
        assert_eq!(committed.observations_created, expected, "{case}");
        assert_eq!(committed.diagnostics_created, u64::from(expected == 0));
    }

    // Same native IDs, client claims and bytes: browser-first cannot suppress backend
    // or promote historical telemetry. Same-class retries still deduplicate.
    let payload = serde_json::to_vec(&corpus["payload"]).unwrap();
    let backend = OtlpAuthorizationEnvelope::classified(
        "fixture-backend".into(),
        test_authorization().scopes().to_vec(),
        ReportedSource::BackendReported,
    )
    .unwrap();
    for envelope in [backend, test_authorization()] {
        append(payload.clone(), envelope.clone()).await.unwrap();
        append(payload.clone(), envelope).await.unwrap();
        let committed = materializer.run_once().await.unwrap();
        assert_eq!(
            (
                committed.observations_created,
                committed.duplicate_observations,
                committed.conflicts_created
            ),
            (3, 3, 0)
        );
    }
    let stored = fixture
        .store
        .list_observations(
            &authority("local", "test-app", "test-env"),
            NonZeroU16::new(20).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stored.len(), 9);
    let mut browser_ids = std::collections::BTreeMap::new();
    for row in &stored {
        let obs = &row.observation;
        if obs.origin.source_class() == "browser-reported" {
            assert_eq!(obs.origin.bound_contract_name(), Some("demo.contract"));
            let json = std::str::from_utf8(&obs.payload_json).unwrap();
            let ordinal = if obs.source.signal == EvidenceSignal::Span {
                assert!(!json.contains("event-A-only") && !json.contains("event-B-only"));
                assert_eq!(obs.contract_digest.as_deref(), Some(CONTRACT_DIGEST_ONE));
                0
            } else {
                assert_ne!(json.contains("event-A-only"), json.contains("event-B-only"));
                let expected = if json.contains("event-A-only") {
                    CONTRACT_DIGEST_ONE
                } else {
                    CONTRACT_DIGEST_TWO
                };
                assert_eq!(obs.contract_digest.as_deref(), Some(expected));
                if expected == CONTRACT_DIGEST_ONE {
                    1
                } else {
                    2
                }
            };
            assert!(
                browser_ids
                    .insert(ordinal, obs.observation_id.clone())
                    .is_none()
            );
        }
    }
    let url = format!(
        "sqlite://{}",
        fixture._directory.path().join("telemetry.db").display()
    );
    for expected in corpus["expectedBrowserOrdinalsByExactScope"]
        .as_array()
        .unwrap()
    {
        let query_scope = TelemetryQueryScope {
            authority: authority("local", "test-app", "test-env"),
            source: None,
            target: None,
            release: None,
        };
        let target = ExactTarget {
            contract_name: expected["contractName"].as_str().unwrap().into(),
            contract_digest: expected["contractDigest"].as_str().unwrap().into(),
        };
        let grants = [
            (EvidenceSignal::Span, "demo.operation", None),
            (
                EvidenceSignal::SpanEvent,
                "demo.event",
                Some("demo.operation"),
            ),
        ]
        .into_iter()
        .map(|(signal, name, parent)| EvidenceSourceSelector {
            signal,
            instrumentation_scope: "demo.traces".into(),
            signal_name: name.into(),
            metric_kind: None,
            metric_unit: None,
            parent_span_name: parent.map(str::to_owned),
        })
        .flat_map(|source| {
            [
                SourceGrant::Backend(source.clone()),
                SourceGrant::Legacy(source.clone()),
                SourceGrant::Browser {
                    source,
                    target: target.clone(),
                },
            ]
        })
        .collect();
        let reader =
            SqliteEvidenceAnalysisStore::connect(&url, query_scope.authority.clone(), grants)
                .await
                .unwrap();
        let result = reader
            .query(
                &query_scope,
                EvidenceQueryRequest {
                    profile: reader.query_capabilities().profile.into(),
                    sql: "SELECT source_class, observation_id FROM observations ORDER BY observation_sequence".into(),
                    limits: EvidenceQueryLimits {
                        max_rows: NonZeroU32::new(10).unwrap(),
                        max_bytes: 4096,
                        timeout: Duration::from_secs(5),
                    },
                },
            )
            .await
            .unwrap();
        let mut visible = vec![];
        let mut backend = 0;
        let mut legacy = 0;
        for row in result.rows {
            let EvidenceValue::Text { value } = &row["source_class"] else {
                panic!("missing class")
            };
            match value.as_str() {
                "browser-reported" => visible.push(row["observation_id"].clone()),
                "backend-reported" => backend += 1,
                "legacy-unknown" => legacy += 1,
                _ => panic!("unexpected source class"),
            };
        }
        assert_eq!((backend, legacy), (3, 3));
        assert_eq!(
            visible,
            expected["ordinals"]
                .as_array()
                .unwrap()
                .iter()
                .map(|ordinal| EvidenceValue::Text {
                    value: browser_ids[&ordinal.as_u64().unwrap()].clone()
                })
                .collect::<Vec<_>>()
        );
        reader.close().await;
    }
    let source = EvidenceSourceSelector {
        signal: EvidenceSignal::Span,
        instrumentation_scope: "demo.traces".into(),
        signal_name: "demo.operation".into(),
        metric_kind: None,
        metric_unit: None,
        parent_span_name: None,
    };
    let mut filter = TelemetryQueryScope {
        authority: authority("local", "test-app", "test-env"),
        source: Some(source.clone()),
        target: Some(ExactTarget {
            contract_name: "demo.contract".into(),
            contract_digest: CONTRACT_DIGEST_TWO.into(),
        }),
        release: None,
    };
    let browser = SqliteEvidenceAnalysisStore::connect(
        &url,
        filter.authority.clone(),
        vec![SourceGrant::Browser {
            source,
            target: ExactTarget {
                contract_name: "demo.contract".into(),
                contract_digest: CONTRACT_DIGEST_ONE.into(),
            },
        }],
    )
    .await
    .unwrap();
    assert!(matches!(
        browser.discover(&filter, read_limits()).await,
        Err(ReadError::Denied)
    ));
    filter.target = None;
    assert_eq!(
        browser
            .discover(&filter, read_limits())
            .await
            .unwrap()
            .sources
            .len(),
        1
    );
    browser.close().await;
    fixture.close().await;
}

#[tokio::test]
async fn materialized_numeric_attributes_support_sql_eligibility_without_casts() {
    let fixture = Fixture::new().await;
    let kv = |key: &str, value| KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
        ..Default::default()
    };
    let records: Vec<_> = [(0, 81.5114), (2, 0.0), (2, 81.5114)]
        .into_iter()
        .map(|(pieces, duration)| LogRecord {
            attributes: vec![
                kv(
                    "tetris.input.pieces_locked_5s",
                    any_value::Value::IntValue(pieces),
                ),
                kv(
                    "tetris.input.active_play_ms_5s",
                    any_value::Value::DoubleValue(duration),
                ),
                kv(
                    "numeric-looking-string",
                    any_value::Value::StringValue("0".to_owned()),
                ),
                kv("maximum", any_value::Value::IntValue(i64::MAX)),
                kv("minimum", any_value::Value::IntValue(i64::MIN)),
            ],
            ..application_log()
        })
        .collect();
    fixture
        .append_logs(OtlpWireEncoding::ProtobufJson, records.clone())
        .await;
    fixture
        .append_logs(OtlpWireEncoding::Protobuf, records)
        .await;
    let original: Vec<_> = fixture
        .inbox
        .read_after(None, NonZeroU16::new(10).unwrap())
        .await
        .unwrap()
        .into_iter()
        .map(|batch| batch.payload)
        .collect();
    let materializer = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(10).unwrap(),
    )
    .await
    .unwrap();
    let committed = materializer.run_once().await.unwrap();
    assert_eq!(committed.observations_created, 3);
    assert_eq!(committed.duplicate_observations, 3);
    let database_url = format!(
        "sqlite://{}",
        fixture._directory.path().join("telemetry.db").display()
    );
    let scope = TelemetryQueryScope {
        target: None,
        release: None,
        authority: authority("local", "test-app", "test-env"),
        source: Some(EvidenceSourceSelector {
            signal: EvidenceSignal::Log,
            instrumentation_scope: "demo.logs".to_owned(),
            signal_name: "demo.latency".to_owned(),
            metric_kind: None,
            metric_unit: None,
            parent_span_name: None,
        }),
    };
    let reader = SqliteEvidenceAnalysisStore::connect(
        &database_url,
        scope.authority.clone(),
        vec![SourceGrant::Legacy(scope.source.clone().unwrap())],
    )
    .await
    .unwrap();
    let result = reader.query(&scope, EvidenceQueryRequest {
        profile: reader.query_capabilities().profile.to_owned(),
        sql: "SELECT
            json_extract(payload_json, '$.signal.payload.attributes[0].value.value') AS pieces,
            json_extract(payload_json, '$.signal.payload.attributes[1].value.value') AS duration,
            json_extract(payload_json, '$.signal.payload.attributes[2].value.value') AS text_zero,
            json_extract(payload_json, '$.signal.payload.attributes[3].value.value') AS maximum,
            json_extract(payload_json, '$.signal.payload.attributes[4].value.value') AS minimum,
            json_extract(payload_json, '$.signal.payload.attributes[0].value.value') = 0
                OR json_extract(payload_json, '$.signal.payload.attributes[1].value.value') = 0 AS no_history,
            json_extract(payload_json, '$.signal.payload.attributes[0].value.value') > 0
                AND json_extract(payload_json, '$.signal.payload.attributes[1].value.value') > 0 AS eligible
            FROM observations ORDER BY pieces, duration".to_owned(),
        limits: EvidenceQueryLimits {
            max_rows: NonZeroU32::new(10).unwrap(), max_bytes: 16_384,
            timeout: Duration::from_secs(5),
        },
    }).await.unwrap();
    assert_eq!(result.rows.len(), 3);
    use flaggo_evidence_store::EvidenceValue;
    for (index, row) in result.rows.iter().enumerate() {
        assert_eq!(
            row["pieces"],
            EvidenceValue::Int64 {
                value: if index == 0 { 0 } else { 2 }
            }
        );
        assert_eq!(
            row["duration"],
            EvidenceValue::Float64 {
                bits: (if index == 1 { 0.0_f64 } else { 81.5114_f64 }).to_bits()
            }
        );
        assert_eq!(
            row["text_zero"],
            EvidenceValue::Text {
                value: "0".to_owned()
            }
        );
        assert_eq!(row["maximum"], EvidenceValue::Int64 { value: i64::MAX });
        assert_eq!(row["minimum"], EvidenceValue::Int64 { value: i64::MIN });
        assert_eq!(
            row["no_history"],
            EvidenceValue::Int64 {
                value: i64::from(index != 2)
            }
        );
        assert_eq!(
            row["eligible"],
            EvidenceValue::Int64 {
                value: i64::from(index == 2)
            }
        );
    }
    let retained: Vec<_> = fixture
        .inbox
        .read_after(None, NonZeroU16::new(10).unwrap())
        .await
        .unwrap()
        .into_iter()
        .map(|batch| batch.payload)
        .collect();
    assert_eq!(retained, original);
    reader.close().await;
    fixture.close().await;
}

#[tokio::test]
async fn decodes_every_signal_shape_from_both_wire_encodings() {
    let fixture = Fixture::new().await;
    fixture
        .append_logs(OtlpWireEncoding::ProtobufJson, vec![application_log()])
        .await;
    fixture
        .append_metrics(OtlpWireEncoding::Protobuf, all_metric_shapes())
        .await;
    fixture.append_traces(OtlpWireEncoding::ProtobufJson).await;

    let batches = fixture
        .inbox
        .read_after(None, NonZeroU16::new(10).unwrap())
        .await
        .unwrap();
    assert_eq!(batches.len(), 3);
    assert_eq!(decode_batch(&batches[0]).candidate_count(), 1);
    assert_eq!(decode_batch(&batches[1]).candidate_count(), 5);
    assert_eq!(decode_batch(&batches[2]).candidate_count(), 2);
    assert!(
        batches
            .iter()
            .flat_map(|batch| decode_batch(batch).diagnostics)
            .next()
            .is_none()
    );

    fixture.close().await;
}

#[tokio::test]
async fn decodes_original_protobuf_field_names_for_every_signal() {
    let fixture = Fixture::new().await;
    fixture
        .append_raw(
            OtlpSignal::Logs,
            &scoped_raw(br#"{"resource_logs":[{"scope_logs":[{"log_records":[{"time_unix_nano":"1","body":{"string_value":"hello"}}]}]}]}"#),
        )
        .await;
    fixture
        .append_raw(
            OtlpSignal::Metrics,
            &scoped_raw(br#"{"resource_metrics":[{"scope_metrics":[{"metrics":[{"name":"load","gauge":{"data_points":[{"time_unix_nano":"1","as_int":"2"}]}}]}]}]}"#),
        )
        .await;
    fixture
        .append_raw(
            OtlpSignal::Traces,
            &scoped_raw(br#"{"resource_spans":[{"scope_spans":[{"spans":[{"name":"work","start_time_unix_nano":"1","end_time_unix_nano":"2"}]}]}]}"#),
        )
        .await;

    let batches = fixture
        .inbox
        .read_after(None, NonZeroU16::new(10).unwrap())
        .await
        .unwrap();
    assert_eq!(batches.len(), 3);
    assert!(
        batches
            .iter()
            .all(|batch| decode_batch(batch).candidate_count() == 1)
    );
    fixture.close().await;
}

#[tokio::test]
async fn timestamp_less_duplicate_deliveries_create_no_duplicate_provenance() {
    let fixture = Fixture::new().await;
    let materializer = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(10).unwrap(),
    )
    .await
    .unwrap();

    fixture
        .append_timestamp_less_signals(OtlpWireEncoding::Protobuf)
        .await;
    let first_received_at = fixture
        .inbox
        .read_after(None, NonZeroU16::new(1).unwrap())
        .await
        .unwrap()[0]
        .received_at;
    fixture.clock.advance(TimeDelta::seconds(1));
    fixture
        .append_timestamp_less_signals(OtlpWireEncoding::Protobuf)
        .await;

    let result = materializer.run_once().await.unwrap();
    assert_eq!(result.batches_read, 6);
    assert_eq!(result.observations_created, 4);
    assert_eq!(result.duplicate_observations, 4);
    assert_eq!(result.provenance_created, 4);
    assert_eq!(result.diagnostics_created, 8);

    let observations = fixture
        .store
        .list_observations(
            &authority("local", "test-app", "test-env"),
            NonZeroU16::new(10).unwrap(),
        )
        .await
        .unwrap();
    let first_received_at_unix_nano =
        u64::try_from(first_received_at.timestamp_nanos_opt().unwrap()).unwrap();
    assert_eq!(observations.len(), 4);
    assert!(observations.iter().all(|stored| {
        stored.observation.observed_time_source == "inbox.received_at"
            && stored.observation.observed_at_unix_nano == first_received_at_unix_nano
    }));

    let health = fixture.store.inspect().await.unwrap();
    assert_eq!(health.observation_count, 4);
    assert_eq!(health.provenance_count, 4);
    assert_eq!(health.diagnostic_count, 8);
    fixture.close().await;
}

#[tokio::test]
async fn materializes_protocol_and_unmapped_telemetry_with_conflict_rejection() {
    let fixture = Fixture::new().await;
    let authority = authority("local", "test-app", "test-env");
    let materializer = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(10).unwrap(),
    )
    .await
    .unwrap();

    fixture
        .append_logs(
            OtlpWireEncoding::ProtobufJson,
            vec![
                valid_decision_log(),
                application_log(),
                uncorrelated_application_log(),
                malformed_decision_log(),
            ],
        )
        .await;
    fixture
        .append_metrics(OtlpWireEncoding::Protobuf, vec![gauge_metric(1)])
        .await;
    fixture
        .append_metrics(OtlpWireEncoding::ProtobufJson, vec![gauge_metric(2)])
        .await;
    fixture.append_traces(OtlpWireEncoding::ProtobufJson).await;

    let first = materializer.run_once().await.unwrap();
    assert_eq!(first.batches_read, 4);
    assert_eq!(first.observations_created, 6);
    assert_eq!(first.diagnostics_created, 2);
    assert_eq!(first.conflicts_created, 1);
    assert_eq!(first.provenance_created, 6);

    let no_work = materializer.run_once().await.unwrap();
    assert_eq!(no_work.batches_read, 0);

    let observations = fixture
        .store
        .list_observations(&authority, NonZeroU16::new(20).unwrap())
        .await
        .unwrap();
    assert_eq!(observations.len(), 6);
    let protocol = observations
        .iter()
        .find(|stored| stored.observation.protocol_kind.as_deref() == Some("decision.received"))
        .expect("decision observation");
    assert_eq!(
        protocol.observation.decision_id.as_deref(),
        Some("01956fd2-bc5d-4ad9-8e4b-2a5db5b55511")
    );
    assert_eq!(
        protocol.observation.contract_digest.as_deref(),
        Some(CONTRACT_DIGEST_ONE)
    );

    let mut unmapped = application_log();
    unmapped.event_name = "unknown.event".into();
    unmapped.time_unix_nano = 2_000;
    unmapped.observed_time_unix_nano = 2_001;
    fixture
        .append_logs(OtlpWireEncoding::ProtobufJson, vec![unmapped])
        .await;
    let result = materializer.run_once().await.unwrap();
    assert_eq!(result.batches_read, 1);
    assert_eq!(result.observations_created, 1);

    let mut future_log = application_log();
    future_log.time_unix_nano = 3_000;
    future_log.observed_time_unix_nano = 3_001;
    fixture
        .append_logs(OtlpWireEncoding::ProtobufJson, vec![future_log])
        .await;
    let future = materializer.run_once().await.unwrap();
    assert_eq!(future.batches_read, 1);
    assert_eq!(future.observations_created, 1);

    let restarted = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(10).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(restarted.run_once().await.unwrap().batches_read, 0);
    let health = fixture.store.inspect().await.unwrap();
    assert_eq!(health.observation_count, 8);
    assert_eq!(health.provenance_count, 8);
    assert_eq!(health.conflict_count, 1);
    assert_eq!(health.diagnostic_count, 2);

    fixture.close().await;
}

#[tokio::test]
async fn rejects_changed_content_for_explicit_log_and_span_identities() {
    let fixture = Fixture::new().await;
    let materializer = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(10).unwrap(),
    )
    .await
    .unwrap();

    let mut first_log = application_log();
    first_log.attributes.push(string_kv(
        "flaggo.observation.id",
        "01956fd2-bc5d-4ad9-8e4b-2a5db5b55512",
    ));
    let mut changed_log = first_log.clone();
    changed_log.severity_text = "changed".to_owned();
    fixture
        .append_logs(OtlpWireEncoding::ProtobufJson, vec![first_log, changed_log])
        .await;

    let first_span = test_span(vec![string_kv("worker.id", "worker-1")]);
    let mut changed_span = first_span.clone();
    changed_span.attributes = vec![string_kv("worker.id", "worker-2")];
    fixture
        .append_trace_spans(
            OtlpWireEncoding::ProtobufJson,
            vec![first_span, changed_span],
        )
        .await;

    let result = materializer.run_once().await.unwrap();
    assert_eq!(result.batches_read, 2);
    assert_eq!(result.observations_created, 2);
    assert_eq!(result.duplicate_observations, 0);
    assert_eq!(result.provenance_created, 2);
    assert_eq!(result.conflicts_created, 2);
    assert_eq!(result.diagnostics_created, 2);

    let health = fixture.store.inspect().await.unwrap();
    assert_eq!(health.observation_count, 2);
    assert_eq!(health.provenance_count, 2);
    assert_eq!(health.conflict_count, 2);
    assert_eq!(health.diagnostic_count, 2);
    fixture.close().await;
}

#[tokio::test]
async fn isolates_mixed_authorities_and_rejects_legacy_scope_fallbacks() {
    let fixture = Fixture::new().await;
    let materializer = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(10).unwrap(),
    )
    .await
    .unwrap();

    fixture
        .append_mixed_authority_logs(OtlpWireEncoding::ProtobufJson)
        .await;
    let result = materializer.run_once().await.unwrap();

    assert_eq!(result.observations_created, 0);
    assert_eq!(result.diagnostics_created, 1);
    assert_eq!(
        fixture
            .store
            .list_observations(
                &authority("local", "test-app", "test-env"),
                NonZeroU16::new(10).unwrap(),
            )
            .await
            .unwrap()
            .len(),
        0
    );
    assert!(
        fixture
            .store
            .list_observations(
                &authority("acme", "test-app", "test-env"),
                NonZeroU16::new(10).unwrap(),
            )
            .await
            .unwrap()
            .is_empty()
    );
    fixture.close().await;
}

#[tokio::test]
async fn reports_checkpoint_backlog_and_evidence_freshness() {
    let fixture = Fixture::new().await;
    fixture
        .append_logs(OtlpWireEncoding::ProtobufJson, vec![application_log()])
        .await;
    fixture.clock.advance(TimeDelta::seconds(1));
    fixture
        .append_logs(OtlpWireEncoding::ProtobufJson, vec![application_log()])
        .await;
    let materializer = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(1).unwrap(),
    )
    .await
    .unwrap();

    let before = materializer.inspect().await.unwrap();
    assert_eq!(before.checkpoint_batch_id, None);
    assert_eq!(before.pending_batch_count, 2);
    assert!(before.oldest_pending_received_at.is_some());
    assert!(before.newest_pending_received_at.is_some());
    assert_eq!(before.evidence_store.newest_observed_at_unix_nano, None);

    let first = materializer.run_once().await.unwrap();
    assert_eq!(first.batches_read, 1);
    let between = materializer.inspect().await.unwrap();
    assert_eq!(between.checkpoint_batch_id, Some(1));
    assert_eq!(between.pending_batch_count, 1);
    assert!(between.oldest_pending_received_at.is_some());
    assert!(
        between
            .evidence_store
            .newest_observed_at_unix_nano
            .is_some()
    );

    let second = materializer.run_once().await.unwrap();
    assert_eq!(second.batches_read, 1);
    let after = materializer.inspect().await.unwrap();
    assert_eq!(after.checkpoint_batch_id, Some(2));
    assert_eq!(after.pending_batch_count, 0);
    assert_eq!(after.oldest_pending_received_at, None);
    assert_eq!(after.newest_pending_received_at, None);
    assert!(after.evidence_store.newest_observed_at_unix_nano.is_some());

    fixture.close().await;
}

#[tokio::test]
async fn materializer_upgrade_continues_after_the_global_checkpoint() {
    let fixture = Fixture::new().await;
    fixture
        .append_logs(OtlpWireEncoding::ProtobufJson, vec![application_log()])
        .await;
    fixture
        .store
        .commit(
            fixture.store.replace_projection_claim(None).await.unwrap(),
            None,
            chrono::Utc::now(),
            EvidenceMaterializationCommit {
                key: ForwardMaterializationKey {
                    versions: MaterializerVersions {
                        materializer: "1".to_owned(),
                        decoder: "2".to_owned(),
                        identity: "2".to_owned(),
                        projection: "1".to_owned(),
                        routing: "1".to_owned(),
                    },
                },
                inbox_batch_id: 1,
                observations: Vec::new(),
                diagnostics: Vec::new(),
            },
        )
        .await
        .unwrap();
    let materializer = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(10).unwrap(),
    )
    .await
    .unwrap();

    let before = materializer.inspect().await.unwrap();
    assert_eq!(before.checkpoint_batch_id, Some(1));
    assert_eq!(before.pending_batch_count, 0);
    let result = materializer.run_once().await.unwrap();
    assert_eq!(result.batches_read, 0);
    assert_eq!(result.observations_created, 0);

    fixture.close().await;
}

fn telemetry_corpus() -> serde_json::Value {
    serde_json::from_slice(include_bytes!(
        "../../../contracts/fixtures/telemetry-v2/application.json"
    ))
    .unwrap()
}

fn read_limits() -> EvidenceQueryLimits {
    EvidenceQueryLimits {
        max_rows: NonZeroU32::new(20).unwrap(),
        max_bytes: 16384,
        timeout: Duration::from_secs(5),
    }
}

fn receipt_source() -> EvidenceSourceSelector {
    serde_json::from_value(
        telemetry_corpus()["reads"]["sources"]["flaggo.decision.received"].clone(),
    )
    .unwrap()
}

#[tokio::test]
async fn forwarded_application_logs_are_discoverable_under_host_grants() {
    use flaggo_evidence_store::{EvidenceStoreError, EvidenceValue};
    let fixture = Fixture::new().await;
    let export: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../contracts/fixtures/telemetry-v2/forwarded-logs.json"
    ))
    .unwrap();
    let mut body = export["request"]["body"].clone();
    let mut private = body["resourceLogs"][1]["scopeLogs"][0].clone();
    private["scope"]["name"] = json!("sender.audit");
    body["resourceLogs"][1]["scopeLogs"]
        .as_array_mut()
        .unwrap()
        .push(private);
    fixture
        .append_backend(serde_json::to_vec(&body).unwrap())
        .await;
    let worker = EvidenceMaterializer::new(
        fixture.inbox.clone(),
        fixture.store.clone(),
        NonZeroU16::new(10).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(worker.run_once().await.unwrap().observations_created, 4);
    let corpus = telemetry_corpus();
    let sources = &corpus["reads"]["sources"];
    let completed: EvidenceSourceSelector =
        serde_json::from_value(sources["request.completed"].clone()).unwrap();
    let scope = TelemetryQueryScope {
        authority: authority("local", "sender", "test"),
        source: None,
        release: None,
        target: None,
    };
    let reader = SqliteEvidenceAnalysisStore::connect(
        &fixture.url(),
        scope.authority.clone(),
        serde_json::from_value(json!([
            {"backend": sources["request.completed"]},
            {"backend": sources["flaggo.decision.received"]}
        ]))
        .unwrap(),
    )
    .await
    .unwrap();
    let query = |sql: &str| EvidenceQueryRequest {
        profile: reader.query_capabilities().profile.into(),
        sql: sql.into(),
        limits: read_limits(),
    };
    let discovery = reader.discover(&scope, read_limits()).await.unwrap();
    assert_eq!(discovery.sources, [receipt_source(), completed.clone()]);
    assert!(!discovery.truncated);
    let mut limits = read_limits();
    limits.max_rows = NonZeroU32::new(1).unwrap();
    limits.max_bytes = serde_json::to_vec(&discovery.sources[0]).unwrap().len();
    assert!(reader.discover(&scope, limits).await.unwrap().truncated);
    limits.max_bytes -= 1;
    assert!(matches!(
        reader.discover(&scope, limits).await,
        Err(ReadError::Store(EvidenceStoreError::QueryLimit("byte")))
    ));
    limits.timeout = Duration::ZERO;
    assert!(matches!(
        reader.discover(&scope, limits).await,
        Err(ReadError::Store(EvidenceStoreError::QueryLimit("time")))
    ));
    let rows = reader.query(&scope, query("SELECT contract_name, service_version, trace_id, span_id, resource_json, decision_id, first_inbox_unix_nano FROM observations ORDER BY observation_sequence")).await.unwrap().rows;
    assert_eq!(rows.len(), 3);
    let text = |s: &str| EvidenceValue::Text { value: s.into() };
    assert_eq!(rows[0]["contract_name"], text("timeoutMs"));
    assert_eq!(
        rows[0]["trace_id"],
        text("01010101010101010101010101010101")
    );
    assert_eq!(rows[0]["span_id"], text("0202020202020202"));
    assert_eq!(rows[0]["service_version"], text("A"));
    assert_ne!(rows[0]["resource_json"], EvidenceValue::Null {});
    assert_eq!(rows[1]["decision_id"], EvidenceValue::Null {});
    assert_eq!(rows[1]["contract_name"], EvidenceValue::Null {});
    assert_eq!(rows[2]["service_version"], EvidenceValue::Null {});
    assert_eq!(rows[2]["trace_id"], EvidenceValue::Null {});
    let count = query("SELECT count(*) AS n FROM observations");
    assert_eq!(
        reader.query(&scope, count.clone()).await.unwrap().rows[0]["n"],
        EvidenceValue::Int64 { value: 3 }
    );
    let mut filtered = scope.clone();
    filtered.source = Some(completed);
    filtered.release = Some("A".into());
    assert_eq!(
        reader.query(&filtered, count.clone()).await.unwrap().rows[0]["n"],
        EvidenceValue::Int64 { value: 1 }
    );
    filtered.target = Some(serde_json::from_value(corpus["targets"]["T1"].clone()).unwrap());
    assert!(
        reader
            .discover(&filtered, read_limits())
            .await
            .unwrap()
            .sources
            .is_empty()
    );
    filtered.source = None;
    assert_eq!(
        reader
            .discover(&filtered, read_limits())
            .await
            .unwrap()
            .sources,
        [receipt_source()]
    );
    let mut denied = scope.clone();
    denied.source = Some(serde_json::from_value(sources["private.completed"].clone()).unwrap());
    let mut other = scope.clone();
    other.authority.environment = "prod".into();
    for invalid in [denied, other] {
        assert!(matches!(
            reader.discover(&invalid, read_limits()).await,
            Err(ReadError::Denied)
        ));
        assert!(matches!(
            reader.query(&invalid, count.clone()).await,
            Err(ReadError::Denied)
        ));
    }
    reader.close().await;
    assert!(matches!(
        reader.discover(&scope, read_limits()).await,
        Err(ReadError::Store(EvidenceStoreError::Unavailable { .. }))
    ));
    fixture.close().await;
}

#[tokio::test]
async fn exact_receipt_clocks_survive_replays_quiet_periods_and_restart() {
    let fixture = Fixture::new().await;
    let corpus = telemetry_corpus();
    let activity = &corpus["activity"];
    let epoch: u64 = activity["epochUnixNano"].as_str().unwrap().parse().unwrap();
    let nanos = |hour: u64| epoch + hour * 3_600_000_000_000;
    let authority = authority("local", "sender", "test");
    let mut events = activity["receipts"].as_array().unwrap().iter().peekable();
    for pass in activity["passes"].as_array().unwrap() {
        let hour = pass["hour"].as_u64().unwrap();
        let writer = SqliteEvidenceStore::connect(&fixture.url()).await.unwrap();
        let worker = EvidenceMaterializer::new(
            fixture.inbox.clone(),
            writer.clone(),
            NonZeroU16::new(20).unwrap(),
        )
        .await
        .unwrap();
        while let Some(event) = events.next_if(|e| e["inboxHour"].as_u64().unwrap() <= hour) {
            let received = nanos(event["inboxHour"].as_u64().unwrap());
            *fixture.clock.current.lock().unwrap() =
                DateTime::from_timestamp_nanos(received.try_into().unwrap());
            let target = &corpus["targets"][event["target"].as_str().unwrap()];
            let mut record = valid_decision_log();
            record.time_unix_nano = event["eventHour"].as_u64().map(nanos).unwrap_or(0);
            record.observed_time_unix_nano = if record.time_unix_nano == 0 {
                received
            } else {
                0
            };
            let id = format!(
                "{:x}",
                Sha256::digest(event["id"].as_str().unwrap().as_bytes())
            );
            for attr in &mut record.attributes {
                match attr.key.as_str() {
                    "flaggo.decision.id" => {
                        *attr =
                            string_kv(&attr.key, &format!("01956fd2-bc5d-4ad9-8e4b-{}", &id[..12]))
                    }
                    "flaggo.contract.name" => {
                        *attr = string_kv(
                            &attr.key,
                            event["contractName"]
                                .as_str()
                                .unwrap_or(target["contractName"].as_str().unwrap()),
                        )
                    }
                    "flaggo.contract.digest" => {
                        *attr = string_kv(&attr.key, target["contractDigest"].as_str().unwrap())
                    }
                    _ => {}
                }
            }
            let mut resource = resource_for(
                "local",
                "sender",
                event["environment"].as_str().unwrap_or("test"),
            );
            if let Some(release) = event["release"].as_str() {
                resource
                    .attributes
                    .push(string_kv("service.version", release));
            }
            let request = ExportLogsServiceRequest {
                resource_logs: vec![ResourceLogs {
                    resource: Some(resource),
                    scope_logs: vec![ScopeLogs {
                        scope: Some(scope("@flaggo/sdk")),
                        log_records: vec![record],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            };
            fixture
                .append_backend(serde_json::to_vec(&request).unwrap())
                .await;
        }
        if hour != 49 {
            worker.run_once().await.unwrap();
            assert_eq!(worker.run_once().await.unwrap().batches_read, 0);
        }
        writer.close().await;
        let reader = SqliteEvidenceAnalysisStore::connect(
            &fixture.url(),
            authority.clone(),
            vec![SourceGrant::Backend(receipt_source())],
        )
        .await
        .unwrap();
        for (name, target) in corpus["targets"].as_object().unwrap() {
            let target = serde_json::from_value(target.clone()).unwrap();
            let seen = reader
                .last_seen_unix_nano(&authority, &target, read_limits())
                .await
                .unwrap();
            if let Some(expected) = pass["lastSeenHour"][name].as_u64() {
                assert_eq!(seen, Some(nanos(expected)), "{name} at {hour}");
            }
            let active = seen.is_some_and(|time| {
                time <= nanos(hour) && nanos(hour) - time < 24 * 3_600_000_000_000
            });
            assert_eq!(
                active,
                pass["active"].as_array().unwrap().contains(&json!(name)),
                "{name} at {hour}"
            );
        }
        reader.close().await;
    }
    assert!(events.next().is_none());
    assert_eq!(fixture.store.inspect().await.unwrap().conflict_count, 1);
    fixture.close().await;
}

struct Fixture {
    _directory: TempDir,
    inbox: SqliteRawOtlpInbox,
    store: SqliteEvidenceStore,
    clock: Arc<TestClock>,
}

impl Fixture {
    fn url(&self) -> String {
        format!(
            "sqlite://{}",
            self._directory.path().join("telemetry.db").display()
        )
    }

    async fn append_backend(&self, payload: Vec<u8>) {
        use flaggo_raw_otlp_inbox::{OtlpAuthorizationEnvelope, ReportedSource};
        let scopes = ["test", "prod"]
            .into_iter()
            .map(|env| {
                flaggo_contract::ResourceScope::new("local".into(), "sender".into(), env.into())
                    .unwrap()
            })
            .collect();
        let envelope = OtlpAuthorizationEnvelope::classified(
            "collector".into(),
            scopes,
            ReportedSource::BackendReported,
        )
        .unwrap();
        self.inbox
            .append(NewRawOtlpBatch::new(
                OtlpSignal::Logs,
                OtlpWireEncoding::ProtobufJson,
                OtlpTransportCompression::Identity,
                DEFAULT_OTLP_PROFILE_VERSION.parse().unwrap(),
                payload,
                envelope,
            ))
            .await
            .unwrap();
    }

    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let database_url = format!(
            "sqlite://{}",
            directory.path().join("telemetry.db").display()
        );
        let clock = Arc::new(TestClock::new(Utc::now()));
        let inbox = SqliteRawOtlpInbox::connect_with_clock(
            &database_url,
            RawOtlpInboxLimits::default(),
            clock.clone(),
        )
        .await
        .unwrap();
        let store = SqliteEvidenceStore::connect(&database_url).await.unwrap();
        Self {
            _directory: directory,
            inbox,
            store,
            clock,
        }
    }

    async fn append_logs(&self, encoding: OtlpWireEncoding, records: Vec<LogRecord>) {
        let request = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(resource()),
                scope_logs: vec![
                    ScopeLogs {
                        scope: Some(scope("@flaggo/sdk")),
                        log_records: records
                            .iter()
                            .filter(|record| record.event_name == "flaggo.decision.received")
                            .cloned()
                            .collect(),
                        schema_url: "https://flaggo.dev/sdk".to_owned(),
                    },
                    ScopeLogs {
                        scope: Some(scope("demo.logs")),
                        log_records: records
                            .into_iter()
                            .filter(|record| record.event_name != "flaggo.decision.received")
                            .collect(),
                        schema_url: String::new(),
                    },
                ],
                schema_url: "https://opentelemetry.io/schemas/1.30.0".to_owned(),
            }],
        };
        self.append(OtlpSignal::Logs, encoding, &request).await;
    }

    async fn append_mixed_authority_logs(&self, encoding: OtlpWireEncoding) {
        let scope_logs = |record| ScopeLogs {
            scope: Some(scope("demo.logs")),
            log_records: vec![record],
            schema_url: String::new(),
        };
        let request = ExportLogsServiceRequest {
            resource_logs: vec![
                ResourceLogs {
                    resource: Some(resource_for("local", "test-app", "test-env")),
                    scope_logs: vec![scope_logs(application_log())],
                    schema_url: String::new(),
                },
                ResourceLogs {
                    resource: Some(resource_for("acme", "test-app", "test-env")),
                    scope_logs: vec![scope_logs(application_log())],
                    schema_url: String::new(),
                },
                ResourceLogs {
                    resource: Some(Resource {
                        attributes: vec![
                            string_kv("service.name", "test-app"),
                            string_kv("deployment.environment.name", "test-env"),
                        ],
                        ..Default::default()
                    }),
                    scope_logs: vec![scope_logs(application_log())],
                    schema_url: String::new(),
                },
            ],
        };
        self.append(OtlpSignal::Logs, encoding, &request).await;
    }

    async fn append_metrics(&self, encoding: OtlpWireEncoding, metrics: Vec<Metric>) {
        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(resource()),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(scope("demo.metrics")),
                    metrics,
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        };
        self.append(OtlpSignal::Metrics, encoding, &request).await;
    }

    async fn append_traces(&self, encoding: OtlpWireEncoding) {
        self.append_traces_with_times(encoding, 100, 200, 150).await;
    }

    async fn append_timestamp_less_signals(&self, encoding: OtlpWireEncoding) {
        let mut log = application_log();
        log.time_unix_nano = 0;
        log.observed_time_unix_nano = 0;
        self.append_logs(encoding, vec![log]).await;

        let mut metric = gauge_metric(1);
        let Some(metric::Data::Gauge(gauge)) = metric.data.as_mut() else {
            unreachable!("gauge metric helper must produce gauge data");
        };
        gauge.data_points[0].start_time_unix_nano = 0;
        gauge.data_points[0].time_unix_nano = 0;
        self.append_metrics(encoding, vec![metric]).await;
        self.append_traces_with_times(encoding, 0, 0, 0).await;
    }

    async fn append_traces_with_times(
        &self,
        encoding: OtlpWireEncoding,
        start_time_unix_nano: u64,
        end_time_unix_nano: u64,
        event_time_unix_nano: u64,
    ) {
        let mut span = test_span(vec![string_kv("worker.id", "worker-1")]);
        span.start_time_unix_nano = start_time_unix_nano;
        span.end_time_unix_nano = end_time_unix_nano;
        span.events = vec![span::Event {
            time_unix_nano: event_time_unix_nano,
            name: "demo.event".to_owned(),
            attributes: vec![string_kv("event.kind", "test")],
            ..Default::default()
        }];
        self.append_trace_spans(encoding, vec![span]).await;
    }

    async fn append_trace_spans(&self, encoding: OtlpWireEncoding, spans: Vec<Span>) {
        let request = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(resource()),
                scope_spans: vec![ScopeSpans {
                    scope: Some(scope("demo.traces")),
                    spans,
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        };
        self.append(OtlpSignal::Traces, encoding, &request).await;
    }

    async fn append<T: Message + serde::Serialize>(
        &self,
        signal: OtlpSignal,
        encoding: OtlpWireEncoding,
        request: &T,
    ) {
        let payload = match encoding {
            OtlpWireEncoding::Protobuf => request.encode_to_vec(),
            OtlpWireEncoding::ProtobufJson => serde_json::to_vec(request).unwrap(),
        };
        self.inbox
            .append(NewRawOtlpBatch::new(
                signal,
                encoding,
                OtlpTransportCompression::Identity,
                OtlpProfileVersion::from_str(DEFAULT_OTLP_PROFILE_VERSION).unwrap(),
                payload,
                test_authorization(),
            ))
            .await
            .unwrap();
    }

    async fn append_raw(&self, signal: OtlpSignal, payload: &[u8]) {
        self.inbox
            .append(NewRawOtlpBatch::new(
                signal,
                OtlpWireEncoding::ProtobufJson,
                OtlpTransportCompression::Identity,
                OtlpProfileVersion::from_str(DEFAULT_OTLP_PROFILE_VERSION).unwrap(),
                payload.to_vec(),
                test_authorization(),
            ))
            .await
            .unwrap();
    }

    async fn close(&self) {
        self.inbox.close().await;
        self.store.close().await;
    }
}

struct TestClock {
    current: Mutex<DateTime<Utc>>,
}

fn test_authorization() -> flaggo_raw_otlp_inbox::OtlpAuthorizationEnvelope {
    flaggo_raw_otlp_inbox::OtlpAuthorizationEnvelope::new(
        "trusted-test".into(),
        ["local", "acme"]
            .into_iter()
            .map(|tenant| {
                flaggo_contract::ResourceScope::new(
                    tenant.into(),
                    "test-app".into(),
                    "test-env".into(),
                )
                .unwrap()
            })
            .collect(),
    )
    .unwrap()
}

fn scoped_raw(payload: &[u8]) -> Vec<u8> {
    let mut value: serde_json::Value = serde_json::from_slice(payload).unwrap();
    value.as_object_mut().unwrap().values_mut().next().unwrap()[0]["resource"] =
        serde_json::to_value(resource()).unwrap();
    serde_json::to_vec(&value).unwrap()
}

#[tokio::test]
async fn replay_rechecks_authorization_without_trusting_resource_claims() {
    let fixture = Fixture::new().await;
    fixture
        .append_logs(OtlpWireEncoding::ProtobufJson, vec![application_log()])
        .await;
    let mut batches = fixture
        .inbox
        .read_after(None, NonZeroU16::new(1).unwrap())
        .await
        .unwrap();
    let batch = &mut batches[0];
    assert_eq!(decode_batch(batch).candidate_count(), 1);
    batch.authorization = Some(
        flaggo_raw_otlp_inbox::OtlpAuthorizationEnvelope::new("other-producer".into(), vec![])
            .unwrap(),
    );
    for authorization in [batch.authorization.take(), None] {
        batch.authorization = authorization;
        let decoded = decode_batch(batch);
        assert_eq!(decoded.candidate_count(), 0);
        assert_eq!(decoded.diagnostics[0].code, "otlp.authorization_failed");
    }
    fixture.close().await;
}

impl TestClock {
    fn new(current: DateTime<Utc>) -> Self {
        Self {
            current: Mutex::new(current),
        }
    }

    fn advance(&self, duration: TimeDelta) {
        let mut current = self.current.lock().expect("test clock lock");
        *current += duration;
    }
}

impl InboxClock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        *self.current.lock().expect("test clock lock")
    }
}

fn resource() -> Resource {
    resource_for("local", "test-app", "test-env")
}

fn resource_for(tenant: &str, application: &str, environment: &str) -> Resource {
    Resource {
        attributes: vec![
            string_kv("flaggo.tenant", tenant),
            string_kv("flaggo.application", application),
            string_kv("flaggo.environment", environment),
            string_kv("service.name", application),
            string_kv("deployment.environment.name", environment),
        ],
        ..Default::default()
    }
}

fn scope(name: &str) -> InstrumentationScope {
    InstrumentationScope {
        name: name.to_owned(),
        version: "1.0.0".to_owned(),
        attributes: vec![string_kv("scope.region", "west")],
        ..Default::default()
    }
}

fn application_log() -> LogRecord {
    LogRecord {
        time_unix_nano: 1_000,
        observed_time_unix_nano: 1_001,
        event_name: "demo.latency".to_owned(),
        body: Some(AnyValue {
            value: Some(any_value::Value::KvlistValue(
                opentelemetry_proto::tonic::common::v1::KeyValueList {
                    values: vec![
                        string_kv("duplicate", "first"),
                        string_kv("duplicate", "second"),
                        KeyValue {
                            key: "array".to_owned(),
                            value: Some(AnyValue {
                                value: Some(any_value::Value::ArrayValue(
                                    opentelemetry_proto::tonic::common::v1::ArrayValue {
                                        values: vec![
                                            AnyValue {
                                                value: Some(any_value::Value::IntValue(i64::MIN)),
                                            },
                                            AnyValue {
                                                value: Some(any_value::Value::DoubleValue(-0.0)),
                                            },
                                            AnyValue {
                                                value: Some(any_value::Value::BytesValue(vec![
                                                    0, 255,
                                                ])),
                                            },
                                        ],
                                    },
                                )),
                            }),
                            ..Default::default()
                        },
                    ],
                },
            )),
        }),
        attributes: vec![string_kv("worker.id", "worker-1")],
        ..Default::default()
    }
}

fn test_span(attributes: Vec<KeyValue>) -> Span {
    Span {
        trace_id: vec![1; 16],
        span_id: vec![2; 8],
        name: "demo.operation".to_owned(),
        start_time_unix_nano: 100,
        end_time_unix_nano: 200,
        attributes,
        ..Default::default()
    }
}

fn valid_decision_log() -> LogRecord {
    let result = "4";
    LogRecord {
        time_unix_nano: 900,
        observed_time_unix_nano: 901,
        event_name: "flaggo.decision.received".to_owned(),
        attributes: vec![
            string_kv("flaggo.signal", "decision.received"),
            string_kv("flaggo.decision.id", "01956fd2-bc5d-4ad9-8e4b-2a5db5b55511"),
            string_kv("flaggo.contract.name", "demo.contract"),
            string_kv("flaggo.contract.digest", CONTRACT_DIGEST_ONE),
            string_kv(
                "flaggo.executable.digest",
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
            string_kv("flaggo.result.json", result),
            string_kv(
                "flaggo.result.hash",
                &format!("sha256:{:x}", Sha256::digest(result.as_bytes())),
            ),
            string_kv("flaggo.evaluation.source", "default"),
            string_kv("flaggo.input.attributes.json", r#"{"workerId":"worker-1"}"#),
        ],
        ..Default::default()
    }
}

fn uncorrelated_application_log() -> LogRecord {
    LogRecord {
        time_unix_nano: 1_002,
        observed_time_unix_nano: 1_003,
        event_name: "demo.latency".to_owned(),
        body: Some(AnyValue {
            value: Some(any_value::Value::StringValue(
                "missing correlation".to_owned(),
            )),
        }),
        ..Default::default()
    }
}

fn malformed_decision_log() -> LogRecord {
    LogRecord {
        time_unix_nano: 902,
        event_name: "flaggo.decision.received".to_owned(),
        attributes: vec![string_kv("flaggo.signal", "decision.received")],
        ..Default::default()
    }
}

fn all_metric_shapes() -> Vec<Metric> {
    vec![
        gauge_metric(1),
        Metric {
            name: "demo.sum".to_owned(),
            unit: "1".to_owned(),
            data: Some(metric::Data::Sum(Sum {
                data_points: vec![number_point(2)],
                aggregation_temporality: 2,
                is_monotonic: true,
            })),
            ..Default::default()
        },
        Metric {
            name: "demo.histogram".to_owned(),
            unit: "ms".to_owned(),
            data: Some(metric::Data::Histogram(Histogram {
                data_points: vec![HistogramDataPoint {
                    attributes: vec![string_kv("worker.id", "worker-1")],
                    start_time_unix_nano: 100,
                    time_unix_nano: 200,
                    count: 1,
                    sum: Some(-0.0),
                    bucket_counts: vec![0, 1],
                    explicit_bounds: vec![10.0],
                    min: Some(f64::NEG_INFINITY),
                    max: Some(f64::INFINITY),
                    ..Default::default()
                }],
                aggregation_temporality: 1,
            })),
            ..Default::default()
        },
        Metric {
            name: "demo.exponential".to_owned(),
            unit: "ms".to_owned(),
            data: Some(metric::Data::ExponentialHistogram(
                ExponentialHistogram {
                    data_points: vec![ExponentialHistogramDataPoint {
                        attributes: vec![string_kv("worker.id", "worker-1")],
                        start_time_unix_nano: 100,
                        time_unix_nano: 200,
                        count: 1,
                        sum: Some(1.0),
                        positive: Some(
                            opentelemetry_proto::tonic::metrics::v1::exponential_histogram_data_point::Buckets {
                                offset: 0,
                                bucket_counts: vec![1],
                            },
                        ),
                        ..Default::default()
                    }],
                    aggregation_temporality: 2,
                },
            )),
            ..Default::default()
        },
        Metric {
            name: "demo.summary".to_owned(),
            unit: "ms".to_owned(),
            data: Some(metric::Data::Summary(Summary {
                data_points: vec![SummaryDataPoint {
                    attributes: vec![string_kv("worker.id", "worker-1")],
                    start_time_unix_nano: 100,
                    time_unix_nano: 200,
                    count: 1,
                    sum: 1.0,
                    quantile_values: vec![
                        opentelemetry_proto::tonic::metrics::v1::summary_data_point::ValueAtQuantile {
                            quantile: 0.5,
                            value: 1.0,
                        },
                    ],
                    ..Default::default()
                }],
            })),
            ..Default::default()
        },
    ]
}

fn gauge_metric(value: i64) -> Metric {
    Metric {
        name: "demo.load".to_owned(),
        unit: "1".to_owned(),
        data: Some(metric::Data::Gauge(Gauge {
            data_points: vec![number_point(value)],
        })),
        ..Default::default()
    }
}

fn number_point(value: i64) -> NumberDataPoint {
    NumberDataPoint {
        attributes: vec![string_kv("worker.id", "worker-1")],
        start_time_unix_nano: 100,
        time_unix_nano: 200,
        value: Some(number_data_point::Value::AsInt(value)),
        ..Default::default()
    }
}

fn string_kv(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.to_owned())),
        }),
        ..Default::default()
    }
}

fn authority(tenant: &str, application: &str, environment: &str) -> AuthorityScope {
    AuthorityScope::new(
        tenant.to_owned(),
        application.to_owned(),
        environment.to_owned(),
    )
    .unwrap()
}
