# Analysis workspace contracts and local adapter

The portable `WorkspaceProvider`, `WorkspaceLease` and virtual filesystem
contracts describe cycle preparation, handoffs, budgets, candidate sealing,
recovery and relative artifact access. They do not require a host directory.
Use `default-features = false` to consume these contracts without the local
filesystem implementation, temporary-file dependency or local UUID allocation.

## Staged application workspace

[`runs`](src/runs.rs) specifies the [application lifecycle](../../docs/design/architecture/APPLICATION_ANALYSIS.md#run-and-round-lifecycle).
It is not implemented by `LocalWorkspaceProvider`. The cycle contracts below
still describe the shipped worker.

- One stable workspace ID belongs to `(tenant, application, environment)`.
  Serialize claims per scope and advance the epoch on replacement. Check the
  live claim and current attempt inside each protected write, including file
  writes and handoff publication. Revoke derived capabilities on release.
  A stale claimant cannot publish even if the same run is still open.
- Persist reservations before work. A lost attempt stays charged. Bind each
  Python execution ID to its original source and attempt; reject conflicting
  reuse. Return a completed result or uncertainty, never a second grant for
  an existing reservation.
- Append objective revisions and reports with their source attempts. Commit
  the immutable `CommittedReport`, latest-attempt pointer and next round or
  finish together. An observation stores both its start and its due time.
  `ReportHistory` lets leases and analyst tools read one report per call:
  `None` selects the latest, `Some(attempt)` selects that exact record.
  Follow `previous` back to the first report, stopping at `None`. Never
  substitute the latest report for an unknown or foreign attempt.
  Keep notes and prior evidence across runs. `RunProgress` describes these
  transitions, not a required journal format or a concurrency mechanism.
- Before submission verify the objective revision, observed targets and
  referenced immutable artifacts. Persist the exact manifest bytes and digest
  under a unique proposal ID. Seal that snapshot, not the whole workspace.
  Restore against the recorded digest, and bind each receipt to that digest
  and exact target. Record an identical receipt once; never overwrite a
  conflict. Do not export claims or epochs to Contract Service.

## Portable policy and codecs

`flaggo_analysis_workspace::policy` is available without default features. Its
serde snapshots retain the v1 local representation; they are storage facts, not
a required journal layout or distributed protocol:

| Operation | Shared facts and decisions |
| --- | --- |
| Prepare / complete | `CurrentCycle`, `StoredCycle`, `ScheduleState`, `StoredOutcome`; `plan_current_cycle`, `plan_eligibility`, `plan_outcome`, terminal contract/Candidate validation, `StoredCycle::terminal`, `ScheduleState::completed` |
| Seal / propose / recover | `AnalysisManifest`, `ManifestFile`, manifest membership/codec, `plan_proposal`, proposal codecs and immutable rules/manifest/record checks |
| Candidate receipt | Binding validation plus `plan_candidate_record` (`Append` or `Unchanged`; conflicting receipts fail) |
| Handoff | `HandoffRecord`, `plan_handoff` (optional append and pointer advance), binding/artifact validation and `workflow_handoff` |
| Execution | Existing request/receipt types, reservation and completion planners and receipt identity validation |
| Attempts | `CycleBudget`, `AttemptReservation`, reservation/settlement planners and `AttemptFailure` |
| Ownership | `ClaimRecord`, `CycleAccess`, claim epoch validation and `StoredCycle::superseding` |

Adapters supply the allocated cycle ID and time. Reconcile an existing terminal
outcome before scheduling or resuming; an identical completion keeps the journal's
original timestamp. Same-digest active **or superseding** cycles resume their
stored profile, but a manifest or pending proposal makes recovery read-only.
Changed digests finish the old cycle before replacement eligibility is considered.
Eligibility always uses `AnalysisContract::eligible_after`, including calendar
intervals. Local completion retains its outcome -> cycle -> schedule -> pointer
write order; these helpers do not prescribe that journal for other adapters.

Manifest entries use cycle-relative logical `/` paths, never host paths.
Adapters enumerate unique entries, validate paths/symlinks and hash actual bytes.
`AnalysisManifest::new` excludes the exact legacy control paths and sorts ordinally
by path. Its compact encoder preserves field order, including profile order and
`path`, `size`, `digest` entry order. Its decoder retains legacy serde acceptance;
`verify` checks schema, workspace/cycle/profile and full membership against a
freshly built manifest. Hash the **stored bytes**, not a re-encoding, for an
existing seal. Proposal encoding remains pretty JSON; recovery requires the
rebuilt manifest digest to match and retains the original proposal attempt.
`pending_proposal` decoding alone is not a membership/integrity verification.

The adapter must verify live ownership, current cycle, writable/sealed state and
artifact scope/byte integrity as appropriate **before** applying plans. Protect
authoritative reads and persistence with its transaction/CAS and lifetime fence.
`CycleAccess` examines supplied facts; it does not grant ownership.
The original sealed proposal survives claim replacement. A replacement
resubmits that proposal unchanged, without sending lease credentials.

Metadata-free handoffs never advance the pointer; retries check predecessor and
content and cannot roll back newer workflow state. An existing pending execution
is uncertain, **not** a new grant; completion still requires the original epoch,
cycle and source attempt. Reservation plans charge before work; a crashed
reservation remains charged, and settlement refunds only the unused portion of
the matching reservation. Failure recording adds no separate charge or refund.
Unlike execution IDs, budget reservations are not idempotency keys: accepting
another reservation charges another attempt, even with the same attempt ID.

The policies have no filesystem, SQLx, app, transaction, lease-duration, backoff,
pause/cancel, billing or tenant-quota dependency. Pure consumer tests pin legacy
manifest/proposal bytes and the manifest digest and exercise replay/conflict
edges. The existing `flaggo-core-conformance::workspace::c10_c12_fenced_publication`
remains the adapter-level reusable suite; passing pure tests alone does not
qualify a provider's concurrency or durability.

## Local adapter

The default `local` feature supplies `LocalWorkspaceProvider`. Local Python
composition receives that provider separately; only its
`analysis_directory(&lease, cycle_id)` convenience resolves a host path. It
requires the exact live claim allocation from that provider, an active cycle
and writable/unsealed state. An equal workspace name/ID from another provider
does not grant access. Weak claim references do not retain ownership after a
lease is dropped.

File locks, atomic local publication, handoff-pointer recovery, proposal
sealing and existing budget behavior are retained. The local process remains
trusted and unsandboxed: resolving a local path is not a remote execution
protocol or isolation mechanism. Portable `flaggo.workspace/v2` claims bind
full resource identity and monotonic epochs. Immutable artifact handles,
conditional handoff publication and `flaggo.execution/v1` reservations/receipts
support recovery without replaying uncertain side effects.

Successfully acquired local file locks use an explicitly unlocking RAII guard,
not close-only release: on Linux, a concurrent fork can retain the same locked
open-file description until exec or exit, even with close-on-exec enabled.
Lifetime claims, legacy-binding locks and successful idle-claim probes use the
same guard. Contention remains nonblocking, with no sleeps or retries. Explicit
claim release propagates unlock errors after revoking local capabilities;
drop-time unlock failures are logged.

Regression tests retain the real Rust-locked descriptor in a synchronized
Rust test subprocess to deterministically extend that inheritance window. They
check close-only contention, guard release/unwinding and
claim recovery while the child remains alive. The ignored subprocess fixture is
invoked by those tests, not skipped coverage. Windows execution is not Linux
qualification; neither identifies a particular CI process-spawn interleaving.

```powershell
cargo test -p flaggo-analysis-workspace --locked
cargo test -p flaggo-analysis-workspace --no-default-features --locked
cargo clippy -p flaggo-analysis-workspace --all-targets --locked -- -D warnings
cargo clippy -p flaggo-analysis-workspace --no-default-features --all-targets --locked -- -D warnings
cargo test -p flaggo-core-conformance workspace:: --locked
cargo test -p flaggo-async-analysis --locked
```

Analysis tests require the checkout-local Python environment documented in
[`examples/README.md`](../../examples/README.md#python-environment-for-live-analysis).
