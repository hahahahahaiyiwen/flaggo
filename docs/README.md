# Flaggo documentation

Start with the [manifesto](MANIFESTO.md) for a worker concurrency example
and the [product vocabulary](VOCABULARY.md) for how the names in this
guide map to the API.

## Product model

1. **Define a decision.** Declare inputs, output constraints, a default
   value and any initial rules. Bind the application to an exact version.
2. **Evaluate its active policy.** Supply evaluation context. The application
   chooses whether to use the returned value and reports what happened.
3. **Learn from outcomes.** Analysis uses receipts and application telemetry
   to assess the current policy. It can propose a candidate or recommend no
   change. Only authorized activation changes the policy serving that version.

## Current state

The current learning loop uses decision-specific learning declarations.
The [application-level design](design/architecture/APPLICATION_ANALYSIS.md)
separates the application objective from decision definitions. It describes
the target, not a promise that every client and service has switched.
Check the [interface map](../contracts/COMPONENTS.md) before integrating.

The
[Tetris playground](../examples/tetris-playground/README.md) exercises the
learning loop with real local services and a standard local OTel backend.
Its credential-free benchmark uses an example-owned deterministic agent;
live learning uses Copilot. Neither admission nor the greedy-player benchmark
proves production safety or human enjoyment.

[Project #3](https://github.com/users/hahahahahaiyiwen/projects/3), native issue
dependencies, and self-contained issue contracts remain the authoritative
roadmap and status source. This page is orientation, not a second roadmap.

## Sources of truth

| Question | Source |
| --- | --- |
| Why does Flaggo exist? | [Manifesto](MANIFESTO.md) |
| Which terms should guides and product surfaces use? | [Product vocabulary](VOCABULARY.md) |
| Which principles guide design changes? | [Design principles](design/README.md#design-principles) |
| What is the canonical lifecycle and who owns each app or store boundary? | [Application boundaries and lifecycle](design/architecture/APP_BOUNDARIES.md) |
| What does each runnable composition root own? | [`apps/`](../apps/README.md) |
| How do clients, services, workers, and stores fit together? | [Architecture overview](design/architecture/OVERVIEW.md) |
| How do authoring clients deploy and inspect contracts? | [Contract clients and Contract Service](design/architecture/CONTRACT_SERVICE.md) |
| How do applications and the SDK call runtime? | [Runtime client and Decision Service](design/architecture/RUNTIME.md) |
| How do OTLP ingestion, materialization, evidence, and analysis relate? | [Evidence and learning](design/architecture/EVIDENCE.md) |
| What are the contract and executable primitives? | [Decision contracts and executables](design/contracts/CONTRACTS.md) |
| How does the lifecycle progress? | [Decision contract lifecycle](design/contracts/LIFECYCLE.md) |
| How does exact-version stateless evaluation work? | [Runtime evaluation model](design/contracts/RUNTIME_EVALUATION.md) |
| What are the executable wire contracts? | [`contracts/`](../contracts/README.md) |

OpenAPI documents, JSON Schemas, OTel profiles, fixtures, and conformance tests
are authoritative for supported wire and telemetry behavior. Architecture
documents define ownership and invariants.
