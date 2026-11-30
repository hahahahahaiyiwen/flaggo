# Portable OTLP HTTP receiver

`flaggo-otlp-http` owns bounded JSON/protobuf decoding, gzip decompression,
whole-batch authorization/admission and append-before-acknowledgement responses.
It depends on inbox/security ports, not SQLx or a runnable application.

`router_with_private_health(inbox: Arc<dyn RawOtlpInbox>,
receiver: OtlpReceiverConfig, security: Arc<dyn RequestSecurity>) -> Router`
composes the existing receiver without requiring, defaulting or reporting a
retention policy. Readiness still calls `RawOtlpInbox::inspect`; its response
contains only service, status and version, even if the receiver's local detail
flag is enabled. Dependency failure remains 503 `not_ready`. Inbox metrics
remain available to the application's configured observability pipeline.

Existing `router` and `instrumented_router` retain `RawOtlpInboxLimits` and
explicit `with_local_health_details()` behavior for local composition.
Retention scheduling and limits remain adapter/application responsibilities.

After authentication, transport validation, bounded decompression and validation
of **every** Resource scope, the receiver authorizes all scopes. It then validates
the producer envelope and invokes `RequestSecurity::admit_authorized_otlp`
exactly once with the principal and complete distinct-scope slice before one
atomic inbox append. Authorization must never charge quota. No resource splitting
or single-resource `admit_authorized` call is introduced.

Metered adapters atomically charge **one unit per distinct tenant**: multiple
applications/environments in one tenant count once, and insufficient quota for
any tenant means no tenant is charged. Empty exports invoke the callback with
an empty slice, charge no tenant and preserve the existing empty-batch append;
there is no inferred caller tenant. Acceptance is not refunded on append failure
or cancellation; a retry is a new attempt. The default callback accepts without
metering, preserving legacy implementers and `TrustedLocal`.

Admission `Limited { retry_after_seconds: NonZeroU32 }` returns OTLP
`google.rpc.Status` code 8 with HTTP 429 and the exact positive `Retry-After`.
`RequestAdmissionError::Unavailable` returns sanitized code 14 / HTTP 503 with
no invented retry delay. JSON and protobuf retain their wire format/content type.
Neither outcome appends; validation/authentication/authorization denials do not
invoke admission. Existing inbox capacity/unavailability responses are unchanged.

Known inbox row/metadata exhaustion is
`RawOtlpInboxError::ResourceCapacityExceeded { resource, retained, incoming, maximum }`,
with `InboxCapacityResource::{Rows, MetadataBytes}` and `u64` counters in the
selected unit. It maps to the same sanitized HTTP 429/code 8 capacity message,
without resource names/counters or an invented `Retry-After`. The adapter must
reject atomically without persisting the batch. Dependency `Unavailable`
remains 503, not quota exhaustion. The original payload-byte `CapacityExceeded`
variant and its existing wire response remain unchanged.

An adapter performing final authorization/admission inside atomic append can
return `AuthorizationHidden` (404/code 5), `AdmissionLimited { retry_after_seconds }`
(429/code 8, exact positive delay), or `PayloadTooLarge` (413/code 8, no retry).
No rejected append may persist a batch. Policies and budgets belong to the
adapter; these outcomes do not replace the receiver's Resource authorization.

`OtlpReceiverConfig::with_ingress_limits(maximum_wire_bytes, request_timeout,
maximum_concurrent_requests)` opts into three listener-local bounds. After
authentication, an export takes one non-queued permit through append; saturation
returns 429/code 8 without polling the body. Raw bytes are counted as streamed,
including gzip framing; the existing decompressed ceiling is independent.
Use `with_pre_auth_ingress_limits` with the same arguments to include credential
lookup in that permit instead: saturation returns native 429 without starting
authentication or polling the body. An admitted request still authenticates
before media or size validation. `RequestSecurity::authenticate_otlp` defaults
to one `authenticate` call and no body overrides. An adapter may return
`(Principal, OtlpBodyLimits)` from one trusted credential lookup; each optional
wire/decompressed ceiling can tighten, never increase, the listener limit.
Declared oversize can be rejected without polling; actual streamed bytes and
decompressed output remain bounded even without a length header. Oversize
returns 413 before OTLP decode, scope authorization, quota admission or append.
Parsing runs off the async executor and keeps its permit until it finishes,
even if the caller disconnects or times out. Expiry is checked before append
and again before acknowledging the receipt.
The total deadline spans authentication through durable acknowledgement, returning
504/code 4 with a timeout failure when exceeded. An append in progress may
already have committed: a timeout is not proof of rollback, and a retry is a
new attempt. Health routes do not compete for permits. Unconfigured routers
retain their original behavior. Adding inbox error variants requires downstream
exhaustive matches to handle them; no existing variant changes meaning.

The public seam does not implement a distributed ledger or certify cancellation
safety of a private adapter. Empty batches still consume rows/metadata:
**payload-byte limits alone are insufficient**. Hosted enablement requires
separate row/metadata capacity protections, including for empty exports.
No numeric production budget or retention policy is selected here.

```powershell
cargo test --locked -p flaggo-otlp-http
```
