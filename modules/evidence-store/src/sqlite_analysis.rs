use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use futures_util::TryStreamExt;
use sqlparser::{
    ast::{Expr, ObjectName, Statement, Visit, Visitor},
    dialect::SQLiteDialect,
    parser::Parser,
};
use sqlx::{
    AssertSqlSafe, Column, Executor, QueryBuilder, Row, SqlSafeStr, Sqlite, SqlitePool,
    Statement as SqlxStatement, TypeInfo, ValueRef,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteRow, SqliteSynchronous},
};

use crate::{
    AuthorityScope, EVIDENCE_VALUE_FORMAT, EvidenceColumn, EvidenceQueryCapabilities,
    EvidenceQueryLimits, EvidenceQueryRequest, EvidenceQueryResult, EvidenceRelation,
    EvidenceRelationColumn, EvidenceSignal, EvidenceSourceSelector, EvidenceStoreError,
    EvidenceValue, EvidenceValueKind,
    telemetry::{
        Discovery, ExactTarget, RESULT_FORMAT, ReadError, SourceGrant, TelemetryAnalysisStore,
        TelemetryQueryScope,
    },
};

const COMPONENT_NAME: &str = "evidence-store";
use crate::sqlite::SCHEMA_VERSION;
const RELATIONS: &[EvidenceRelation] = &[EvidenceRelation {
    name: "observations",
    columns: &[
        relation_column("observation_sequence", "INTEGER"),
        relation_column("observation_id", "TEXT"),
        relation_column("logical_source_id", "TEXT"),
        relation_column("content_digest", "TEXT"),
        relation_column("signal_type", "TEXT"),
        relation_column("instrumentation_scope", "TEXT"),
        relation_column("signal_name", "TEXT"),
        relation_column("metric_kind", "TEXT"),
        relation_column("metric_unit", "TEXT"),
        relation_column("parent_span_name", "TEXT"),
        relation_column("observed_at_unix_nano", "TEXT"),
        relation_column("observed_time_source", "TEXT"),
        relation_column("protocol_kind", "TEXT"),
        relation_column("decision_id", "TEXT"),
        relation_column("contract_digest", "TEXT"),
        relation_column("payload_json", "TEXT"),
        relation_column("source_class", "TEXT"),
        relation_column("bound_contract_name", "TEXT"),
        relation_column("contract_name", "TEXT"),
        relation_column("service_version", "TEXT"),
        relation_column("resource_json", "TEXT"),
        relation_column("trace_id", "TEXT"),
        relation_column("span_id", "TEXT"),
        relation_column("first_inbox_unix_nano", "TEXT"),
    ],
}];

const fn relation_column(name: &'static str, data_type: &'static str) -> EvidenceRelationColumn {
    EvidenceRelationColumn {
        name,
        data_type: Some(data_type),
        kind: if matches!(data_type.as_bytes(), b"INTEGER") {
            EvidenceValueKind::Int64
        } else {
            EvidenceValueKind::Text
        },
        nullable: None,
    }
}
const SAFE_FUNCTIONS: &[&str] = &[
    "abs",
    "avg",
    "coalesce",
    "count",
    "json_extract",
    "json_type",
    "lower",
    "length",
    "max",
    "min",
    "nullif",
    "round",
    "sum",
    "total",
    "upper",
];
pub const SQLITE_EVIDENCE_QUERY_CAPABILITIES: EvidenceQueryCapabilities =
    EvidenceQueryCapabilities {
        dialect: "sqlite",
        profile: "flaggo.telemetry.sqlite/v1",
        result_format: RESULT_FORMAT,
        value_format: EVIDENCE_VALUE_FORMAT,
        statements: &["SELECT", "WITH (non-recursive)"],
        relations: RELATIONS,
        features: &[
            "aggregation",
            "arithmetic",
            "CASE expressions",
            "grouping",
            "JSON extraction",
            "named CTEs",
            "ordering",
        ],
        functions: SAFE_FUNCTIONS,
        semantics: &[
            "Live committed reads; no cycle snapshot or complete aggregate lineage.",
            "projectedObservationIds contains digest-shaped text values explicitly projected as observation_id; it is not proof of identity, existence or input lineage.",
            "SQLite arithmetic, overflow, NULL, collation and JSON extraction semantics; no cross-dialect SQL promise.",
            "observed_at_unix_nano is unsigned decimal TEXT to preserve the entire OTLP u64 range; order numerically by length then text, or explicitly cast only after bounding to int64.",
            "SQLite boolean expressions return int64; payload_json and JSON objects/arrays extracted by SQLite remain text, never guessed JSON cells.",
            "Binary results are rejected. SQLite may turn NaN into NULL; exact original OTLP double bits remain available in payload_json.",
            "maxRowBytes bounds the sum of serialized tagged row object bytes; artifact metadata is separately reported in resultBytes.",
        ],
    };

#[derive(Clone)]
pub struct SqliteEvidenceAnalysisStore {
    pool: SqlitePool,
    authority: AuthorityScope,
    grants: Vec<SourceGrant>,
}

struct Page<T> {
    columns: Vec<EvidenceColumn>,
    rows: Vec<T>,
    result_bytes: usize,
    truncated: bool,
}

struct QueryCancellation(Arc<AtomicBool>);

impl Drop for QueryCancellation {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl SqliteEvidenceAnalysisStore {
    pub async fn connect(
        database_url: &str,
        authority: AuthorityScope,
        grants: Vec<SourceGrant>,
    ) -> Result<Self, EvidenceStoreError> {
        for grant in &grants {
            validate_selector(grant.source())?;
            if let SourceGrant::Browser { target, .. } = grant {
                validate_target(target)?;
            }
        }
        let options = SqliteConnectOptions::from_str(database_url)
            .map_err(EvidenceStoreError::unavailable)?
            .create_if_missing(false)
            .read_only(true)
            .foreign_keys(true)
            .synchronous(SqliteSynchronous::Full);
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .after_connect(|connection, _| {
                Box::pin(async move {
                    sqlx::query("PRAGMA query_only = ON")
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .after_release(|connection, _| {
                Box::pin(async move {
                    connection.lock_handle().await?.remove_progress_handler();
                    Ok(true)
                })
            })
            .connect_with(options)
            .await
            .map_err(EvidenceStoreError::unavailable)?;
        let found: Option<i64> =
            sqlx::query_scalar("SELECT version FROM flaggo_schema_versions WHERE component = ?")
                .bind(COMPONENT_NAME)
                .fetch_optional(&pool)
                .await
                .map_err(EvidenceStoreError::unavailable)?;
        if found != Some(SCHEMA_VERSION) {
            pool.close().await;
            return Err(EvidenceStoreError::UnsupportedSchemaVersion {
                component: COMPONENT_NAME,
                found: found.unwrap_or_default(),
                expected: SCHEMA_VERSION,
            });
        }
        Ok(Self {
            pool,
            authority,
            grants,
        })
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}

#[async_trait]
impl TelemetryAnalysisStore for SqliteEvidenceAnalysisStore {
    fn query_capabilities(&self) -> EvidenceQueryCapabilities {
        SQLITE_EVIDENCE_QUERY_CAPABILITIES
    }

    async fn discover(
        &self,
        scope: &TelemetryQueryScope,
        limits: EvidenceQueryLimits,
    ) -> Result<Discovery, ReadError> {
        let page = self.read(scope, limits,
            "SELECT DISTINCT signal_type, instrumentation_scope, signal_name, metric_kind, metric_unit, parent_span_name
             FROM observations ORDER BY 1,2,3,4,5,6", decode_source).await?;
        Ok(Discovery {
            sources: page.rows,
            truncated: page.truncated,
        })
    }

    async fn last_seen_unix_nano(
        &self,
        authority: &AuthorityScope,
        target: &ExactTarget,
        limits: EvidenceQueryLimits,
    ) -> Result<Option<u64>, ReadError> {
        let scope = TelemetryQueryScope {
            authority: authority.clone(),
            target: Some(target.clone()),
            release: None,
            source: Some(EvidenceSourceSelector {
                signal: EvidenceSignal::Log,
                instrumentation_scope: "@flaggo/sdk".into(),
                signal_name: "flaggo.decision.received".into(),
                metric_kind: None,
                metric_unit: None,
                parent_span_name: None,
            }),
        };
        // SQLite saturates oversized unsigned event times at i64::MAX, above every accepted inbox time.
        let page = self.read(&scope, limits,
            "SELECT MAX(MIN(CAST(observed_at_unix_nano AS INTEGER), CAST(first_inbox_unix_nano AS INTEGER)))
             FROM observations WHERE protocol_kind = 'decision.received' AND decision_id IS NOT NULL
               AND observed_time_source = 'log.time_unix_nano' AND observed_at_unix_nano <> '0'",
            |row| row.try_get::<Option<i64>,_>(0).map_err(EvidenceStoreError::unavailable)).await?;
        page.rows[0]
            .map(|ns| {
                u64::try_from(ns).map_err(|_| {
                    EvidenceStoreError::CorruptData("negative activity timestamp".into()).into()
                })
            })
            .transpose()
    }

    async fn query(
        &self,
        scope: &TelemetryQueryScope,
        request: EvidenceQueryRequest,
    ) -> Result<EvidenceQueryResult, ReadError> {
        if request.profile != SQLITE_EVIDENCE_QUERY_CAPABILITIES.profile {
            return Err(EvidenceStoreError::InvalidQuery(format!(
                "unsupported evidence query profile '{}'; supported profile is '{}'",
                request.profile, SQLITE_EVIDENCE_QUERY_CAPABILITIES.profile
            ))
            .into());
        }
        let normalized_sql = validate_sql(&request.sql)?;
        let page = self
            .read(scope, request.limits, &normalized_sql, decode_row)
            .await?;
        let observation_ids = page
            .rows
            .iter()
            .filter_map(|row| match row.get("observation_id") {
                Some(EvidenceValue::Text { value }) if is_digest(value) => Some(value.clone()),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        Ok(EvidenceQueryResult {
            profile: request.profile,
            normalized_sql,
            columns: page.columns,
            rows: page.rows,
            observation_ids: observation_ids.into_iter().collect(),
            result_bytes: page.result_bytes,
            truncated: page.truncated,
        })
    }
}

impl SqliteEvidenceAnalysisStore {
    async fn read<T: serde::Serialize>(
        &self,
        scope: &TelemetryQueryScope,
        limits: EvidenceQueryLimits,
        normalized_sql: &str,
        decode: fn(&SqliteRow) -> Result<T, EvidenceStoreError>,
    ) -> Result<Page<T>, ReadError> {
        if self.authority != scope.authority {
            return Err(ReadError::Denied);
        }
        if let Some(target) = &scope.target {
            validate_target(target)?;
        }
        if let Some(source) = &scope.source {
            validate_selector(source)?;
        }
        if limits.max_bytes == 0 || scope.release.as_deref() == Some("") {
            return Err(EvidenceStoreError::InvalidQuery(
                "positive byte budget and nonempty release required".to_owned(),
            )
            .into());
        }
        if limits.timeout.is_zero() {
            return Err(EvidenceStoreError::QueryLimit("time").into());
        }
        let mut builder = QueryBuilder::<Sqlite>::new(
            "WITH observations AS (
                SELECT observation_sequence,
                       observation_id,
                       logical_source_id,
                       content_digest,
                       signal_type,
                       instrumentation_scope,
                       signal_name,
                       metric_kind,
                       metric_unit,
                       parent_span_name,
                       observed_at_unix_nano,
                       observed_time_source,
                       protocol_kind,
                       decision_id,
                       contract_digest,
                       CAST(payload_json AS TEXT) AS payload_json, source_class, bound_contract_name,
                       contract_name, service_version,
                       json_extract(CAST(payload_json AS TEXT), '$.resource') AS resource_json,
                       NULLIF(coalesce(json_extract(CAST(payload_json AS TEXT), '$.signal.payload.traceId'),
                                       json_extract(CAST(payload_json AS TEXT), '$.signal.payload.parentSpan.traceId')), '') AS trace_id,
                       NULLIF(coalesce(json_extract(CAST(payload_json AS TEXT), '$.signal.payload.spanId'),
                                       json_extract(CAST(payload_json AS TEXT), '$.signal.payload.parentSpan.spanId')), '') AS span_id,
                       first_inbox_unix_nano
                FROM main.evidence_observations
                WHERE tenant = ",
        );
        builder
            .push_bind(&scope.authority.tenant)
            .push(" AND application = ")
            .push_bind(&scope.authority.application)
            .push(" AND environment = ")
            .push_bind(&scope.authority.environment);
        if let Some(target) = &scope.target {
            builder
                .push(" AND contract_name = ")
                .push_bind(&target.contract_name)
                .push(" AND contract_digest = ")
                .push_bind(&target.contract_digest);
        }
        if let Some(release) = &scope.release {
            builder.push(" AND service_version = ").push_bind(release);
        }
        let mut allowed = false;
        for grant in &self.grants {
            if scope
                .source
                .as_ref()
                .is_some_and(|source| source != grant.source())
            {
                continue;
            }
            if let SourceGrant::Browser { target, .. } = grant
                && scope.target.as_ref().is_some_and(|filter| filter != target)
            {
                continue;
            }
            builder.push(if allowed { " OR (" } else { " AND ((" });
            allowed = true;
            push_source(&mut builder, grant.source());
            match grant {
                SourceGrant::Backend(_) => builder.push(" AND source_class = 'backend-reported'"),
                SourceGrant::Legacy(_) => builder.push(" AND source_class = 'legacy-unknown'"),
                SourceGrant::Browser { target, .. } => builder
                    .push(" AND source_class = 'browser-reported' AND bound_contract_name = ")
                    .push_bind(&target.contract_name)
                    .push(" AND contract_digest = ")
                    .push_bind(&target.contract_digest),
            };
            builder.push(")");
        }
        if !allowed {
            return Err(ReadError::Denied);
        }
        builder.push("))");
        // Prepare the original projection: a subquery wrapper can silently rename duplicates.
        let metadata_sql = if let Some(ctes) = normalized_sql.strip_prefix("WITH ") {
            format!("{}, {ctes}", builder.sql().as_str())
        } else {
            format!("{} {normalized_sql}", builder.sql().as_str())
        };
        builder
            .push(" SELECT * FROM (")
            .push(normalized_sql)
            .push(") AS analysis_result LIMIT ")
            .push_bind(i64::from(limits.max_rows.get()) + 1);

        let query = builder.build();
        let started = Instant::now();
        let timeout = limits.timeout;
        let cancellation = QueryCancellation(Arc::new(AtomicBool::new(false)));
        let cancelled = cancellation.0.clone();
        let future = async {
            let mut connection = self
                .pool
                .acquire()
                .await
                .map_err(EvidenceStoreError::unavailable)?;
            connection
                .lock_handle()
                .await
                .map_err(EvidenceStoreError::unavailable)?
                .set_progress_handler(1_000, move || {
                    !cancelled.load(Ordering::Relaxed) && started.elapsed() < timeout
                });
            // Unlike describe(), prepare() neither steps rows nor infers expression types.
            let statement = (&mut *connection)
                .prepare(AssertSqlSafe(metadata_sql).into_sql_str())
                .await
                .map_err(EvidenceStoreError::unavailable)?;
            let mut names = BTreeSet::new();
            let mut columns = Vec::with_capacity(statement.columns().len());
            for column in statement.columns() {
                if !names.insert(column.name().to_ascii_lowercase()) {
                    return Err(EvidenceStoreError::InvalidQuery(format!(
                        "duplicate output column name '{}'; use unique aliases",
                        column.name()
                    )));
                }
                columns.push(EvidenceColumn {
                    name: column.name().to_owned(),
                    kind: match column.type_info().name() {
                        "INTEGER" => EvidenceValueKind::Int64,
                        "REAL" => EvidenceValueKind::Float64,
                        "TEXT" => EvidenceValueKind::Text,
                        _ => EvidenceValueKind::Variant,
                    },
                    nullable: None,
                    data_type: (!column.type_info().is_null())
                        .then(|| column.type_info().name().to_owned()),
                });
            }
            let mut stream = query.fetch(&mut *connection);
            let mut rows = Vec::new();
            let mut result_bytes = 0usize;
            let mut truncated = false;
            while let Some(row) = stream.try_next().await.map_err(|error| {
                if started.elapsed() >= timeout
                    && error
                        .as_database_error()
                        .is_some_and(|database| database.code().as_deref() == Some("9"))
                {
                    EvidenceStoreError::QueryLimit("time")
                } else {
                    EvidenceStoreError::unavailable(error)
                }
            })? {
                if rows.len() >= limits.max_rows.get() as usize {
                    truncated = true;
                    break;
                }
                let decoded = decode(&row)?;
                result_bytes = result_bytes
                    .checked_add(
                        serde_json::to_vec(&decoded)
                            .expect("JSON values must serialize")
                            .len(),
                    )
                    .ok_or(EvidenceStoreError::QueryLimit("byte"))?;
                if result_bytes > limits.max_bytes {
                    return Err(EvidenceStoreError::QueryLimit("byte"));
                }
                rows.push(decoded);
            }
            Ok(Page {
                columns,
                rows,
                result_bytes,
                truncated,
            })
        };
        Ok(tokio::time::timeout(timeout, future)
            .await
            .map_err(|_| EvidenceStoreError::QueryLimit("time"))??)
    }
}

fn validate_target(target: &ExactTarget) -> Result<(), EvidenceStoreError> {
    if !crate::is_authority_identifier(&target.contract_name) || !is_digest(&target.contract_digest)
    {
        return Err(EvidenceStoreError::InvalidQuery(
            "invalid exact target".into(),
        ));
    }
    Ok(())
}

fn validate_selector(selector: &EvidenceSourceSelector) -> Result<(), EvidenceStoreError> {
    crate::policy::validate_source(selector)
        .map_err(|_| EvidenceStoreError::InvalidQuery("invalid source selector".into()))
}

fn decode_source(row: &SqliteRow) -> Result<EvidenceSourceSelector, EvidenceStoreError> {
    let signal = row
        .try_get::<&str, _>(0)
        .map_err(EvidenceStoreError::unavailable)?;
    Ok(EvidenceSourceSelector {
        signal: EvidenceSignal::from_storage(signal)
            .ok_or_else(|| EvidenceStoreError::CorruptData("invalid signal".into()))?,
        instrumentation_scope: row.try_get(1).map_err(EvidenceStoreError::unavailable)?,
        signal_name: row.try_get(2).map_err(EvidenceStoreError::unavailable)?,
        metric_kind: row.try_get(3).map_err(EvidenceStoreError::unavailable)?,
        metric_unit: row.try_get(4).map_err(EvidenceStoreError::unavailable)?,
        parent_span_name: row.try_get(5).map_err(EvidenceStoreError::unavailable)?,
    })
}

fn is_digest(value: &str) -> bool {
    value.len() == 71
        && value.starts_with("sha256:")
        && value[7..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn validate_sql(sql: &str) -> Result<String, EvidenceStoreError> {
    if sql.trim().is_empty() {
        return Err(EvidenceStoreError::InvalidQuery(
            "SQL must not be empty".to_owned(),
        ));
    }
    let statements = Parser::parse_sql(&SQLiteDialect {}, sql)
        .map_err(|error| EvidenceStoreError::InvalidQuery(error.to_string()))?;
    let [statement] = statements.as_slice() else {
        return Err(EvidenceStoreError::InvalidQuery(
            "exactly one query is required".to_owned(),
        ));
    };
    let Statement::Query(query) = statement else {
        return Err(EvidenceStoreError::InvalidQuery(
            "only SELECT or WITH queries are allowed".to_owned(),
        ));
    };
    let mut allowed_relations: BTreeSet<_> = RELATIONS
        .iter()
        .map(|relation| relation.name.to_owned())
        .collect();
    if let Some(with) = &query.with {
        if with.recursive {
            return Err(EvidenceStoreError::InvalidQuery(
                "recursive common table expressions are not allowed".to_owned(),
            ));
        }
        for cte in &with.cte_tables {
            let name = cte.alias.name.value.to_ascii_lowercase();
            if !allowed_relations.insert(name) {
                return Err(EvidenceStoreError::InvalidQuery(
                    "common table expression names must be unique and cannot shadow observations"
                        .to_owned(),
                ));
            }
        }
    }
    let mut validator = ReadOnlyVisitor { allowed_relations };
    if let ControlFlow::Break(message) = statement.visit(&mut validator) {
        return Err(EvidenceStoreError::InvalidQuery(message));
    }
    Ok(statement.to_string())
}

struct ReadOnlyVisitor {
    allowed_relations: BTreeSet<String>,
}

impl Visitor for ReadOnlyVisitor {
    type Break = String;

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<Self::Break> {
        let name = relation.to_string().to_ascii_lowercase();
        if self.allowed_relations.contains(&name) {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(format!(
                "relation '{name}' is not available; query the observations view"
            ))
        }
    }

    fn pre_visit_expr(&mut self, expression: &Expr) -> ControlFlow<Self::Break> {
        if let Expr::Function(function) = expression {
            let name = function.name.to_string().to_ascii_lowercase();
            if !SAFE_FUNCTIONS.contains(&name.as_str()) {
                return ControlFlow::Break(format!("function '{name}' is not allowed"));
            }
        }
        ControlFlow::Continue(())
    }
}

fn push_source(builder: &mut QueryBuilder<Sqlite>, source: &EvidenceSourceSelector) {
    builder
        .push("(signal_type = ")
        .push_bind(source.signal.as_str())
        .push(" AND instrumentation_scope = ")
        .push_bind(&source.instrumentation_scope)
        .push(" AND signal_name = ")
        .push_bind(&source.signal_name);
    push_optional(builder, "metric_kind", source.metric_kind.as_deref());
    push_optional(builder, "metric_unit", source.metric_unit.as_deref());
    push_optional(
        builder,
        "parent_span_name",
        source.parent_span_name.as_deref(),
    );
    builder.push(")");
}

fn push_optional(builder: &mut QueryBuilder<Sqlite>, column: &str, value: Option<&str>) {
    builder.push(" AND ").push(column);
    if let Some(value) = value {
        builder.push(" = ").push_bind(value);
    } else {
        builder.push(" IS NULL");
    }
}

fn decode_row(row: &SqliteRow) -> Result<BTreeMap<String, EvidenceValue>, EvidenceStoreError> {
    let mut decoded = BTreeMap::new();
    for (index, column) in row.columns().iter().enumerate() {
        let raw = row
            .try_get_raw(index)
            .map_err(EvidenceStoreError::unavailable)?;
        let value = if raw.is_null() {
            EvidenceValue::Null {}
        } else {
            match raw.type_info().name() {
                "INTEGER" => EvidenceValue::Int64 {
                    value: row
                        .try_get::<i64, _>(index)
                        .map_err(EvidenceStoreError::unavailable)?,
                },
                "REAL" => EvidenceValue::Float64 {
                    bits: row
                        .try_get::<f64, _>(index)
                        .map_err(EvidenceStoreError::unavailable)?
                        .to_bits(),
                },
                "TEXT" => EvidenceValue::Text {
                    value: row
                        .try_get::<String, _>(index)
                        .map_err(EvidenceStoreError::unavailable)?,
                },
                "BLOB" => {
                    return Err(EvidenceStoreError::InvalidQuery(
                        "binary query results are not supported; select text or numeric values"
                            .to_owned(),
                    ));
                }
                data_type => {
                    return Err(EvidenceStoreError::CorruptData(format!(
                        "unsupported SQLite result type '{data_type}'"
                    )));
                }
            }
        };
        decoded.insert(column.name().to_owned(), value);
    }
    Ok(decoded)
}
