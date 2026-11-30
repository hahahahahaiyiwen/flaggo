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
    EVIDENCE_RESULT_FORMAT, EVIDENCE_VALUE_FORMAT, EvidenceAnalysisStore, EvidenceColumn,
    EvidenceQueryCapabilities, EvidenceQueryRequest, EvidenceQueryResult, EvidenceQueryScope,
    EvidenceRelation, EvidenceRelationColumn, EvidenceSourceSelector, EvidenceStoreError,
    EvidenceValue, EvidenceValueKind,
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
        profile: "flaggo.evidence.sqlite/v1",
        result_format: EVIDENCE_RESULT_FORMAT,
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
}

struct QueryCancellation(Arc<AtomicBool>);

impl Drop for QueryCancellation {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl SqliteEvidenceAnalysisStore {
    pub async fn connect(database_url: &str) -> Result<Self, EvidenceStoreError> {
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
        Ok(Self { pool })
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}

#[async_trait]
impl EvidenceAnalysisStore for SqliteEvidenceAnalysisStore {
    fn query_capabilities(&self) -> EvidenceQueryCapabilities {
        SQLITE_EVIDENCE_QUERY_CAPABILITIES
    }

    async fn query(
        &self,
        scope: &EvidenceQueryScope,
        request: EvidenceQueryRequest,
    ) -> Result<EvidenceQueryResult, EvidenceStoreError> {
        validate_scope(scope)?;
        if request.profile != SQLITE_EVIDENCE_QUERY_CAPABILITIES.profile {
            return Err(EvidenceStoreError::InvalidQuery(format!(
                "unsupported evidence query profile '{}'; supported profile is '{}'",
                request.profile, SQLITE_EVIDENCE_QUERY_CAPABILITIES.profile
            )));
        }
        if request.limits.max_bytes == 0 {
            return Err(EvidenceStoreError::InvalidQuery(
                "max_bytes must be greater than zero".to_owned(),
            ));
        }
        let normalized_sql = validate_sql(&request.sql)?;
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
                       CAST(payload_json AS TEXT) AS payload_json, source_class, bound_contract_name
                FROM evidence_observations
                WHERE tenant = ",
        );
        builder
            .push_bind(&scope.authority.tenant)
            .push(" AND application = ")
            .push_bind(&scope.authority.application)
            .push(" AND environment = ")
            .push_bind(&scope.authority.environment)
            .push(" AND (contract_digest IS NULL OR contract_digest = ")
            .push_bind(&scope.contract_digest)
            .push(") AND (source_class IN ('legacy-unknown','backend-reported') OR (source_class = 'browser-reported' AND bound_contract_name = ")
            .push_bind(&scope.contract_name)
            .push(" AND contract_digest IS NOT NULL)) AND (");
        for (index, source) in scope.sources.iter().enumerate() {
            if index > 0 {
                builder.push(" OR ");
            }
            push_source(&mut builder, source);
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
            .push(&normalized_sql)
            .push(") AS analysis_result LIMIT ")
            .push_bind(i64::from(request.limits.max_rows.get()) + 1);

        let query = builder.build();
        let started = Instant::now();
        let timeout = request.limits.timeout;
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
            let mut observation_ids = BTreeSet::new();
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
                if rows.len() >= request.limits.max_rows.get() as usize {
                    truncated = true;
                    break;
                }
                let decoded = decode_row(&row)?;
                if let Some(EvidenceValue::Text { value }) = decoded.get("observation_id")
                    && is_digest(value)
                {
                    observation_ids.insert(value.clone());
                }
                result_bytes = result_bytes
                    .checked_add(
                        serde_json::to_vec(&decoded)
                            .expect("JSON values must serialize")
                            .len(),
                    )
                    .ok_or(EvidenceStoreError::QueryLimit("byte"))?;
                if result_bytes > request.limits.max_bytes {
                    return Err(EvidenceStoreError::QueryLimit("byte"));
                }
                rows.push(decoded);
            }
            Ok(EvidenceQueryResult {
                profile: request.profile.clone(),
                normalized_sql: normalized_sql.clone(),
                columns,
                rows,
                observation_ids: observation_ids.into_iter().collect(),
                result_bytes,
                truncated,
            })
        };
        tokio::time::timeout(request.limits.timeout, future)
            .await
            .map_err(|_| EvidenceStoreError::QueryLimit("time"))?
    }
}

fn validate_scope(scope: &EvidenceQueryScope) -> Result<(), EvidenceStoreError> {
    // Query the exact accepted contract name, including the historical final-LF
    // spelling. Browser bindings have a stricter admission rule; never trim here.
    if !flaggo_contract::validation::is_decision_name(&scope.contract_name) {
        return Err(EvidenceStoreError::InvalidQuery(
            "invalid contract name".into(),
        ));
    }
    if scope.sources.is_empty() {
        return Err(EvidenceStoreError::InvalidQuery(
            "at least one contract evidence source is required".to_owned(),
        ));
    }
    if !is_digest(&scope.contract_digest) {
        return Err(EvidenceStoreError::InvalidQuery(
            "contract digest must be a lowercase sha256 digest".to_owned(),
        ));
    }
    Ok(())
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
