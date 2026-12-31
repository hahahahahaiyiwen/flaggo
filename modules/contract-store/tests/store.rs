use flaggo_contract::{ContractResourceId, DecisionContract, digests, strict_json};
use flaggo_contract_store::{
    AcceptedContractVersion, ContractStoreError, ContractStoreWriteResult,
    SqliteContractVersionStore, timestamp,
};
use flaggo_decision::{
    ActiveExecutable, ActiveExecutableReader, Cancellation, DecisionError, DecisionRuntime,
    StoreReadError,
};
use flaggo_expression::ExpressionCompiler;
use serde_json::json;
use sqlx::{Row, sqlite::SqliteConnectOptions};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

async fn fixture() -> (
    tempfile::TempDir,
    SqliteContractVersionStore,
    sqlx::SqlitePool,
) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.db");
    let store =
        SqliteContractVersionStore::open(&path, Some(Arc::new(ExpressionCompiler::default())))
            .await
            .unwrap();
    let pool = sqlx::SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap();
    (directory, store, pool)
}

fn version(default: i64) -> AcceptedContractVersion {
    let contract: DecisionContract = strict_json::deserialize(
        &serde_json::to_vec(&json!({
            "authority":{"tenant":"local","application":"parity","environment":"test"},
            "name":"store.parity","expression_syntax":"flaggo.cel/v1",
            "attributes":[{"name":"x","schema":{"type":"integer","description":"original"}}],
            "result":{"schema":{"type":"integer"},"default":default},
            "authoredExecutable":{"rules":[{"name":"r","when":{"expression":" attributes.x>=1 "},
                "return":{"expression":"attributes.x + 2"}}]}
        }))
        .unwrap(),
    )
    .unwrap();
    AcceptedContractVersion {
        contract_digest: digests::contract_digest(&contract, Some(&ExpressionCompiler::default()))
            .unwrap(),
        accepted_at: timestamp::parse_exact("2026-03-01T12:00:00.1234567+02:00").unwrap(),
        contract,
    }
}

fn resource() -> ContractResourceId {
    ContractResourceId::try_from(&version(99).contract).unwrap()
}

#[tokio::test]
async fn intent_and_all_accepted_versions_survive_reopening_without_a_current_pointer() {
    let (directory, store, pool) = fixture().await;
    store.initialize(None).await.unwrap();
    let scope = resource().scope;
    let intent = "  Improve success  ";
    store
        .replace_objective(&scope, Some(intent), None)
        .await
        .unwrap();
    store.put(&version(1), None).await.unwrap();
    store.put(&version(2), None).await.unwrap();
    store.close().await;
    pool.close().await;

    let reopened = SqliteContractVersionStore::open(directory.path().join("state.db"), None)
        .await
        .unwrap();
    reopened.initialize(None).await.unwrap();
    assert_eq!(
        reopened.objective(&scope, None).await.unwrap().as_deref(),
        Some(intent)
    );
    assert_eq!(
        reopened
            .catalog(&scope, 2, None, None)
            .await
            .unwrap()
            .versions
            .len(),
        2
    );
    assert!(
        reopened
            .get_current(&resource(), None)
            .await
            .unwrap()
            .is_none()
    );
    reopened
        .replace_objective(&scope, None, None)
        .await
        .unwrap();
    assert_eq!(reopened.objective(&scope, None).await.unwrap(), None);
    reopened.close().await;
}

#[tokio::test]
async fn immutable_canonical_versions_persist_with_exact_timestamps_and_schema() {
    let (directory, store, pool) = fixture().await;
    assert!(!store.is_available(None).await.unwrap());
    store.initialize(None).await.unwrap();
    store.initialize(None).await.unwrap();
    let first = version(99);
    assert_eq!(
        store.put(&first, None).await.unwrap(),
        ContractStoreWriteResult::Created
    );
    let stored_bytes: Vec<u8> =
        sqlx::query_scalar("SELECT contract_json FROM decision_contract_versions")
            .fetch_one(&pool)
            .await
            .unwrap();
    let decoded = flaggo_contract_store::artifacts::decode_persisted_contract(
        &resource().resource_key().unwrap(),
        &first.contract_digest,
        &stored_bytes,
    )
    .unwrap();
    assert_eq!(strict_json::serialize(&decoded).unwrap(), stored_bytes);
    let mut duplicate = first.clone();
    duplicate.accepted_at = timestamp::parse_exact("2026-03-02T10:00:00.0000000Z").unwrap();
    duplicate.contract.attributes[0]
        .as_mut()
        .unwrap()
        .schema
        .description = Some("changed".into());
    assert_eq!(
        store.put(&duplicate, None).await.unwrap(),
        ContractStoreWriteResult::Existing
    );
    assert_eq!(
        stored_bytes,
        sqlx::query_scalar::<_, Vec<u8>>("SELECT contract_json FROM decision_contract_versions")
            .fetch_one(&pool)
            .await
            .unwrap()
    );
    let persisted_time: String =
        sqlx::query_scalar("SELECT accepted_at FROM decision_contract_versions")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(persisted_time, "2026-03-01T10:00:00.1234567+00:00");
    store.close().await;
    let restarted = SqliteContractVersionStore::open(directory.path().join("state.db"), None)
        .await
        .unwrap();
    let stored = restarted
        .get(&resource(), &first.contract_digest, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.accepted_at, first.accepted_at);
    assert_eq!(
        stored.contract.authored_executable.as_ref().unwrap().rules[0]
            .as_ref()
            .unwrap()
            .when,
        flaggo_contract::RuleWhen::Expression("attributes.x >= 1".into())
    );
    assert_eq!(
        digests::contract_digest(&stored.contract, None).unwrap(),
        first.contract_digest
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "wal"
    );
    restarted.close().await;
    pool.close().await;
}

#[tokio::test]
async fn concurrent_same_name_publications_are_independent_across_scopes() {
    let (_directory, store, pool) = fixture().await;
    store.initialize(None).await.unwrap();
    let first = version(99);
    let mut second = first.clone();
    second.contract.authority.tenant = Some("other".into());
    second.contract_digest =
        digests::contract_digest(&second.contract, Some(&ExpressionCompiler::default())).unwrap();
    let (left, right) = tokio::join!(store.put(&first, None), store.put(&second, None));
    let outcomes = [left, right];
    assert_eq!(
        outcomes
            .iter()
            .filter(|result| matches!(result, Ok(ContractStoreWriteResult::Created)))
            .count(),
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM decision_contract_versions")
            .fetch_one(&pool)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM decision_contract_resources")
            .fetch_one(&pool)
            .await
            .unwrap(),
        2
    );
    store.close().await;
    pool.close().await;
}

#[tokio::test]
async fn history_cursor_matches_tied_timestamp_order_and_missing_selection_is_atomic() {
    let (_directory, store, pool) = fixture().await;
    store.initialize(None).await.unwrap();
    let versions = [version(1), version(2), version(3)];
    for version in &versions {
        store.put(version, None).await.unwrap();
    }
    assert!(
        store
            .get_current(&resource(), None)
            .await
            .unwrap()
            .is_none()
    );
    store
        .set_current(&resource(), &versions[0].contract_digest, None)
        .await
        .unwrap();
    let missing = format!("sha256:{}", "0".repeat(64));
    assert!(matches!(
        store.set_current(&resource(), &missing, None).await,
        Err(ContractStoreError::NotFound { .. })
    ));
    assert_eq!(
        store
            .get_current(&resource(), None)
            .await
            .unwrap()
            .unwrap()
            .contract_digest,
        versions[0].contract_digest
    );
    let first = store.list(&resource(), 2, None, None).await.unwrap();
    let second = store
        .list(&resource(), 2, first.next_cursor.as_deref(), None)
        .await
        .unwrap();
    assert_eq!(first.versions.len(), 2);
    assert_eq!(second.versions.len(), 1);
    assert!(second.next_cursor.is_none());
    let mut expected: Vec<_> = versions
        .iter()
        .map(|version| version.contract_digest.clone())
        .collect();
    expected.sort_by(|left, right| right.cmp(left));
    assert_eq!(
        first
            .versions
            .iter()
            .chain(&second.versions)
            .map(|version| version.contract_digest.clone())
            .collect::<Vec<_>>(),
        expected
    );
    let scope = resource().scope;
    let page = store.catalog(&scope, 1, None, None).await.unwrap();
    let cursor = page.next_cursor.as_deref().unwrap();
    let rest = store.catalog(&scope, 2, Some(cursor), None).await.unwrap();
    assert!(rest.next_cursor.is_none());
    assert_eq!(
        page.versions
            .iter()
            .chain(&rest.versions)
            .map(|v| &v.contract_digest)
            .collect::<Vec<_>>(),
        expected.iter().rev().collect::<Vec<_>>()
    );
    let mut foreign = scope.clone();
    foreign.environment = "other".into();
    assert!(
        store
            .catalog(&foreign, 1, Some(cursor), None)
            .await
            .is_err()
    );
    store.close().await;
    pool.close().await;
}

#[tokio::test]
async fn catalog_continues_within_a_name_then_crosses_to_the_next_name() {
    let (_directory, store, pool) = fixture().await;
    store.initialize(None).await.unwrap();
    let scope = resource().scope;
    let mut expected = Vec::new();
    for name in ["alpha", "beta"] {
        let mut digests = Vec::new();
        for default in 1..=3 {
            let mut item = version(default);
            item.contract.name = name.into();
            item.contract_digest =
                digests::contract_digest(&item.contract, Some(&ExpressionCompiler::default()))
                    .unwrap();
            store.put(&item, None).await.unwrap();
            digests.push(item.contract_digest);
        }
        digests.sort();
        expected.extend(digests);
    }

    let mut cursor = None;
    for chunk in expected.chunks(2) {
        let page = store
            .catalog(&scope, 2, cursor.as_deref(), None)
            .await
            .unwrap();
        assert!(page.versions.iter().map(|v| &v.contract_digest).eq(chunk));
        cursor = page.next_cursor;
    }
    assert!(cursor.is_none());
    store.close().await;
    pool.close().await;
}

#[tokio::test]
async fn rejected_and_cancelled_writes_do_not_claim_a_name() {
    let (_directory, store, pool) = fixture().await;
    store.initialize(None).await.unwrap();
    let mut bad = version(99);
    bad.contract_digest = format!("sha256:{}", "0".repeat(64));
    assert!(matches!(
        store.put(&bad, None).await,
        Err(ContractStoreError::InvalidArgument { .. })
    ));
    let cancel = Arc::new(AtomicBool::new(true));
    assert!(matches!(
        store.put(&version(99), Some(cancel)).await,
        Err(ContractStoreError::Cancelled)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM decision_contract_resources")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    store.close().await;
    pool.close().await;
}

#[tokio::test]
async fn concurrent_current_updates_serialize_without_snapshot_upgrade_failures() {
    let (_directory, store, pool) = fixture().await;
    store.initialize(None).await.unwrap();
    let first = version(1);
    let second = version(2);
    store.put(&first, None).await.unwrap();
    store.put(&second, None).await.unwrap();
    let resource = resource();
    for _ in 0..16 {
        let (left, right) = tokio::join!(
            store.set_current(&resource, &first.contract_digest, None),
            store.set_current(&resource, &second.contract_digest, None),
        );
        left.unwrap();
        right.unwrap();
        let current = store.get_current(&resource, None).await.unwrap().unwrap();
        assert!(
            [
                first.contract_digest.as_str(),
                second.contract_digest.as_str()
            ]
            .contains(&current.contract_digest.as_str())
        );
    }
    store.close().await;
    pool.close().await;
}

#[tokio::test]
async fn cancellation_during_writer_contention_preserves_owner_intent() {
    let (_directory, store, pool) = fixture().await;
    store.initialize(None).await.unwrap();
    let scope = resource().scope;
    store
        .replace_objective(&scope, Some("original"), None)
        .await
        .unwrap();
    for change in [Some("replacement"), None] {
        let blocker = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = {
            let store = store.clone();
            let scope = scope.clone();
            let cancel = Arc::clone(&cancel);
            tokio::spawn(async move { store.replace_objective(&scope, change, Some(cancel)).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        cancel.store(true, Ordering::Release);
        blocker.rollback().await.unwrap();
        assert!(matches!(
            worker.await.unwrap(),
            Err(ContractStoreError::Cancelled)
        ));
        assert_eq!(
            store.objective(&scope, None).await.unwrap().as_deref(),
            Some("original")
        );
    }
    store.close().await;
    pool.close().await;
}

#[tokio::test]
async fn cancellation_while_waiting_for_a_writer_rolls_back_the_later_claim() {
    let (_directory, store, pool) = fixture().await;
    store.initialize(None).await.unwrap();
    let blocker = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = {
        let store = store.clone();
        let cancel = Arc::clone(&cancel);
        tokio::spawn(async move { store.put(&version(99), Some(cancel)).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    cancel.store(true, Ordering::Release);
    blocker.rollback().await.unwrap();
    assert!(matches!(
        worker.await.unwrap(),
        Err(ContractStoreError::Cancelled)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM decision_contract_resources")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    store.close().await;
    pool.close().await;
}

struct NoActive;
impl ActiveExecutableReader for NoActive {
    async fn get_active(
        &self,
        _: &str,
        _: Cancellation,
    ) -> Result<Option<Arc<ActiveExecutable>>, StoreReadError> {
        Ok(None)
    }
}

#[tokio::test]
async fn runtime_reader_distinguishes_stored_integrity_from_native_json_and_scope_errors() {
    let (_directory, store, pool) = fixture().await;
    store.initialize(None).await.unwrap();
    let version = version(99);
    store.put(&version, None).await.unwrap();
    let runtime = DecisionRuntime::new(store.clone(), NoActive);
    let input = strict_json::deserialize(br#"{"attributes":{"_random":0.5}}"#).unwrap();
    assert!(matches!(
        runtime
            .decide(&resource(), &version.contract_digest, &input, None)
            .await,
        Err(DecisionError::ActiveExecutableNotFound(_))
    ));
    let bytes: Vec<u8> = sqlx::query_scalar("SELECT contract_json FROM decision_contract_versions")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut changed = strict_json::deserialize::<DecisionContract>(&bytes).unwrap();
    changed.name = "wrong.name".into();
    sqlx::query("UPDATE decision_contract_versions SET contract_json=?")
        .bind(strict_json::serialize(&changed).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        runtime
            .decide(&resource(), &version.contract_digest, &input, None)
            .await,
        Err(DecisionError::Integrity { .. })
    ));
    assert_shared_contract_error(&store, &pool, &version.contract_digest).await;
    sqlx::query("UPDATE decision_contract_versions SET contract_json=?")
        .bind(b"{".as_slice())
        .execute(&pool)
        .await
        .unwrap();
    let error = runtime
        .decide(&resource(), &version.contract_digest, &input, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        DecisionError::Store(StoreReadError::Native(_))
    ));
    assert_eq!(error.telemetry_classification(), ("failure", "internal"));
    assert_shared_contract_error(&store, &pool, &version.contract_digest).await;
    changed.name = version.contract.name;
    changed.authority.tenant = Some(" ".into());
    sqlx::query("UPDATE decision_contract_versions SET contract_json=?")
        .bind(strict_json::serialize(&changed).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let error = runtime
        .decide(&resource(), &version.contract_digest, &input, None)
        .await
        .unwrap_err();
    assert!(matches!(error, DecisionError::Integrity { .. }));
    assert_eq!(error.telemetry_classification(), ("failure", "integrity"));
    assert_shared_contract_error(&store, &pool, &version.contract_digest).await;
    let overflow = String::from_utf8(bytes.clone()).unwrap().replace(
        "\"type\":\"integer\"",
        "\"type\":\"integer\",\"minimum\":1e400",
    );
    sqlx::query("UPDATE decision_contract_versions SET contract_json=?")
        .bind(overflow.into_bytes())
        .execute(&pool)
        .await
        .unwrap();
    let error = runtime
        .decide(&resource(), &version.contract_digest, &input, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        DecisionError::Store(StoreReadError::InvalidArgument(_))
    ));
    assert_eq!(error.telemetry_classification(), ("invalid", "validation"));
    assert_shared_contract_error(&store, &pool, &version.contract_digest).await;
    let mut changed: DecisionContract = strict_json::deserialize(&bytes).unwrap();
    changed.result.default = json!(98).into();
    sqlx::query("UPDATE decision_contract_versions SET contract_json=?")
        .bind(strict_json::serialize(&changed).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        runtime
            .decide(&resource(), &version.contract_digest, &input, None)
            .await,
        Err(DecisionError::Integrity { .. })
    ));
    assert_shared_contract_error(&store, &pool, &version.contract_digest).await;
    store.close().await;
    pool.close().await;
}

async fn assert_shared_contract_error(
    store: &SqliteContractVersionStore,
    pool: &sqlx::SqlitePool,
    digest: &str,
) {
    let bytes: Vec<u8> = sqlx::query_scalar("SELECT contract_json FROM decision_contract_versions")
        .fetch_one(pool)
        .await
        .unwrap();
    let shared = flaggo_contract_store::artifacts::decode_persisted_contract(
        &resource().resource_key().unwrap(),
        digest,
        &bytes,
    )
    .unwrap_err();
    let adapter = store.get(&resource(), digest, None).await.unwrap_err();
    assert_eq!(
        std::mem::discriminant(&shared),
        std::mem::discriminant(&adapter)
    );
    assert_eq!(shared.to_string(), adapter.to_string());
}

#[tokio::test]
async fn schema_validation_preserves_other_components_and_does_not_rewrite_versions() {
    let (_directory, store, pool) = fixture().await;
    store.initialize(None).await.unwrap();
    sqlx::query("INSERT INTO flaggo_schema_versions VALUES('executable-store', 5)")
        .execute(&pool)
        .await
        .unwrap();
    store.put(&version(99), None).await.unwrap();
    let before = sqlx::query("SELECT accepted_at, contract_json FROM decision_contract_versions")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE flaggo_schema_versions SET version=99 WHERE component='contract-store'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!store.is_available(None).await.unwrap());
    assert!(matches!(
        store.initialize(None).await,
        Err(ContractStoreError::UnsupportedSchema(99))
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT version FROM flaggo_schema_versions WHERE component='executable-store'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        5
    );
    let after = sqlx::query("SELECT accepted_at, contract_json FROM decision_contract_versions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        before.get::<String, _>("accepted_at"),
        after.get::<String, _>("accepted_at")
    );
    assert_eq!(
        before.get::<Vec<u8>, _>("contract_json"),
        after.get::<Vec<u8>, _>("contract_json")
    );
    store.close().await;
    pool.close().await;
}

#[test]
fn timestamp_boundaries_match_100_nanosecond_datetimeoffset() {
    let time = timestamp::parse_exact("2026-03-01T12:00:00.1234567+02:00").unwrap();
    assert_eq!(
        timestamp::format_exact(time).unwrap(),
        "2026-03-01T10:00:00.1234567+00:00"
    );
    assert!(timestamp::parse_exact("2026-03-01T10:00:00.1234567Z").is_ok());
    for invalid in [
        "0000-01-01T00:00:00.0000000Z",
        "2026-03-01T10:00:00.12345678Z",
        "2026-03-01T10:00:60.0000000Z",
        "2026-03-01T10:00:00.0000000+14:01",
        "0001-01-01T00:00:00.0000000+14:00",
    ] {
        assert!(timestamp::parse_exact(invalid).is_err(), "{invalid}");
    }
}
