# Evidence Materializer

**Role:** implemented asynchronous background worker.

Evidence Materializer is the composition root that turns retained OTLP export
requests into query-ready observations. It reads the Raw OTLP Inbox forward
through one global checkpoint, decodes individual signals, and
transactionally writes Evidence Store projections. Producing versions are
recorded as provenance without replaying completed inbox batches after an
upgrade.

The shared implementation lives in `flaggo-evidence-materialization` without
SQLite dependencies. This app supplies local adapters and process lifecycle.

Use a fresh schema-7 Evidence Store. Older stores are rejected, not migrated:
projection time cannot reconstruct first inbox receipt time. See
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
- Project supported authorized signals without a contract catalog. Preserve
  `service.version` when present; missing release and target remain unknown.
- Derive logical observation identity and canonical content digests.
- Deduplicate exact repeats and record conflicting content explicitly.
- Atomically commit each processed batch page's observations, inbox provenance,
  diagnostics, conflicts, and forward checkpoint.
- Emit structured lifecycle, committed-page, backlog, freshness, and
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
- revisit completed batches when a definition changes;
- eagerly associate reusable observations with contracts;
- correlate decisions and outcomes or decide whether telemetry is usable
  learning evidence;
- generate executable candidates; or
- validate or activate executables.

SDK v2 receipts carry a strict input snapshot, not outcomes. Invalid reserved
records produce diagnostics. Only the first accepted receipt per scoped decision
ID and source namespace can contribute to [exact-version activity](../../modules/evidence-store/README.md#activity).
The worker neither schedules analysis nor changes serving state.

## State and dependencies

| Boundary | Access | Purpose |
| --- | --- | --- |
| Raw OTLP Inbox | Read only | Consume retained pending export requests after the checkpoint |
| Evidence Store | Owner and writer | Observations, first inbox time, provenance, diagnostics, conflicts and checkpoint |

The Raw OTLP Inbox and Evidence Store currently share one SQLite database URL,
but they retain separate schemas and owners. Starting a materializer explicitly
compares and replaces the durable projection claim. Only the current epoch may
commit projections. Each new projection checks its expected
previous checkpoint in the same transaction. An older worker fails closed and
exits when it observes a fence conflict.

This is ordered ownership replacement, not a time-expiring distributed lease.
No worker-clock assumption, hosted lease duration or automatic failover policy
is introduced.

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
failure outcome. Bounded metrics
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
| `FLAGGO_MATERIALIZER_POLL_INTERVAL_MS` | Inbox polling interval; defaults to 250 ms |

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
