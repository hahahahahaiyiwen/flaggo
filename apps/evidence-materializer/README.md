# Evidence Materializer

**Role:** implemented asynchronous background worker.

Evidence Materializer is the composition root that turns retained OTLP export
requests into query-ready observations. It reads the Raw OTLP Inbox forward
through one global checkpoint, decodes and routes individual signals, and
transactionally writes Evidence Store projections. Producing versions are
recorded as provenance without replaying completed inbox batches after an
upgrade.

The shared implementation lives in `flaggo-evidence-materialization` without
SQLite dependencies. This app supplies local adapters and process lifecycle.

Existing schema-5 evidence databases require `--migrate-v5-to-v6` before opening
with this worker. No replay or reclassification is performed. See
[receiver-attested evidence](../../modules/evidence-store/README.md#receiver-attested-evidence)
for exact browser record binding, class-specific identity and query semantics.

The canonical cross-app lifecycle is documented in
[Application boundaries and lifecycle](../../docs/design/architecture/APP_BOUNDARIES.md).

## Responsibilities

- Read pending Raw OTLP Inbox batches in receipt order.
- Decompose OTLP Resources and signal items.
- Derive declared tenant, application, and environment from required
  `flaggo.*` Resource attributes.
- Recognize built-in Flaggo protocol observations.
- Fetch and durably cache the current contract catalog when configured.
- Compile ordinary application-telemetry routes from that catalog.
- Derive logical observation identity and canonical content digests.
- Deduplicate exact repeats and record conflicting content explicitly.
- Atomically commit each processed batch page's observations, inbox provenance,
  diagnostics, conflicts, and forward checkpoint.
- Persist each validated catalog update independently from batch projection.
- Emit structured lifecycle, committed-page, catalog, backlog, freshness, and
  fatal-failure telemetry.

## Boundaries

Materialized numeric attributes use JSON numbers: OTel `int64` values retain
their exact signed integer value and declared type, while finite doubles retain
their numeric value and exact bit representation. Genuine strings, including
`"0"`, remain strings. Non-finite doubles retain their bits without a numeric
`value`; they must not be interpreted as zero. Integer metric points, exemplars,
histogram counts and buckets also use JSON numbers. Timestamp and identity
metadata retain their existing representation.

This is an Evidence Store projection, not a rewrite of the raw OTLP inbox.
SQL `json_extract` returns native numbers for numeric attributes, so zero and
positive-value comparisons do not require casts. JSON consumers must preserve
64-bit integer precision rather than coercing all numbers to doubles.
Decoder, identity and projection versions distinguish the new representation;
no in-place conversion of retained run databases is performed.

Evidence Materializer does not:

- accept or acknowledge OTLP requests;
- delete or retain Raw OTLP Inbox batches;
- revisit completed batches when the contract catalog changes;
- eagerly associate reusable observations with contracts;
- correlate decisions and outcomes or decide whether telemetry is usable
  learning evidence;
- generate executable candidates; or
- validate or activate executables.

Catalog unavailability retains the last valid durable catalog. With no catalog,
the worker still recognizes supported built-in Flaggo observations and uses an
empty route map for ordinary application telemetry.

Catalog activation and batch projection are separate durable writes. A catalog
may be cached while the forward checkpoint remains unchanged; the next batch
transaction applies the currently active catalog and advances the checkpoint
only with its complete projection.

## State and dependencies

| Boundary | Access | Purpose |
| --- | --- | --- |
| Raw OTLP Inbox | Read only | Consume retained pending export requests after the checkpoint |
| Evidence Store | Owner and writer | Observations, materialization provenance, diagnostics, conflicts, checkpoint, and catalog cache |
| Contract Service catalog API | Optional read | Refresh current application-telemetry routes with ETag validation |

The Raw OTLP Inbox and Evidence Store currently share one SQLite database URL,
but they retain separate schemas and owners. Starting a materializer explicitly
compares and replaces the durable projection claim. Only the current epoch may
commit projections or catalog updates. Each new projection checks its expected
previous checkpoint in the same transaction. An older worker fails closed and
exits when it observes a fence conflict.

This is ordered ownership replacement, not a time-expiring distributed lease.
No worker-clock assumption, hosted lease duration or automatic failover policy
is introduced. Schema 5 adds ownership metadata without rewriting observations,
catalog bytes or checkpoints. Schema 6 adds source class and bound contract name;
existing observations remain legacy-unknown without a bound name, rehash or replay.
Stop writers, back up the database, then run each migration from its source version:

```powershell
$env:FLAGGO_DATABASE_URL = "<existing SQLite URL>"
cargo run -p flaggo-evidence-materializer -- --migrate-v4-to-v5
cargo run -p flaggo-evidence-materializer -- --migrate-v5-to-v6
```

## Execution model

The architecture diagram represents this app as a diamond because it is
poll-driven background work rather than a request-serving API. The node is a
conceptual worker boundary, not a promise that all future deployments use one
process. The current persistence contract nevertheless requires one active
materializer for each database.

The process exposes operational state through service telemetry rather than an
HTTP health endpoint. `flaggo.service.started` and
`flaggo.materializer.page.committed` include checkpoint, pending-batch count,
oldest pending age, newest evidence time, and evidence freshness.

## Operational observability

The worker uses instrumentation scope `flaggo.evidence-materializer`. Every
poll emits a `flaggo.materializer.page` root span with an idle, success, or
failure outcome. Catalog refreshes use a separate client span. Bounded metrics
cover page attempts and duration, pending work, oldest pending age, evidence
freshness, and materialized item outcomes.

Structured console logging is always enabled. Logs, metrics, and traces export
as OTLP/HTTP binary Protobuf only when standard
`OTEL_EXPORTER_OTLP_*_ENDPOINT` configuration is present. Exporter failure
cannot alter checkpoint or Evidence Store commits.

## Configuration

| Environment variable | Meaning |
| --- | --- |
| `FLAGGO_DATABASE_URL` | Shared SQLx SQLite database URL; defaults to `sqlite://flaggo.db` |
| `FLAGGO_CONTRACT_CATALOG_URL` | Optional Contract Service current-catalog endpoint |
| `FLAGGO_MATERIALIZER_POLL_INTERVAL_MS` | Inbox polling interval; defaults to 250 ms |
| `FLAGGO_MATERIALIZER_CATALOG_INTERVAL_SECONDS` | Catalog refresh interval; defaults to 30 seconds |

## Run

From the repository root:

```powershell
cargo run --locked --bin flaggo-evidence-materializer
```

## Verify

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

## Related documents

- [Evidence and learning](../../docs/design/architecture/EVIDENCE.md)
- [Domain and store modules](../../modules/README.md)
- [Contract Service](../contract-service/README.md)
- [OTel Ingestion](../otel-ingestion/README.md)
- [Internal service observability](../../docs/design/architecture/OBSERVABILITY.md)
