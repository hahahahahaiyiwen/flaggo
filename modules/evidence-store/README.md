# Evidence contracts and local SQLite adapters

`EvidenceStore` owns semantic projection commits, deduplication/conflict effects,
diagnostics and the forward checkpoint. `EvidenceAnalysisStore` owns authorized
live scoped reads. Their public DTOs and errors can be consumed with
`default-features = false`, without SQLx, the SQLite query parser or local
execution dependencies. The default `sqlite` feature keeps both local adapters.

## Staged application telemetry

[#112's worker contracts](src/telemetry.rs) are available without SQLite.
They replace the catalog-dependent projection and `EvidenceQueryScope` at
cutover; the shipped adapters below do not implement them yet. There is no
public SQL endpoint.

### Projection

For each retained batch, recheck the [receiver envelope](#receiver-attested-evidence)
against the bytes, including every ordered restricted record binding. On mismatch
produce a batch diagnostic and no observations. For valid batches, project
supported logs, metric points, spans and span events by their own source keys,
without loading a contract catalog. Preserve origin and browser isolation,
including separation of span events. Diagnose malformed reserved SDK records;
do not silently treat them as ordinary events. A valid
[v2 receipt](../../contracts/otel/README.md#sdk-receipt-v2) carries its exact
target, result, inputs and evaluation in the observation payload.

`TelemetryProjectionStore::commit` takes the batch's trusted `received_at`
beside `EvidenceMaterializationCommit`. Persist the first inbox time with
the first observation and provenance. Keep the original event timestamp and
its source distinct from any display fallback. Preserve Resource, trace/span
links when available, payload, observation and logical IDs, content digest,
versions, batch ID and candidate ordinal. The [projection policy](#shared-projection-policy),
ownership epoch, expected checkpoint and atomicity still apply. A duplicate
or conflict cannot replace first provenance or renew time. Resume after the
committed checkpoint. Inbox retention remains receipt-age based and independent
of worker progress; a retention gap is not evidence of silence. Projection
and saved results remain subject to their respective retention policies.

### Analysis reads

The host binds `TelemetryAnalysisStore` to trusted application and source
permissions. `TelemetryQueryScope` requires `(tenant, application, environment)`
only. Optional filters intersect: a full `EvidenceSourceSelector` (including
instrumentation scope and signal-specific fields), `release` (exact nonempty
`service.version`) and `target` (both name and accepted digest). A filter
never grants access. Unbound rows do not match an exact target; missing
release does not match a release filter. Never fill either from neighbors.

Apply grants **before** discovery, SQL, aggregation and limits. Restrict
browser rows to granted source **and** exact authorized name/digest even
without a target filter. A backend source grant does not include browser rows.
Do not promote unknown origin to backend. Omit unauthorized rows from broad
reads; explicitly unauthorized scope, source or restricted binding returns
`ReadError::Denied`, not an empty page. An authorized miss returns success
with no matches. Invalid requests, timeouts and unavailable stores return
`ReadError::Store`; never substitute an empty success or partial aggregate.

| Capability | Result |
| --- | --- |
| `query_capabilities` | Advertised profile, formats, relations, functions and semantics. No implicit profile selection. |
| `discover` | Distinct visible source selectors and truncation flag, without requiring prior knowledge of names. |
| `query` | Live bounded read of visible observations. The staged `flaggo.telemetry.sqlite/v1` profile retains the current read-only SQLite subset and observation columns, adding `contract_name`, `service_version`, `resource_json`, `trace_id`, `span_id` and `first_inbox_unix_nano` (decimal text). Unavailable context is NULL. |
| `last_seen_unix_nano` | For one accepted scoped target, the latest qualifying instant or `None`. No decision about scheduling or write authority. |

Use positive row, byte and deadline bounds. For discovery count compact
selector objects; for queries count [tagged rows](../../docs/design/contracts/EVIDENCE_VALUES.md).
One more matching item than the row limit sets `truncated`; exceeding the
byte budget or deadline fails the read. Saved query scope records filters,
not reusable permissions. Only projected observation IDs are reported as
lineage, not every contributor to an aggregate.

### Activity

Analysis supplies accepted targets, not just the latest digest by name.
Only visible, valid, materialized SDK receipts with matching authority,
name and digest qualify. Deduplicate by scoped decision ID within the
existing origin and restricted-binding namespace. For each first receipt
with a nonzero SDK timestamp use `min(event time, first durable inbox time)`.
Missing time, unmatched targets, conflicts, replays and projection time
cannot establish or refresh activity. Delayed observations keep their age.

Use the maximum qualifying time per target. With UTC scheduler time `now`,
active means `now - 24h < lastSeen <= now`. At the lower boundary or with
no observation, pause new targeting only; failed reads defer selection.
A fresh receipt resumes targeting next pass, even without a release tag.
Silence does not retire a version, alter serving or cancel pending Candidates.
Activity never authorizes admission or activation. In the [shared scenario](../../contracts/fixtures/telemetry-v2/application.json),
A uses R1/T1, B uses R2/T1/C1: T1 has one clock, R1 and R2 have independent
clocks. At hour 24 only R1 goes quiet; at hour 25 it resumes.

## Shipped projection

`flaggo.evidence.projection/v3` retains the durable ownership epoch and expected
previous checkpoint. The SQLite adapter checks them inside the projection
transaction; catalog updates use the same epoch. Schema 5 adds ownership
metadata through the explicit materializer `--migrate-v4-to-v5` command, without
rewriting or replaying existing evidence. Ordered claim replacement is not a
time-expiring distributed lease.

## Receiver-attested evidence

The local receiver still writes `flaggo.otlp.authorization/v1`: a producer and
authorized Resource scopes, **not** a browser/backend classification. Existing
observations and v1 projections are `legacy-unknown`, with unchanged IDs.
Absent authorization on a historical raw batch is still rejected, not projected.
Stop old readers/writers and explicitly migrate evidence schema 5 with
`--migrate-v5-to-v6` before writing classified batches. Migration does not
replay, rehash, infer trust, or change checkpoints. Old binaries do not read v2
envelopes; upgrade inbox consumers before enabling classified ingress.

A trusted receiver can construct `OtlpAuthorizationEnvelope::classified` with
`ReportedSource::BackendReported` or `BrowserReported { records }` after checking
the credential and every Resource. For browser input use the codec's
`OtlpExportRequest::browser_record_targets()` to extract **claims**, then authorize
every exact `ContractResourceId` and digest before appending. The ordered vector
retains duplicates. In OTLP wire traversal order each log, metric data point,
span, then each of that span's events supplies its own `flaggo.contract.name`
and `flaggo.contract.digest` string attributes. No inheritance or OTLP format
change. Store the resulting v2 envelope and original bytes atomically.

`project_batch` rechecks every target against the retained envelope before
routing any record; missing, extra, reordered unequal, or mismatched bindings
produce one batch authorization diagnostic and zero observations. Equal repeated
bindings are indistinguishable and interchangeable. Replay is a consistency check,
not independent proof of credential authorization. The trusted receiver, not
replay or client attributes, establishes source class. A receipt, even with an
accepted digest, does not attest activation, actual decision execution or outcome.

`EvidenceObservation::origin` carries source class and the browser contract
name; authority and `contract_digest` complete the exact binding. Browser IDs
are namespaced by class, scoped name and digest; backend IDs by class. This
precedes logical lookup for explicit, native, and content-derived IDs. Producer
secrets/IDs and software versions are not identity inputs. Retrying v1 bytes
with newly attested classification is a different observation, not promotion.
Browser span payloads omit nested events; event payloads include parent IDs, not
the parent payload or siblings. Scoped readers must enforce the existing
authority/source/digest restrictions **and** exact browser contract name/digest
before evaluating user SQL. The SQLite relation exposes `source_class` and
`bound_contract_name`; unbound backend/legacy application evidence retains its
original source-based visibility. Filter `source_class = 'backend-reported'`
when a question specifically requires backend evidence.

Live query scope uses the accepted contract's exact name bytes, including the
legacy final-LF spelling. It is never trimmed or aliased. New browser bindings
require whole-string identifiers (no final LF); legacy/backend evidence remains
readable for an existing contract even when it cannot receive new browser evidence.
Adapters reading retained envelopes should call `validate_retained_shape`, not
the stricter append-time `validate`; replay diagnoses historical binding failures.

The [ordered compatibility fixture](../../contracts/fixtures/browser-record-bindings-v1.json)
is exported as `flaggo_core_conformance::evidence::BROWSER_RECORD_BINDINGS_V1`.
Use `payload` as the unchanged traces export. In each case select the listed
indexes from the original envelope's records; when indicated, clear the record's
attributes at the JSON Pointer. `receiverTargets` describes extraction only
(a receiver still checks grants); `projectionCount` assumes both trace routes
are declared. Missing/swapped retained bindings are detectable even with a
valid payload because each event independently names its exact version.

## Shared projection policy

The following root exports are available with `default-features = false`;
SQLite reuses the same rules rather than maintaining adapter-specific policy:

```rust
validate_catalog(&StoredContractCatalog) -> Result<(), EvidenceStoreError>
validate_commit(&EvidenceMaterializationCommit) -> Result<(), EvidenceStoreError>
validate_observation(&EvidenceObservation) -> Result<(), EvidenceStoreError>
verify_observation_identity(&EvidenceObservation, &EvidenceObservation)
    -> Result<(), EvidenceStoreError>
plan_observation(
    &EvidenceObservationWrite,
    u64, // inbox batch ID
    Option<ExistingLogicalObservation<'_>>,
    Option<&EvidenceObservation>,
) -> Result<ObservationDisposition, EvidenceStoreError>
```

`ExistingLogicalObservation { observation_id: &str, content_digest: &str }`
represents the **first accepted row by logical_source_id alone**, without a
decoder/identity/projection version filter. This preserves current behavior:
same logical source/content is a duplicate across producer-version changes;
changed content conflicts rather than starting a new versioned logical key.
Logical lookup takes precedence over an observation-ID collision.

`ObservationDisposition` is `Insert`, `Duplicate`, or
`Conflict { conflict_id: String, diagnostic: EvidenceDiagnostic }`.
Insert records the observation and first provenance. Duplicate keeps both
unchanged. Conflict inserts once by conflict ID; insert its diagnostic only
when the conflict row is first inserted, preserving first conflict provenance.
The unchanged conflict hash uses length-prefixed UTF-8 parts:
`evidence-conflict/v2`, logical source ID, accepted content digest, rejected
content digest, decoder version, identity version, projection version.
Routing/materializer versions, observation IDs and retry provenance are not
conflict-hash inputs. Lookup identity and conflict identity are different.

When no logical row exists, adapters can supply the observation-ID row to the
planner, or attempt a unique insert and use `verify_observation_identity` on a
collision, as SQLite does. That comparison ignores routing-version differences
and ignores receipt timestamps only when **both** time sources are
`inbox.received_at`; other differing fields fail as corrupt data.

Adapters retain transaction-consistent lookups (including earlier writes in
the same batch), SQL row decoding, uniqueness, timestamps, ownership fencing,
checkpoint CAS and atomic commit/rollback. The policy does not perform I/O or
certify a remote adapter. `flaggo_core_conformance::evidence_policy::c09_projection_policy`
provides the database-free `flaggo.evidence-policy-conformance/v1` corpus;
the existing C09 adapter scenarios and SQLite parity tests remain separate.

## Query profiles

Queries explicitly select `flaggo.evidence.sqlite/v1`. Results use
`EvidenceValue` [canonical cells and the versioned saved-result envelope](../../docs/design/contracts/EVIDENCE_VALUES.md).
Provider type strings remain diagnostic metadata, separate from canonical
column kinds. Unknown expression types remain `variant`, including empty
results. The public crate includes the shared Python decoder source used by
local execution and available to other host adapters.

This does **not** make arbitrary SQLite SQL portable. The checked-in SQLite
profile corpus fixes scope/time, ordered projection, grouping, JSON, CTE, empty
results, numeric edges, NULL, overflow, collation and alias behavior. Another
adapter supplies its own labelled profile corpus to shared conformance tests,
not a relabelled dialect. Deadline expiry and dropping a query interrupt local
backend work; pool reuse is checked separately.

```powershell
cargo check -p flaggo-evidence-store --no-default-features --locked
cargo test -p flaggo-evidence-store --locked
cargo test -p flaggo-core-conformance --test sqlite_evidence --locked
python -B -m unittest discover -s modules\evidence-store\python -p test_*.py
```

See the [shared-core record](../../docs/design/architecture/CORE_EXTRACTION.md)
for implemented boundaries versus later hosted qualification.
