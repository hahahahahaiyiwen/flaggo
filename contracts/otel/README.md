# OpenTelemetry contracts

This directory contains Flaggo's OpenTelemetry semantic schema and OTLP/HTTP
capability profile. It does not fork or copy the upstream OTLP protobuf model.

## Flaggo telemetry schema

`flaggo-telemetry-schema-1.0.0.yaml` is the source for the immutable
OpenTelemetry Schema File reserved for:

```text
https://flaggo.dev/schemas/telemetry/1.0.0
```

The SDK must not emit this instrumentation-scope `schemaUrl` until the file is
published and retrievable there.

It versions Flaggo event names and attributes for schema-aware telemetry
consumers. The complete current event shapes are defined separately by
`../schemas/telemetry-events-v1.schema.json`; an OpenTelemetry Schema File
describes transformations between semantic-convention versions rather than the
full valid shape of a `LogRecord`.

## Staged application telemetry

The application developer chooses which logs, metrics, spans and span events
describe the application. The application owns providers, Resource attributes,
sampling, redaction, routing and exporter shutdown. **Push only:** an existing
exporter or Collector forwards authorized OTLP to Ingestion. It can still send
to other destinations. Flaggo does not read a vendor backend. No contract
declares a signal list, correlation mapping or objective.

The [forwarded example](../fixtures/telemetry-v2/forwarded-logs.json) mixes
ordinary `request.completed` logs and an SDK receipt. Each Resource declares
`flaggo.tenant`, `flaggo.application` and `flaggo.environment`. Optional
`service.version` identifies a reported release, not a credential, registry
entry or runtime selector. Missing or unusable release metadata stays unknown.
Neither a shared trace nor proximity in the batch binds a log to a decision.

### SDK receipt v2

The [logical schema](../schemas/telemetry-events-v2.schema.json) maps one
`@flaggo/sdk` LogRecord, not a new transport or published `schemaUrl`.

1. Build the complete runtime request once. Before transport, snapshot its
   serialized `attributes` without the top-level SDK `_random`. Do not copy
   `currentExposure` or read caller-owned objects again. Reuse that request on
   retry. The decision definition and normal `decide` call supply the inputs;
   no separate reporting call, attribute list or correlation configuration.
2. After a validated successful response emit one `flaggo.decision.received`
   through the application logger with original SDK time, available trace/span
   context, decision ID, exact contract name and digest, executable digest,
   evaluation and result. No receipt per failed attempt or on terminal failure.
   Do not wait for export. The result hash covers the exact UTF-8 result JSON.
3. Encode `flaggo.input.attributes.json` as one OTLP string containing a strict
   JSON object. Preserve all supplied fields, nested objects, array order, scalar
   types and explicit nulls. Absent keys stay absent; `{}` means no user inputs.
   Object order is immaterial. Validate the embedded JSON, including duplicate
   keys; `contentSchema` alone does not perform this check.

**Data exposure:** every supplied decision input, including nested values, enters
the application's telemetry pipeline. Supply only values appropriate for those
destinations. Use trace context or request correlation for identifiers that
should not be decision inputs. Do not substitute `{}` for a removed, malformed
or truncated snapshot. Diagnose invalid receipts without echoing sensitive
payloads. A downstream rewrite that still forms valid JSON may be undetectable;
telemetry alone cannot guarantee completeness.

The receipt records SDK receipt, **not** use, outcome, success of the business
operation or causal effect. There is no `decision.applied` event. Analysis can
look for links in ordinary signals but must preserve gaps. See the
[projection and read contract](../../modules/evidence-store/README.md#staged-application-telemetry).
SDK emission and worker cutover belong to #117 and #116 respectively.

## Flaggo OTLP/HTTP profile

`flaggo-otlp-http-profile-v2.json` pins the OTLP specification and protobuf
definitions that remain authoritative for payloads. The Flaggo profile only
selects signals, endpoints, encodings, compression, limits, response behavior,
independent authentication/whole-batch authorization, and unsupported transports.
Its numeric limits are local defaults, not hosted operating policy.

The profile deliberately has no custom request or response schema for
`/v1/logs`, `/v1/metrics`, or `/v1/traces`. Standard OpenTelemetry exporters
must be able to use these endpoints without a Flaggo-specific transport.

Phase 4 requires both standard OTLP/HTTP encodings (`application/json` and
`application/x-protobuf`) with identity or gzip request compression. A
successful response acknowledges that the complete valid export request was
authorized for every declared Resource scope and durably appended with its
trusted producer/scope envelope to the Raw OTLP Inbox. Local listeners
explicitly opt into the trusted-local policy; scope declarations are never
credentials. Item-level decoding, selection, and
materialization happen asynchronously, so the receiver does not return OTLP
partial-success responses.

The offline conformance gate validates the profile and its golden fixtures.
Passing that gate establishes artifact consistency; real-host interoperability
must additionally dispatch the fixtures through OTel Ingestion.

## Flaggo service observability profile

`flaggo-service-observability-profile-v1.json` is the canonical registry for
operational telemetry emitted by Flaggo services and workers. Its strict shape
is defined by
`../schemas/service-observability-profile-v1.schema.json`.

The profile defines:

- one stable Resource identity and instrumentation scope per service;
- the bounded custom attribute registry and metric-dimension policy;
- meaningful domain spans rather than spans for every method;
- significant lifecycle and state-transition log events;
- low-cardinality request, duration, error, queue, and progress metrics;
- W3C trace and public request-correlation behavior;
- content redaction and exact-identifier cardinality rules;
- OTLP/HTTP exporter configuration and failure isolation; and
- HTTP health only for existing HTTP services, with workers observed through
  process lifecycle and telemetry.

This operational profile is separate from the application/evidence telemetry
schema above. Service Resources must not use application routing authority
attributes. Exact `flaggo.contract.name` and `flaggo.contract.digest` values
correlate important spans and logs, but neither is a metric dimension.

The profile reserves:

```text
https://flaggo.dev/schemas/service-observability/1.0.0
```

Instrumentation must leave `schemaUrl` unset until that URL is published and
retrievable. The contract does not select a telemetry backend; local
visualization and backend pinning belong to the playground deployment.
