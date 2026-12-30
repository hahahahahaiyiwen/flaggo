# Contract Conformance

`validate.py` performs the offline executable-contract gate:

- validates the versioned Draft 2020-12 schemas;
- parses the shipped and staged OpenAPI 3.1 documents and resolves local references;
- requires every fixture to be indexed exactly once;
- checks fixture methods, paths, statuses, and secured-operation coverage;
- validates positive request/response bodies and rejects negative samples;
- validates Flaggo event JSON, result hashes, and evaluation provenance;
- validates the OpenTelemetry Schema File, Flaggo OTLP/HTTP profile, and
  Flaggo service-observability profile;
- verifies service Resources, scopes, signal references, bounded metric
  dimensions, contract correlation, export isolation, redaction, and health;
- verifies the analysis-action start/terminal contract, bounded kinds/outcomes,
  exact correlation and exclusion of action metadata from metric dimensions;
- checks OTLP JSON and gzip-compressed Protobuf fixtures against the profile;
- rejects duplicate object keys, non-finite JSON numbers, and malformed
  RFC 3339 values;
- verifies RFC 8785 canonicalization vectors;
- requires correlation headers on HTTP fixtures; and
- verifies consistent contract and executable identities in the versioned fixtures.

The [management v5 vectors](../fixtures/management-v5/) are staged interface
examples, not a live-host suite. `test_management_v5.py` cross-checks their
OpenAPI schema bindings, authored inputs, digest identities and exact-target
retries. The negative exchanges describe expected server behavior for the
implementation issues; replaying a fixture does not prove persistence.

The [v5 digest vectors](management-digests-v5.json) pin the same scoped
digests in Python and Rust. Python checks schema normalization on definitions
with canonical CEL. The `flaggo-expression` compiler test also validates the
alternate `formattedRules` against those digests and checks their canonical
text. This keeps CEL parsing in the production compiler, not a Python
whitespace rewriter.

The [application telemetry vectors](../fixtures/telemetry-v2/) stage the
[push-only mapping](../otel/README.md#staged-application-telemetry).
`forwarded-logs.json` is replayable through the fixture server. The other
files are worker vectors, not HTTP exchanges. `validate.py` checks the
embedded snapshot, default execution, scoped digests and saved result.
`test_telemetry_v2.py` cross-checks retry/mutation, restricted visibility,
SQLite row limits and activity. Source and target aliases expand to full
selectors and exact identities; hours are offsets from `epochUnixNano`,
not timestamps. Receipt order is inbox order; absent `projectedHour` means
immediate projection. Projection hours cannot decrease along this single
checkpoint stream, even when event times arrive out of order.
`savedQueryCases` override the saved limits or specify
adapter faults. The Rust tests check envelope authorization and portable
scope/cell encoding. Live projection, fault injection and SDK delivery must
be exercised by the implementing adapters (#116, #117).

Install and run:

```powershell
python -m pip install -r contracts\conformance\requirements.txt
python -m unittest discover -s contracts\conformance -p "test_*.py"
python contracts\conformance\validate.py
```

Canonicalization vectors default to `numberModel: "native"`, retaining the
strict JSON loader's numeric types and the Python canonicalizer's safe-integer
checks. The `ieee754-number-boundaries` vector explicitly selects
`numberModel: "binary64"`:
only that vector's input is interpreted as IEEE-754 binary64 before exact
expected-byte comparison. Its original integer tokens remain in the shared
file for the Rust/.NET parity probes. This opt-in does not change fixture
parsing, contract identity calculation, or the global canonicalization helper.
Unknown number models and non-finite values are rejected.

`fixture-manifest-v1.json` is the stable case index. Implementations may
generate language-specific models from the OpenAPI documents and schemas, but
generated output is not committed until an implementation track selects its
generator.

The OTLP checks validate executable contract artifacts and fixture envelopes.
They do not yet dispatch every profile fixture through a real ingestion host.

The Rust host suites dispatch the same management and runtime fixtures through
real Contract Service and Decision Service hosts. The TypeScript SDK additionally
checks the exact operations, scopes, headers, and schemas it consumes.
