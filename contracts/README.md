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

[`telemetry-events-v1.schema.json`](schemas/telemetry-events-v1.schema.json)
defines the strict logical projection of Flaggo-owned OpenTelemetry log events.
It currently covers the built-in `flaggo.decision.received` observation. The
schema validates its event name, attributes, evaluation provenance, identities,
and result representation without duplicating the surrounding OTLP envelope.
Application evidence remains normal OpenTelemetry telemetry selected by each
DecisionContract's required singular evidence source.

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

### Qualify the public SDK and local learning loop

Use the [six-participant guide at its recorded revision](https://github.com/hahahahahaiyiwen/flaggo/blob/43489f4ef6563f85a17b01700ea660033bdf0d4d/contracts/COMPONENTS.md).
From a clean checkout, use Node 20.19+ or 22.12+, npm, the pinned Rust
toolchain (with a native linker), and Python 3.12. Prepare the root
[analysis virtual environment](../examples/README.md#python-environment-for-live-analysis),
then run these commands from the repository root:

```text
git rev-parse HEAD
npm ci
python -m pip install -r contracts/conformance/requirements.txt
python contracts/conformance/validate.py
npm run check:openapi
npm run check:package
npm run test:tetris-full-loop
```

`check:package` bundles the public exports, packs the **local** SDK, installs
the tarball into a fresh temporary npm project outside the workspace, and
compiles and runs a strict ESM/NodeNext TypeScript application. It needs npm
registry access for dependencies, not a published `@flaggo/sdk`. It exercises
the configuration, management, runtime and OpenTelemetry entry points with
the [deployment configuration](fixtures/deployment/01-generate-runtime-configuration.json),
[ready PUT](fixtures/management/decision-contract/03-put-ready.json),
[exact decision](fixtures/runtime/decisions/01-rule-result.json),
[receipt](fixtures/telemetry/01-decision-received.json) and
[429](fixtures/errors/rate-01-rate-limited.json) golden cases. These are
independent examples, not successive HTTP responses for one version.

The [real-host gate](../examples/tetris-integration/README.md#rust-full-loop-acceptance)
first deploys the default-only PUT fixture and evaluates its exact version.
It then deploys the authored Tetris version under the same name. The game,
not the SDK, selects and applies gravity. SDK receipts describe returned
decisions; application logs and metrics describe selections and gameplay.
Neither establishes ingestion. The final JSON independently reports durable
OTLP batches, materialized observations/provenance and checkpoint, reviewed
draft and Candidate identity, active executable provenance, and a subsequent
SDK/REST decision verified again after restart.

For machine-readable evidence, after the build run
`node examples/tetris-integration/run.mjs --deterministic-analysis > local-full-loop.json`.
Record the checkout revision alongside the JSON and the SDK version printed
by `check:package`. Digests identify content; ports, timestamps and attempt
IDs are run-specific. This gate uses a deterministic provider and loopback
services with local SQLite. It does **not** certify registry publication,
live-model quality, browser-to-host networking/CORS, a hosted website,
multi-host behavior, or production authentication and tenant isolation.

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
