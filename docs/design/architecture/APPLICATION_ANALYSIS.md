# Application-level analysis across releases

The [application worker](../../../apps/async-analysis/README.md) implements the scheduling,
activity and recovery boundaries below. See the [interface map](../../../contracts/COMPONENTS.md#application-level-analysis-target-interfaces)
for owners and exchanges. The [analyst instructions](../../../modules/analysis-agent/agent/prompts/application.md)
guide each investigation; full-loop qualification is a separate milestone.

The application is the unit of learning. An exact contract version is the
unit of control. A release describes which code used which decisions; it is
neither a workspace key nor an activation slot.

For example, more retries may save requests but increase latency and load.
An analyst needs to consider timeouts and concurrency alongside retries,
including during a rollout. It can propose changing one decision, collect
more observations or keep the current policies. Judge the result by what
happened to requests, not by how many Candidates were activated.

## Stable identities, changing context

- One `(tenant, application, environment)` owns its declared intent and one
  persistent analysis workspace. Schedule bounded runs for that scope, not
  for each contract. Each run contains one or more analyst-directed rounds.
  An attempt is one execution of a round.
- A scoped decision definition specifies its name, expression syntax, inputs,
  result constraints, default and optional authored rules. Remove `learning`.
  Semantic definition changes produce a new contract digest. Changing an
  objective, signal selection, schedule or learned policy does not.
- Each release carries its own exact SDK bindings. The same bindings can
  appear in different code. Use release metadata such as `service.version`
  where meaningful; leave unknown attribution unknown. Do not infer an
  inventory of deployments from traffic.
- One active executable serves each accepted digest. Evaluation still needs
  only the complete runtime input and captured artifacts. A telemetry label
  cannot distinguish callers at runtime. To branch on `applicationVersion`,
  for example, the bound contract must declare it and callers must supply it.
  Adding an input doesn't retrofit older clients.

## Run and round lifecycle

The [coordinator](../../../modules/analysis-application/src/runs.rs) discovers
authorized applications independently of traffic and declared intent. It
starts the first run when idle and later runs one cadence after the previous
finish. There is at most one open run per application, including while
waiting. Neither a catalog change nor a receipt starts a new run.

| Current state | Event | Next state |
| --- | --- | --- |
| Idle and due | Acquire the application claim | Open a new run, first round, fresh analyst session and bounded time and attempt budgets |
| Ready | Reserve an attempt before invoking the analyst | Charge one attempt. On failure, retry the same round with a new attempt if budget remains |
| Report with `Observe` | Commit the assessment and expected evidence | Advance the round and persist both observation start (report completion) and earliest resumption. Resolve an omitted delay using the current default; reject out-of-range requests |
| Waiting | Due before deadline with attempts left | Resume the same run. Supply actual resumption time minus observation start, regardless of changes to scheduling defaults |
| Report with `Conclude` | Commit the assessment before the deadline | Finish as `Concluded`, even on the last permitted attempt |
| Deadline reached, no attempt left for continuation, or wait would reach the deadline | Close the run | `BudgetExhausted` |
| Explicit interruption | Close the run without manufacturing a report | `Interrupted` |

A busy claim defers work. Release the claim during waits. Loss of the
process or session alone does not end the run: reclaim and read the
[workspace checkpoint](../../../modules/analysis-workspace/README.md#application-workspace).
Every terminal path preserves committed objectives, reports, notes, evidence
references, predictions and unresolved submissions. A fresh session can
compare a prior R1 prediction with results after R2 appears. It must check
actual exposure and outcomes rather than assume admission meant activation
or application. Run completion does not depend on any of those events.

The [analyst](../../../modules/analysis-agent/src/adaptive.rs) receives
attempt-scoped files and tools. It can read one report by exact attempt or
start at the latest and follow previous attempts across rounds and runs.
It can inspect and revise the working objective, list versions, inspect exact
policies, discover telemetry and run Python with bounded, authorized SQL.
It can propose rules for **one explicit target per call**, not mutate a
policy. Retaining a policy or reporting insufficient evidence is a valid
assessment, independent of whether to observe again or conclude.

## Always interpret the objective

Contract Service owns the optional application declaration. Analysis owns
the **working objective**: its origin, interpretation, measures, guardrails,
assumptions and gaps. Preserve the original words separately. The analyst
records why a proposed change might help and checks subsequent outcomes.
Contract Service neither scores that reasoning nor matches a Candidate to
an objective or objective revision.

**Declared example.** The owner says "make interactive requests more
reliable." Record the beneficiary (interactive users) and direction (more
logical requests completing successfully). For each comparable observation
window, group by release and count successful logical requests divided by
eligible interactive requests whose outcome window has elapsed. Count a
retried request once, not each successful attempt. Track end-to-end latency
in milliseconds and downstream attempts per request as guardrails. Record
the chosen window, the source of the completion deadline and how missing
outcomes affect the estimate. Do not invent a latency budget or a trade-off
weight. If attempts cannot be linked to logical requests, report the gap
and abstain from a change that depends on that comparison.

**No declaration.** Suppose traces show clients abandoning requests during
retry bursts. Infer a goal such as reducing abandonment for those clients.
Record the observation references, inferred origin and assumptions, the
fraction of eligible requests abandoned within the observed request lifetime,
and successful completion as a guardrail. Automatically adopt the interpreted
goal; no approval queue is required. An inferred goal is a working assumption,
not evidence that retries caused abandonment. If neither a declaration nor
evidence supports a working goal, commit `InsufficientEvidence` without
inventing one. Record the gap and observations needed; do not propose.

On the next successful refresh, a supplied declaration takes precedence.
Formalize it even if a previous interpretation looks similar. If the owner
clears it, infer and adopt a working objective again; **absence is not an
off switch**. A failed read is not a clear. Revisit affected conclusions,
retain useful history and keep unrelated opportunities separate from stated
priorities. There is no objective prerequisite for serving a decision.

The host exposes only a revision whose origin matches the current read,
preserving superseded revisions for history and sealed submissions. Every
declared round needs a matching interpretation, even when retaining a policy
or abstaining. Each interpretation needs at least one defined measure;
inference also needs observation references. These structural checks do
not establish that an interpretation or a causal inference is correct.

## Discover telemetry and schedule work

The application exports ordinary OTLP signals. Materialize them within the
authorized scope without requiring a source list on each decision. Preserve
producer-specific bindings, source trust, provenance, retention and query
limits. A receipt shows a decision was returned, not that the application
used it. Correlate actual use and later outcomes where supported. A signal
can inform a hypothesis without being available as a runtime input.

At each scheduling pass, Analysis considers **all** observed exact versions
in the application, including non-latest ones:

1. Use successfully materialized, valid `flaggo.decision.received` events
   whose scope, name and contract digest resolve to the accepted target.
   Use the original SDK event timestamp, capped at the first durable inbox
   receipt time. A missing event timestamp, invalid binding or conflicting
   duplicate cannot establish freshness. Never use replay or projection time.
2. Deduplicate by scoped receipt identity. For each target take the maximum
   qualifying time. With scheduler UTC time `now`, the version is active
   when `now - 24h < lastSeen <= now`. The window is not a polling interval.
   A delayed export only counts for the remaining part of its original
   window. An exact replay cannot renew it.
3. Versions never observed are not targeted. At 24 hours without a qualifying
   receipt, pause new proposals for that version. A fresh observation resumes
   targeting on the next pass. A failed activity read defers selection; it
   does not establish dormancy. Clients that emit no valid receipts can
   still receive decisions but won't trigger optimization.

Reassess targets before starting a new proposal. Silence does not terminate
an application round, retire a version, erase knowledge or suspend evaluation.
Recover an already submitted proposal and allow admitted Candidates to finish
even if traffic stops. Contract Service needs no telemetry query.

## Proposal and activation boundaries

Read the exact policy in this attempt before making a new proposal.
Record the observed release context, contract and executable digests and
evidence actually used. A catalog change is an observation, not a termination
event. Refresh affected assumptions; do not make a catalog hash the identity
of a workspace. A new decision can change the trade-offs for an older one.

Seal the explicit scoped target, rules, original attempt and manifest
identity together. Under a fresh workspace claim, reconcile an uncertain
submission using the same sealed request or its receipt. Never regenerate
rules or substitute a newer digest to recover it. Workspace fencing stays
inside Analysis. A successful admission is not activation.

Use a distinct proposal ID as Management v5 `cycleId` for each submission,
not the run or round ID. Keep the original `attemptId` on retry. Reconcile
pending seals even across run boundaries. Only a valid matching local receipt
ends recovery. Both fresh and stored receipts require a valid executable
digest and `candidate` state when newly created. Replays may also report
`active` or `inactive`. Treat invalid receipts and mismatched bindings as
conflicts, not successful admissions. Record definitive
rejections. Leave uncertain results pending. If submission permission is
withdrawn, stop retrying until authorized: denial does not establish whether
an earlier request succeeded. An exact retry may report an already active
executable without activating it again.

Contract Service owns authorization for submission and activation through
the deployment's operation policy. Each actor needs permission for its own
operation. No new application switch, per-digest enrollment or objective
approval token is needed. A valid target is an accepted version belonging
to the addressed scope and name, not necessarily the latest version.
Admission checks that binding and compiles the rules against that definition.
Activation separately checks the Candidate binding and expected Candidate
and active states. If activation permission has been withdrawn, do not
activate or change the serving mapping. Losing submission permission alone
does not revoke an independent worker's activation permission.

Group pending selection, rejection and supersession by exact target, not
just decision name. Updating one digest cannot displace another digest's
pending work. No cross-contract transaction, release registry, per-release
activation or manual objective approval workflow is required.

## Deterministic acceptance scenario

Use a controlled UTC clock and a scripted analyst. A and B share an
application scope. Letters below stand for exact contract digests.

| Release | Retries | Timeout | Concurrency |
| --- | --- | --- | --- |
| A | R1 | T1 | Not exposed |
| B | R2 | T1 | C1 |

1. At hour 0, A emits receipts for R1 and T1. Admit an R1 Candidate but
   delay activation. During the next application round, introduce B.
   Its R2, T1 and C1 receipts make four distinct targets, not five.
   Keep the round, workspace history and pending R1 identity.
2. Admit and activate R2. A still receives the previous R1 executable.
   Its pending Candidate remains independently actionable. Activate T1:
   both releases observe the same executable digest for T1.
3. A goes quiet. At hour 23 B emits fresh receipts. At hour 24 an hour-0
   R1 replay arrives. R1 is dormant; T1, R2 and C1 are active. The pending
   R1 Candidate can still activate. In a separate run, withdraw activation
   permission before that write: R1 must keep its previous executable.
4. At hour 25 A returns with its original bindings. A fresh R1 receipt
   resumes targeting without redeployment or a new workspace. Repeat with
   only a missing timestamp or a delayed hour-0 event: neither resumes it.

## Fixtures and cutover

| Interface work | Positive and negative cases to publish |
| --- | --- |
| [#111](https://github.com/hahahahahaiyiwen/flaggo/issues/111) Management and deployment | Both bindings, unchanged digest after intent changes, duplicate admission, invalid `learning`, wrong scope, conflicting retry and denied activation |
| [#112](https://github.com/hahahahahaiyiwen/flaggo/issues/112) Telemetry and queries | Ordinary unmapped signals, receipt time boundaries above, unknown release, restricted sources, cross-scope denial and truncated results |
| [#113](https://github.com/hahahahahaiyiwen/flaggo/issues/113) Analysis capabilities | [Run scenarios](../../../modules/analysis-application/tests/application_runs.rs): objective revisions, failed intent read, abstention, rollout, all three endings, stale claim and exact recovery after denial |

Review these interface artifacts together before implementing consumers.
Use the same rollout vectors across the SDK, services and portable worker
tests. Keep target artifacts separate from the live inputs until the
breaking switch. Integrate the schemas, generated SDK, Rust consumers,
fixtures, examples and documentation together before replacing the shipped
baseline on `main`. Remove the obsolete paths at cutover; do not run two
production contracts or add compatibility adapters. Qualify the complete
scenario without model credentials in [#122](https://github.com/hahahahahaiyiwen/flaggo/issues/122).
