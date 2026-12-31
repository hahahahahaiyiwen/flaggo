# Flaggo design index

The [manifesto](../MANIFESTO.md) explains why Flaggo exists. Use the
[product vocabulary](../VOCABULARY.md) when describing a design to users.

## Design principles

1. **Separate the decision from the policy.** Developers define what the
   application can ask and which values are valid. A policy selects a value
   within those bounds. A policy change cannot silently add required inputs.
2. **Keep evaluation deterministic.** Given one immutable policy and the
   complete runtime input, return the same value. Do not wait for analysis,
   query telemetry or call a model to evaluate a decision.
3. **Keep the application in control.** Returning a value does not execute
   an action. The application owns its safety checks, applies or rejects the
   value and reports outcomes.
4. **Learn across decisions; activate one exact target.** In the
   [application-level design](architecture/APPLICATION_ANALYSIS.md), consider
   interactions such as retries and timeouts together. Bind each proposal
   and retry to one scoped decision version. A new release does not redirect
   an older proposal or retire an older version.
5. **Separate learning from permission.** Keep the owner's words distinct
   from the analyst's interpretation. Neither telemetry nor a working
   objective grants write access. Validate and accept a candidate before
   activation; check activation authority separately, even under automation.
6. **Make improvement testable.** Record the expected effect, guardrails
   and uncertainty. Distinguish evaluation, application and outcome. If
   observations cannot distinguish a policy effect from a change in demand,
   keep the current policy or seek better evidence.

## Architecture

| Question | Current design |
| --- | --- |
| What is the canonical end-to-end lifecycle and who owns each boundary? | [Application boundaries and lifecycle](architecture/APP_BOUNDARIES.md) |
| How do clients, services, workers, and stores fit together? | [Architecture overview](architecture/OVERVIEW.md) |
| What establishes accepted and active authority? | [Decision authority](architecture/AUTHORITY.md) |
| How do authoring clients and Contract Service manage versions and activation? | [Contract clients and Contract Service](architecture/CONTRACT_SERVICE.md) |
| How do applications, SDKs, and Decision Service evaluate an exact version? | [Runtime client and Decision Service](architecture/RUNTIME.md) |
| How do exposure, outcomes, and learning relate? | [Evidence and learning](architecture/EVIDENCE.md) |
| How are Flaggo services observed without conflating operations with application evidence? | [Internal service observability](architecture/OBSERVABILITY.md) |

These documents define logical ownership. An implementation may co-locate
services or stores without changing those boundaries.

## Portable core and hosted design

Phase-1 work for [#93](https://github.com/hahahahahaiyiwen/flaggo/issues/93)
records approved shared-core, namespace, authorization, consistency, worker and
query models, plus the hosted threat-model baseline. Numeric operating targets
and retention/deletion policy are unresolved follow-ups blocking relevant
hosted gates, not the narrowed #93 documentation gate. These documents do not
change current wire contracts or establish distributed hosted acceptance.
The [ADR follow-up register](architecture/PORTABLE_CORE.md#d6-d7-required-hosted-operating-envelope)
provides public summaries, owners and links to the separately tracked policies.

| Document | Scope |
| --- | --- |
| [Portable-core ADR](architecture/PORTABLE_CORE.md) | Repository dependencies, implemented coupling, decision register and operating-envelope inputs |
| [Distributed behavior decisions](architecture/DISTRIBUTED_BEHAVIOR.md) | Approved models and proposed protocol details for authorization, atomic authority, activation visibility, fenced workers, artifacts/execution and evidence queries |
| [Compatibility and conformance plan](architecture/PORTABLE_CORE_CONFORMANCE.md) | Compatibility classes, concrete shared scenarios and separate distributed qualification gates |

## Contract semantics and wire models

| Concern | Current design |
| --- | --- |
| `DecisionContract` and `DecisionExecutable` shapes and identities | [Decision contracts and executables](contracts/CONTRACTS.md) |
| Acceptance, generation, activation, and continuous learning | [Decision contract lifecycle](contracts/LIFECYCLE.md) |
| Complete SDK input, exact-version resolution, evaluation, retries, and failures | [Runtime evaluation model](contracts/RUNTIME_EVALUATION.md) |
| Executable API, JSON Schema, fixtures, and conformance | [`contracts/`](../../contracts/README.md) |

Use the [interface map](../../contracts/COMPONENTS.md) to distinguish shipped
interfaces from staged changes. The corresponding OpenAPI documents and JSON
Schemas define wire behavior.

## Implemented app boundaries

| App | Current responsibility |
| --- | --- |
| Contract Service | Accept immutable named versions, generate default and authored executables, and own candidate validation and activation |
| Decision Service | Resolve the executable active for an exact requested digest and return a bounded decision without semantic request persistence |
| OTel Ingestion | Validate OTLP transport and append complete requests to the bounded Raw OTLP Inbox before acknowledgement |
| Evidence Materializer | Read retained inbox batches forward and persist query-ready observations, provenance, diagnostics, conflicts, catalog cache, and checkpoint |
| Async Analysis | Read a bounded immutable evidence snapshot, persist analysis provenance, and submit Candidates without writing runtime authority |

The app-local operational contracts are indexed in
[`apps/README.md`](../../apps/README.md). Async Analysis uses the existing
candidate-validation-and-activation boundary without changing runtime identity
or writing runtime authority directly.

## Archived designs

The [archive](archived/README.md) contains superseded designs and historical
milestone reports. For the current local loop see the
[playground guide](../../examples/tetris-playground/README.md).
