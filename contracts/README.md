# Executable Contracts

This directory is the executable projection of the service-owned APIs and
telemetry contracts. The OpenAPI documents and JSON Schemas are the authority
for Flaggo-owned wire and event behavior. The OTLP profile selects required
capabilities from the upstream OpenTelemetry Protocol without redefining its
payload messages. The conformance gate must remain green for every change.

Start with the [six-participant contract map](COMPONENTS.md) for callers,
inputs, outputs, ownership, commit points and retry behavior across the
application/SDK and the five service and worker boundaries.

## Layout

```text
contracts/
  openapi/       Runtime and management OpenAPI 3.1 documents
  schemas/       Draft 2020-12 API, deployment, and runtime-config schemas
  fixtures/      Golden HTTP, SDK-local, and schema-negative cases
  otel/          Flaggo telemetry schema and OTLP/HTTP capability profile
  conformance/   Fixture manifest and offline validation
  mock/          Fixture-backed development server
```

The fixture manifest indexes the current conformance scenarios. SDK and service
implementations use these artifacts as the shared wire authority.

## Staged management v5 (not served yet)

The [target OpenAPI](openapi/flaggo-management-v5.yaml),
[management models](schemas/management-models-v5.schema.json) and
[golden exchanges](fixtures/management-v5/) specify the management part of
[application-level analysis](../docs/design/architecture/APPLICATION_ANALYSIS.md).
They are offline conformance and generation inputs, **not** a second server
implementation. The shipped management and runtime contracts below remain v4.

All paths here are relative to
`/v5/tenants/{tenant}/applications/{application}/environments/{environment}`.

### Owner intent and working objective

`PUT /objective` replaces the original owner declaration, for example
`{"declaration":"Improve successful interactive requests."}`. The response
and subsequent `GET /objective` return that text, not an analyst summary.
`{"declaration":null}` explicitly clears it; omitting the field, sending a
blank string or supplying analyst-owned fields is invalid. Repeating the same
replacement is idempotent. After an uncertain write, read before retrying
to avoid blindly replacing a later owner's change.

| Successful read | Analysis workspace action (not a management write) |
| --- | --- |
| No declaration, including after clear | Infer and formalize a working goal, record its origin and rationale, and automatically adopt it. |
| Declaration appears or changes | Preserve the original words. Replace the prior interpretation with one based on the declaration, even if a working goal already exists. |
| Same declaration, new evidence | Reassess measures, guardrails, assumptions and gaps without rewriting the declaration. |

Analysis reads and updates the effective interpretation through its own
workspace capabilities (#113). Failed reads are not clears. A goal is neither
a deployment field nor a condition for admission or activation.

### Two releases of one decision

1. Validate each manifest file as `DecisionContractDefinition`. Inject the
   manifest authority once to form `DecisionContract`. Both reject `learning`.
   For the [scoped digest](conformance/management-digests-v5.json), sort
   attributes by name. In every attribute and result schema, follow
   `properties` and `items` recursively, remove descriptions and sort each
   `required` array by ascending UTF-16 code units. Remove rule descriptions
   and canonicalize CEL predicates and return expressions with `flaggo.cel/v1`.
   Preserve rule order and literal arrays, including defaults. Hash the
   RFC 8785 canonical JSON with SHA-256. Intent, observation times, schedule
   and release identity are not digest inputs.
2. In [R1](fixtures/management-v5/binding-r1.json) and
   [R2](fixtures/management-v5/binding-r2.json), `definition` is the content
   of the single referenced file. Increasing the retry bound from 3 to 5
   changes the digest. The same `flaggo.deploy/v2` and `flaggo.runtime-config/v2`
   formats pin each release independently. Keep using the runtime v4 route.
3. Page through `GET /decision-contract-catalog` to discover **both** versions
   and their active executable digests. Fetch definitions by exact version.
   Listing is live, not a release inventory, traffic signal or permission.
4. Submit sealed rules and provenance to the exact version's `candidates`
   route. The body digest must match the route even on first submission.
   `workspaceId` and `cycleId` identify one proposal within this application.
   Use distinct cycle IDs for separate proposals even within one round.
   Neither changing the URL alone nor rewriting both digests can move an
   existing admission. An exact retry returns its current lifecycle without
   reactivating it.
5. [Activate R2](fixtures/management-v5/activate-r2.json) while R1 is pending.
   Compare [R1 activation after dormancy](fixtures/management-v5/activate-dormant.json)
   with [withdrawn activation permission](fixtures/management-v5/activation-denied.json).
   These are alternatives from the same pending state. Dormancy stops new
   analysis proposals, not submitted work. Denial or a stale lifecycle token
   leaves both versions unchanged. Losing submission permission alone does
   not revoke the activation worker's independent permission.

At cutover, point the management input in the
[SDK generator](../packages/sdk-typescript/scripts/generate.mjs) at v5.
Replace learning/evidence authoring types with `DecisionContractDefinition`
and `DecisionContract`, expose `ApplicationObjective` and `ContractVersionCatalog`,
and bind `AnalysisCandidateSubmission` to its target. Update the
[deployment helper](../examples/contract-deployment.mjs), adaptive worker and
both Tetris examples together with service consumers. Do not change the
deployment, runtime or problem schema inputs, or select a management version
at runtime.

## Deployment and runtime configuration

[`deployment-models-v3.schema.json`](schemas/deployment-models-v3.schema.json)
defines the authored `flaggo.deploy/v2` manifest and generated
`flaggo.runtime-config/v2` application configuration.

One deployment manifest declares:

- exactly one `AuthorityScope` containing `tenant`, `application`, and
  `environment`;
- one or more portable ASCII, forward-slash relative DecisionContract paths;
  and
- no per-contract authority overrides.

Deployment tooling injects the manifest authority into every authored
DecisionContract before validation and deployment. The complete scoped
DecisionContract is canonicalized, digested, and persisted as one immutable
version. The resulting runtime configuration contains that same authority, the
Contract Service, Decision Service, and OTLP Ingestion base URLs, and a
contract-name-to-digest binding map. Applications and SDK OpenTelemetry
integrations consume this generated configuration rather than maintaining
duplicate authority, endpoint, or binding settings.
Service URLs are bounded absolute HTTP(S) base URLs with an optional usable
port and no credentials, query, or fragment. Deployment tooling validates all
three endpoints before sending the first contract mutation.

Changing manifest authority creates a different scoped deployment and a
different `contractDigest`, even when the authored decision logic is identical.
One digest therefore resolves to exactly one authority and one immutable
DecisionContract. Declared authority is resource identity, never a credential;
an independently injected policy authenticates and authorizes access to it.

The current management contract is
[`flaggo-management-v4.yaml`](openapi/flaggo-management-v4.yaml). A decision
name within an explicit tenant/application/environment identifies a versioned
`DecisionContract` resource, while
`contractDigest` identifies one immutable accepted version. The API exposes
dry-run validation, idempotent create-or-update by name, current-version lookup,
cursor-paginated historical-version lookup, and a scope-bound current
contract catalog for Evidence Materializer. The scope-bound catalog ETag is change
detection metadata only; it is not persisted in evidence identity, provenance,
or checkpoints. A newly created version is returned only after its generated
default executable is active. The API has no bundle, numeric server revision,
compatibility classification, or manual bundle-approval resource.
Unauthenticated liveness and readiness probes use the shared health models from
`runtime-models-v4.schema.json`.

[`management-models-v4.schema.json`](schemas/management-models-v4.schema.json)
contains the strict `DecisionContract`, `DecisionExecutable`, validation-result,
immutable-version, and version-list shapes. Description-only changes remain
non-semantic and resolve to the existing digest instead of creating a new
version. Its JSON Schema and CEL value profiles remain intentionally bounded by
the deferred design work recorded in
[`CONTRACTS.md`](../docs/design/contracts/CONTRACTS.md).

Errors use the RFC 9457 members from
[`problem-details-v4.schema.json`](schemas/problem-details-v4.schema.json)
and may include problem-type extension members. Flaggo defines no shared custom
body fields: problem identity is the `type` URI, while request correlation and
retry timing remain HTTP headers.

The runtime contract is
[`flaggo-runtime-v4.yaml`](openapi/flaggo-runtime-v4.yaml). Its main operation
posts a complete `RuntimeInput` to the exact immutable contract-version
resource:

```http
POST /v4/tenants/{tenant}/applications/{application}/environments/{environment}/decision-contracts/{contractName}/versions/{contractDigest}/decisions
```

The route never resolves the named resource's current version. Every successful
response identifies the exact contract and executable digests. The obsolete v2
definition-bundle contract and its consumers have been removed.

## Telemetry contracts

**Staged (#112):** the [application telemetry mapping](otel/README.md#staged-application-telemetry)
uses the same OTLP endpoints. [Receipt v2](schemas/telemetry-events-v2.schema.json)
captures the application input snapshot. [Worker capabilities](../modules/evidence-store/src/telemetry.rs)
and [saved results](schemas/telemetry-query-result-v1.schema.json) make the exact
target optional for application discovery. These artifacts do not switch the
SDK, materializer, SQLite adapter or coordinator to the new interfaces.

**Shipped:**
[`telemetry-events-v1.schema.json`](schemas/telemetry-events-v1.schema.json)
defines the strict logical projection of Flaggo-owned OpenTelemetry log events.
It currently covers the built-in `flaggo.decision.received` observation. The
schema validates its event name, attributes, evaluation provenance, identities,
and result representation without duplicating the surrounding OTLP envelope.
The current materializer selects ordinary telemetry through the contract catalog.

The source for the immutable OpenTelemetry Schema File is
[`flaggo-telemetry-schema-1.0.0.yaml`](otel/flaggo-telemetry-schema-1.0.0.yaml).
Its reserved publication URL is:

```text
https://flaggo.dev/schemas/telemetry/1.0.0
```

The SDK must leave its instrumentation-scope `schemaUrl` unset until that URL
is published and retrievable. Publishing the file and then enabling SDK
emission are deployment work, not part of this contract-only change.

[`flaggo-otlp-http-profile-v2.json`](otel/flaggo-otlp-http-profile-v2.json)
selects the Phase 4 OTLP/HTTP surface: logs, metrics, and traces; Protobuf and
Protobuf JSON encodings; identity and gzip compression; the 64 MiB decompressed
request limit; full-request OTLP success after durable inbox enqueue; standard
OTLP failure responses; and independent producer authentication and whole-batch
authorization through an injected policy (`TrustedLocal` in the local binary). Upstream
`opentelemetry-proto` definitions remain the payload authority. Flaggo defines
no custom OTLP request model or OTLP OpenAPI operation.

[`flaggo-service-observability-profile-v1.json`](otel/flaggo-service-observability-profile-v1.json)
is the machine-readable contract for Flaggo's own operational telemetry. It
defines service Resource identity, instrumentation scopes, bounded custom
attributes, meaningful domain spans, significant log events, low-cardinality
metrics, correlation, redaction, health, and OTLP export behavior for Contract
Service, Decision Service, OTel Ingestion, Evidence Materializer, and Async
Analysis. The strict profile shape is defined by
[`service-observability-profile-v1.schema.json`](schemas/service-observability-profile-v1.schema.json).

Service operations and application evidence are separate telemetry domains.
Operational telemetry must not carry `flaggo.tenant`, `flaggo.application`, or
`flaggo.environment` as Resource attributes. Exact contract and workflow
identifiers may correlate spans and logs, but they are forbidden as metric
dimensions. The reserved service schema URL is not emitted until it is
published. See
[Internal service observability](../docs/design/architecture/OBSERVABILITY.md)
for ownership and implementation guidance.

The fixture surface contains logical event cases plus OTLP/HTTP JSON and
gzip-compressed Protobuf exchanges. The offline gate validates the profile,
schema files, service-observability invariants, fixture/profile agreement,
strict event JSON, event hashes, and the binary export envelope. Real-host OTLP
profile dispatch remains a separate implementation conformance check.

## Validate

```powershell
python -m pip install -r contracts\conformance\requirements.txt
python contracts\conformance\validate.py
```

Validation checks registered schemas, OpenAPI structure and local references,
fixture-manifest coverage, positive request/response bodies, negative schema
cases, semantic value contracts, Flaggo event semantics, the OTLP/HTTP profile,
the service-observability profile, the v4 DecisionContract management surface,
and the v4 runtime evaluation surface. The Tetris consumer and host harness use
the v4 management and runtime APIs; the deleted v2 bundle schema is no longer
part of their validation path. It does not start network services or access
remote schema registries.

The `Contracts` GitHub Actions workflow runs the local Tetris and Adaptive
Worker real-host integrations in dedicated jobs rather than folding them into
the workspace `npm test` gate.

## Run the fixture server

```powershell
python contracts\mock\fixture-server\server.py --port 8080
```

This server is a conformance tool, not Contract Service or Decision Service.
See the [fixture server README](mock/fixture-server/README.md) for request
selection and discovery endpoints.

## Change policy

Contract changes must update the affected schema, OpenAPI operation, fixtures,
manifest, proposal compatibility notes, and conformance checks together. The
baseline changes only through an accepted contract revision with aligned
consumers. This repository intentionally provides no obsolete-format adapter.
