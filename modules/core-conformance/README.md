# Shared adapter conformance

`flaggo-core-conformance` exports outcome-oriented scenarios against
`AuthorityFixture`, with no SQL dependency. Implement two independent clients
over one clean authority store and a failure control at publication, then invoke
each scenario on fresh storage. The functions panic on conformance violations.

| Entry point | Local coverage |
| --- | --- |
| `canonical::c01_canonical` | Management v5 digest vectors, named collections, literal/rule order, scope identity, numeric boundaries and evaluator results |
| `runtime::c02_exact_runtime` | Exact version despite management-current changes, scope isolation, authority outage and persisted corruption with cached/fresh readers |
| `c07_namespace` | Independent full-resource ownership, catalogs and pagination for the same name |
| `c03_publication` | Concurrent versions, stable acceptance, active readiness, redeploy/current ordering, independent owner intent and all-version paging |
| `c03_atomic_failure` | Failure after staging exposes no contract/current/active/artifact or name reservation |
| `c04_admission` | Independent-client idempotency, conflicting retry without orphan, admission and retry on older versions, no cycle retargeting |
| `c05_exact_targets` | Interleaved version paging, independent rejection and activation, permission withdrawal and shared serving by digest |
| `c05_activation` | Competing fenced activation, acknowledged active read, learned executable survives redeploy |
| `policy::c03_c05_policy` | Database-free bootstrap/redeploy, admission retries, manual/automatic tokens, ABA, rejection and all resolution outcomes |
| `policy::persisted_artifact_integrity` | Shared raw-artifact binding/digest/checked alignment and integrity-versus-native JSON errors |
| `policy::persisted_contract_integrity` | Raw accepted-contract bytes, full resource/scope and digest integrity without SQLite |
| `policy::c05_adapter_policy_parity` | Shared manual/automatic plans match adapter-committed results and resolved retries |
| `evidence::c08_durable_acceptance` | Failed append has no receipt/effect, independent reads preserve payload/receipt, raw transport retries remain distinct |
| `evidence::c09_atomic_projection` | Epoch/checkpoint preconditions, stale-writer rejection, atomic failure, retries, observation dedup and content-conflict effects |
| `evidence_policy::c09_projection_policy` | Database-free validation, logical-source-only dedup, exact conflict identity/diagnostic, producer-version changes and routing/receipt-time identity exceptions |
| `evidence::c11_negotiated_queries` | Profile selection, full scope/exact-or-null/source filtering, limits, typed results, projected-only IDs, live late arrivals and required profile corpus under two scopes |
| `admission::c04_c10_admission_recovery` | Admission after release, original-provenance recovery and idempotent retries after cycle closure |
| `workspace::c10_c12_fenced_publication` | Claim exclusion, immutable artifacts, conditional handoffs, execution receipt recovery, uncertain-execution non-replay and stale filesystem read/write rejection |
| `workspace::c10_c12_path_free_fenced_publication` | The same corpus except filesystem acquisition and stale filesystem read/write checks |
| `workspace::application::fenced_attempts` | Application claim exclusion, charged attempts, stale file handles and recovery of completed or uncertain cells |
| `workspace::application::rollout_recovery` | Cross-run report links, objective revisions, isolation, original R1 seal through R2 rollout, rejection and immutable admission receipts |

Implement `workspace::application::ApplicationFixture` with a fresh client on
each call over the same store. Give each scenario its own empty store.

Both per-decision workspace entry points use the unchanged `workspace::WorkspaceFixture`
and `flaggo.workspace-conformance/v1` revision. Each invocation needs fresh
storage. The full wrapper requires filesystem acquisition to succeed and retains
both stale-capability assertions; it never falls back to the path-free wrapper
on failure. The path-free wrapper makes no filesystem calls and runs every other
assertion in the same order through one shared internal runner. Passing it
qualifies only those path-free outcomes, not filesystem support or full workspace
capability conformance.

`apps/contract-service/tests/authority_conformance.rs` supplies the SQLite
fixture and failure injection. Scenario assertions do not query physical tables.
Existing store tests additionally cover ABA, rollback and token exhaustion.
The [C01-C14 plan](../../docs/design/architecture/PORTABLE_CORE_CONFORMANCE.md)
is larger than these local suites: they do **not** certify C01-C14, independent
authentication, stale distributed workers, isolated execution or distribution.

`evidence::InboxFixture` and `EvidenceFixture` supply semantic capabilities,
fresh clients and injected append/checkpoint failures. `QueryCases` supplies
representative provider SQL and a fixed labelled `QueryCorpus`. Every profile
reader for C11 is bound to the `scope()` application and its legacy source
only. Broad discovery must omit other sources and origins, explicit unauthorized
reads must fail, and exact target and release filters must exclude unknowns. Every profile
must include all twelve required C11 categories; provider-specific arithmetic
is explicit rather than assumed portable. The SQLite corpus is
`contracts/fixtures/evidence-query-sqlite-v1.json`. Shared assertions contain
no table or connection assumptions; only `tests/sqlite_evidence.rs` implements
SQLite fault controls. Existing SQLite tests additionally verify real backend
deadline/cancellation interruption and connection reuse.

`flaggo.evidence-policy-conformance/v1` is an adapter-independent policy corpus,
also executed by the separate immutable consumer without SQLx. It does not
replace C09 transaction/fencing qualification. SQLite store tests compare the
planned conflict diagnostic against persisted rows and verify first provenance
and rollback on an inconsistent observation-ID collision.

```powershell
cargo test -p flaggo-contract-service --test authority_conformance --locked
cargo test -p flaggo-core-conformance --test admission_recovery --locked
cargo test -p flaggo-decision-service --test runtime_conformance --locked
cargo test -p flaggo-core-conformance --test sqlite_evidence --locked
cargo test -p flaggo-core-conformance workspace:: --locked
```
