# Contracts of the six participants

The application and TypeScript SDK are **one external client**, not a sixth server.
The other five participants serve requests or run workers. These are boundaries of
responsibility, not a prescribed process layout. OpenAPI and OTLP govern wire
exchanges; the two worker sections below describe Rust capabilities, not new APIs.

## Application-level analysis: target interfaces

**Integration in progress ([#110](https://github.com/hahahahahaiyiwen/flaggo/issues/110)).**
The table compares the pre-cutover baseline with the target. See
[Contract Service](#contract-service) for the implemented v5 subset.
The [target lifecycle](../docs/design/architecture/APPLICATION_ANALYSIS.md)
defines objective interpretation, activity, recovery and the two-release scenario.

In this map **application** means `(tenant, application, environment)`.
An **exact target** adds decision name and accepted contract digest. A release
can use many targets; multiple releases can share one. Neither observed traffic
nor the latest version by name determines permission to write.

| Boundary and owner | Baseline | Target exchange | Failure and retry | Specification |
| --- | --- | --- | --- | --- |
| Deployment / TypeScript SDK -> Contract Service | Definition can include `learning` | Bind scope to name, `expression_syntax`, attributes, result/default and optional `authoredExecutable`. Return the accepted digest and bootstrap activation; generate exact SDK bindings. | Reject `learning` and scope mismatch. Repeat the same scoped deployment idempotently. | #111 management OpenAPI, model/deployment schemas and SDK types |
| Application owner -> Contract Service -> Analysis | Objective embedded in each learning contract | Owner sets or clears optional application intent; Analysis reads the declaration or explicit absence. The working interpretation belongs to Analysis, not the contract. | Repeating the same set/clear has the same effect. A failed read is not absence; retry rather than infer a replacement. | #111 management OpenAPI and SDK; #113 analyst context |
| Analysis -> Contract Service / Contract Store | Discover current learning contracts by name | For the application, discover accessible accepted versions and read exact definitions and serving identities, including older versions. | Retry failed reads. An unavailable or denied target cannot be replaced by the latest digest. | #111 management catalog and exact-version schemas |
| Application + SDK -> Decision Service | Exact evaluation; scalar receipt attributes | Runtime unchanged. After success the SDK logs the original application inputs, result, evaluation and exact identities once. Application owns use and outcomes. | Reuse serialized input on retry; never infer application from receipt. | Runtime v4 and [receipt v2](schemas/telemetry-events-v2.schema.json) |
| Exporter -> OTLP Ingestion / raw inbox | Authorized, durable whole-batch append | Push ordinary signals and receipts through the application pipeline. Preserve Resource context, source permissions and inbox time. No backend reads. | Denied batch writes nothing. Lost acknowledgement can cause another append; not exactly once. | [OTLP mapping](otel/README.md#staged-application-telemetry) and [forwarded batch](fixtures/telemetry-v2/forwarded-logs.json) |
| Evidence Materializer -> Evidence Store | Ordinary signals require catalog routes | Project authorized signals and receipts with origin, time and available release context. Commit observations, provenance and checkpoint together without contract routes. | Reject invalid bindings; diagnose malformed receipts. Replay cannot advance activity for a duplicate. Resume from committed checkpoint. | [Worker contracts](../modules/evidence-store/src/telemetry.rs) and [projection semantics](../modules/evidence-store/README.md#staged-application-telemetry) |
| Analysis -> Evidence Store | Query requires one contract and declared sources | Discover signals, recent version activity and bounded observations by application. Exact version is a filter, not a prerequisite. Preserve producer restrictions. | Denial or read failure is not an empty result. Retry transient failures; expose truncation and missing attribution. | [Query result](schemas/telemetry-query-result-v1.schema.json) and [two-release vectors](fixtures/telemetry-v2/application.json) |
| Coordinator -> workspace provider | Claim by decision name; cycle pinned to one digest | Claim by application. Persist one open run, bounded attempts, observations, objective revisions and handoffs across catalog changes. | Busy claim defers work. Resume with a fresh claim; stale writers cannot publish. | [Run identities](../modules/analysis-domain/src/runs.rs) and [lease and recovery](../modules/analysis-workspace/src/runs.rs) |
| Coordinator -> analyst and tools | Analyze one learning definition | Start a fresh session per run. Supply application context and prior knowledge. Assess, request a bounded wait or conclude; propose only for an explicit target. | Preserve committed work across all run endings. Never replay uncertain execution as a new grant. | [Scheduling and admission](../modules/analysis-application/src/runs.rs) and [analyst tools](../modules/analysis-agent/src/adaptive.rs) |
| Analysis -> Contract Service / Executable Store | Admission requires latest digest | Submit exact target, rules and sealed provenance. Recompile and record an inactive Candidate for that version. | Identical retry returns the recorded admission; conflicting payload or target fails. No retargeting. | #111 management OpenAPI and authority capability; #113 sealed proposal |
| Contract Service activation worker or authorized client -> Executable Store | Current-by-name check and contract learning policy | Select pending work per exact target. Check binding and expected lifecycle states; atomically replace only its serving executable. | Denial, invalid rules or conflict leaves authority unchanged. Re-read state before retrying; never supersede another digest's work. | #111 activation exchanges and Rust lifecycle policy |

## Shipped contracts

| Participant | Caller or trigger | What success establishes |
| --- | --- | --- |
| [Application + SDK](#application--typescript-sdk) | Application calls `decide` | Client received a decision; only the application knows whether it used it. |
| [Contract Service](#contract-service) | Deployment tooling, management clients and workers | A deployed version is ready; admitting a Candidate and activating it are distinct writes. |
| [Decision Service](#decision-service) | SDK or direct runtime client | One exact-version evaluation returned; no durable request state. |
| [OTLP Ingestion](#otlp-ingestion) | Application exporter or Collector | One full export was durably appended, not necessarily materialized. |
| [Evidence Materializer](#evidence-materializer) | Worker reads retained inbox batches | Evidence effects and the forward checkpoint committed together. |
| [Async Analysis](#async-analysis) | Coordinator schedules a learning cycle | An attempt may hand off; a terminal cycle records its outcome, never an activation. |

## Application + TypeScript SDK

Deployment supplies [runtime configuration](schemas/deployment-models-v3.schema.json)
with scope, endpoints and exact name-to-digest bindings. The application supplies
decision attributes. The [SDK client](../packages/sdk-typescript/src/runtime/client.ts)
constructs the complete `RuntimeInput` (including `_random`) once per call, requests
the bound version and validates the `RuntimeDecision`. Transport retries within the
call reuse the input; a new `decide` call is not a replay token.

On a successful response the SDK emits one [`flaggo.decision.received` log](fixtures/telemetry-v2/forwarded-logs.json)
with the original application inputs through the application's OpenTelemetry logger.
The application decides **whether and how to apply the result**. Its ordinary logs,
metrics or traces can describe actual use or an outcome; it should not emit a second
receipt. The [event schema](schemas/telemetry-events-v2.schema.json) describes a local
observation, not proof of application, successful export or durable ingestion.
Decision evaluation does not call or wait for the telemetry pipeline.

## Contract Service

Contract Service uses [Management v5](openapi/flaggo-management-v5.yaml)
and its [models](schemas/management-models-v5.schema.json) for deployment,
owner intent and discovery. The addressed decision resource is
`(tenant, application, environment, contractName)`; `contractDigest` identifies immutable
content including declared authority. Route and body must agree. Identity does not
grant access: an injected policy authorizes operations on the addressed resource.
Owners can replace or clear the application declaration. Analysis reads it
separately from the paginated catalog of all accepted versions and their
serving identities. Management's current version by name is **not** the runtime
selector. The v4 clients described below await cutover, not a compatibility route.

Validation computes a digest without writing. An idempotent deploy publishes the
accepted version, bootstrap executable/activation and current pointer atomically;
new versions are ready with a generated default, not accepted into a runtime gap.
Contract Service alone owns contracts, executables and activation. Pending #115, it recompiles
submitted rules and checks the current digest atomically with Candidate admission,
including retries. An exact current retry returns the original admission
with its current lifecycle; it does not reopen it. A separate activation (manual or
paced worker) checks currentness and expected state versions before replacing the
active executable; a conflict leaves authority unchanged. See the [lifecycle implementation](../modules/contract-application/src/lifecycle.rs),
[authority capability](../modules/executable-store/src/authority.rs) and
[deploy/read fixtures](fixtures/management-v5/).

## Decision Service

The [Runtime v4 operation](openapi/flaggo-runtime-v4.yaml) takes a complete
[`RuntimeInput`](schemas/runtime-models-v4.schema.json) for the full scoped name and
**exact** `contractDigest`. Decision Service reads that accepted version, validates
input, resolves one authoritative active executable for that digest, evaluates it and
validates the result. HTTP 200 returns `RuntimeDecision`: result, evaluation provenance,
contract digest and executable digest. The service neither applies the result nor
writes authority or evidence. Authority read failure is not permission to serve a
stale activation.

Evaluation is deterministic for the same complete input and captured artifacts.
A retry reads authority again: the [activation-change fixture](fixtures/runtime/decisions/05-retry-after-activation-change.json)
reuses the input and contract digest but returns a different executable digest and
result. See [runtime conformance](../modules/core-conformance/src/runtime.rs).

## OTLP Ingestion

An exporter (directly or through a Collector) sends upstream [OTLP export messages](https://github.com/open-telemetry/opentelemetry-proto/tree/v1.11.0/opentelemetry/proto).
The [Flaggo OTLP/HTTP profile](otel/flaggo-otlp-http-profile-v2.json) selects signal
paths, encodings, compression, limits and responses; there is no Flaggo export DTO.
The [receiver](../modules/otlp-http/) authenticates the producer through an injected
policy (`TrustedLocal` in the local binary), validates each Resource's declared
tenant/application/environment and authorizes and admits the **whole batch**.
A missing required scope or a denied Resource cannot cause a partial append.

Ingestion owns the raw inbox and its receipt-age retention. Only after an atomic
append of the decompressed bytes, transport metadata and producer/scope envelope
does it return the matching OTLP success response. It neither selects evidence
nor waits for a worker. Exporters can retry transient failures according to the
profile; if acknowledgement was lost, retry can append a second batch. The inbox
receipt is not an exactly-once token. See the [OTLP exchanges](fixtures/otlp/).

## Evidence Materializer

The worker reads forward after one global checkpoint. It rechecks the persisted
authorization envelope, decodes signal items, recognizes the built-in SDK receipt
without a catalog route, and selects ordinary signals by declared authority and
source in the compiled current catalog. Unmatched ordinary signals produce no
observation. A missing or mismatched authorization envelope yields a diagnostic,
not observations. The worker owns projection, not raw retention or evidence interpretation.

**One batch, from read to commit.** Field names below refer to the
[inbox types](../modules/raw-otlp-inbox/src/lib.rs), [projection types](../modules/evidence-store/src/lib.rs)
and [worker call site](../modules/evidence-materialization/src/materializer.rs).

| Stage | Logical fields and meaning |
| --- | --- |
| Read `RawOtlpInboxBatch` | `inbox_batch_id`, `received_at`; `signal`, `wire_encoding`, `media_type`, `transport_compression`, `otlp_profile_version`; decompressed `payload`, `payload_length`, `payload_sha256`; `authorization` (profile, producer, scopes; absent only for migrated unverified batches). |
| Supply context and preconditions | The [projector](../modules/evidence-materialization/src/projector.rs) takes the batch, compiled catalog and `MaterializerVersions` (`materializer`, `decoder`, `identity`, `projection`, `routing`). The worker passes `ProjectionClaim { epoch }` and `expected_checkpoint: Option<u64>` separately to `commit`; neither is a field on the input batch. The catalog ETag is refresh metadata, not evidence identity. |
| Propose `EvidenceMaterializationCommit` | `key.versions`, `inbox_batch_id`, `observations[]`, `diagnostics[]`. Each observation write pairs `candidate_ordinal` with an observation: `observation_id`, `logical_source_id`, `content_digest`, `authority`, `source`, `observed_at_unix_nano`, `observed_time_source`, `payload_json`, `versions`, and optional `protocol_kind`, `decision_id`, `contract_digest`. `source` holds signal, instrumentation scope, signal name and signal-specific metric kind/unit or parent span name. Each diagnostic has `diagnostic_id`, `inbox_batch_id`, optional `candidate_ordinal`, `code`, `message` and optional `detail_json`. These are proposed writes, not counts. |
| Receive `EvidenceStoreCommitResult` | `already_checkpointed`, `observations_created`, `duplicate_observations`, `provenance_created`, `diagnostics_created`, `conflicts_created`. In one transaction the store checks the epoch, resolves writes and advances the checkpoint to `inbox_batch_id`, even for an empty projection. With valid ownership an already covered batch is a no-op; a stale epoch, or a mismatched previous checkpoint for a new batch, fails with `ProjectionConflict` and no writes. |

**Example:** suppose checkpoint 40, batch 41 contains one valid
[`@flaggo/sdk` receipt](fixtures/otlp/01-logs-json.json) and its logical source is new.
The worker proposes one observation (`protocol_kind = "decision.received"`, emitted
decision ID and contract digest), no diagnostics. Commit creates one observation
and its first provenance and advances to 41. If the identical export arrives as
batch 42, its commit counts one duplicate, no new provenance, and advances to 42.
Retrying batch 42 itself with a valid claim instead returns `already_checkpointed`
with zero counts. Lookup uses `logical_source_id` alone across producer versions.
Different content preserves the first row and records a conflict and diagnostic
once per conflict ID. Restart from the stored checkpoint; a replaced worker must not
advance it. See [projection policy](../modules/evidence-store/src/policy.rs),
[atomic commit and fencing cases](../modules/core-conformance/src/evidence.rs)
and [identity/conflict cases](../modules/core-conformance/src/evidence_policy.rs).

## Async Analysis

The coordinator discovers current learning contracts and queries **materialized**
evidence with trusted scope, contract and declared-source constraints. Queries are
live scoped reads, not a cycle-wide snapshot; saved datasets and the sealed manifest
record what the analysis actually used. See the [query result schema](schemas/evidence-query-result-v2.schema.json)
and [fixture](fixtures/evidence-query-result-v2.json). The workspace owns run records
and artifacts. A claim binds scoped resource, workspace ID, attempt ID and epoch.
Only the live owner may mutate the cycle; recovery uses a fresh claim, not the
previous agent's authority.

| From / trigger | Next state and durable effect |
| --- | --- |
| Coordinator polls; no eligible work, claim busy, or cadence not due | No new agent work. Eligibility starts at acceptance plus the evaluation interval. Reconcile any existing terminal journal before scheduling. |
| Due contract with evidence sources; or open cycle for the same digest | Live claimant opens an `Active` cycle with a contract snapshot or resumes the existing cycle. Reserve bounded attempt/time allowance before launching a fresh agent session; recover a sealed proposal first. |
| Attempt hands off; recoverable provider/tool failure, timeout or interrupted shutdown | Cycle stays open. Record a committed handoff or attempt failure as applicable. A new attempt resumes durable work, not the previous session. Attempt failure is not terminal `Failure`. |
| Agent proposes nonempty rules for the current digest | Seal rules, manifest digest and original attempt provenance. Submit to Contract Service against the digest read at analysis start. Persist the matching `CandidateRecord` receipt. After interruption reuse the receipt or resubmit the same sealed proposal under the live claim before starting another agent. Never regenerate it to resolve an uncertain submission. |
| Successful proposal with matching receipt and still-current digest | Terminal `Candidate` records that receipt. Contract Service's admission created or identified an executable, not an activation promise. Async Analysis does not modify the immutable accepted contract. |
| Still current; analysis supports retaining the executable / evidence is insufficient | Terminal `NoChange` / `NoCandidate` respectively, each with a reason and no successful proposal. Neither changes runtime authority. |
| Agent returns terminal failure or cycle allowance exhausted | Terminal `Failure` with a reason. No new active executable follows from that outcome. |
| Current digest changed or disappeared | Coordinator marks `Superseding`, requests yield for a running attempt, then completes `Superseded` with optional replacement digest. Stale work cannot authorize admission or activation. |
| Terminal outcome journal exists (including after a crash) | Reconcile `Terminal` status, next eligibility from the recorded completion time, and clear the current-cycle pointer. Identical completion is idempotent; a different outcome cannot replace it. |

Execution recovery is distinct from Candidate submission: reserve an execution ID
and exact request **before** launching. Only a new `Granted` reservation permits
launch. An existing `Completed` receipt identifies the result artifact; existing
`Pending` means the process *may already have run*. Reconcile the receipt; it is
not permission to rerun. Completion is fenced on epoch and matching identity.

See the [coordinator transitions](../modules/analysis-application/src/coordinator.rs),
[proposal and execution tools](../modules/analysis-application/src/capabilities.rs),
[workspace capability](../modules/analysis-workspace/src/provider.rs),
[recovery policy](../modules/analysis-workspace/src/policy.rs) and
[executable policy cases](../modules/analysis-workspace/tests/policy.rs).
