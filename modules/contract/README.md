# Contract domain

The `flaggo-contract` Rust crate owns typed contract, schema,
application objective, authored/executable-rule, Candidate submission/provenance,
activation request, runtime-input and runtime-decision models, strict JSON
reading and writing, normalized SHA-256 identities and contract/schema/value/runtime-input/
executable validation. Both Rust HTTP services compose this module.

`DecisionContract` contains authority, name, expression syntax, attributes,
result and optional authored rules. Both the decision and any supplied
`authoredExecutable` must be JSON objects. Omit `authoredExecutable` for a
default-only decision; explicit null is invalid. Decisions reject `learning`.
`ApplicationObjective`
is a separate owner declaration, never a digest input or analyst interpretation.
Only `{"declaration":null}` requests a clear.

Runtime decisions preserve contract/executable digests, literal result data and
strict `rule`/`default` evaluation provenance. Provenance rejects unknown fields,
unknown sources and missing/empty rule names while accepting either member
order, matching the reference converter.

Strict reading rejects unknown/case-mismatched model members, duplicate decoded
property names, comments and trailing JSON. Limits match .NET: 262144 document
bytes, 16 container levels and 16384 decoded UTF-8 bytes per string/property.
Invalid Unicode is a distinct error because the current .NET reader raises a
native fault rather than `JsonException`. Missing constructor fields, explicit
nulls, nullable collection entries and concrete executable `when` shapes retain
the reference distinctions.

Validation preserves issue codes, severities, paths, messages and ordering.
Schema dictionaries, runtime attributes and literal JSON
objects retain source insertion order without enabling `serde_json`'s global
ordered-map feature in other services. `JsonValue` owns ordered literal data.
Literal numbers use a local `JsonNumber` representation that preserves raw JSON
lexemes, including valid JSON numbers outside binary64's finite range.
`strict_json::serialize` writes those tokens losslessly. Numeric access retains
the reference distinction: integer `-0` is integer zero, while `-0.0` and
`-0e0` are floating-point and do not satisfy an integer schema. An overflowing
raw number is parsed successfully, then fails finite-number value validation
with the normal issue rather than becoming a JSON deserialization error.
No global `serde_json` arbitrary-precision feature is enabled.

Typed optional schema doubles also accept binary64 overflow during reading,
matching the reference; serializing a non-finite typed double instead returns
`ContractError::Serialization`. Use the owned `strict_json::serialize` and
`strict_json::to_value` seams to preserve serialization-fault versus JSON-error
categories. The latter explicitly converts serialized JSON into finite
canonicalization input; out-of-range raw numbers fail there as JSON errors.
Digest and unique-item canonicalization use that same conversion seam.

Global token validation (including duplicate/Unicode checks) precedes model decoding.
Invalid model states that fault in .NET (such as a null executable rule or a
null required-property entry during value validation) return an explicit
`ContractError::InvalidModel`, not an ordinary validation issue.

`ContractExpressionValidator` checks typed predicates and return expressions.
Without an adapter, validation intentionally matches the .NET validator's
no-expression-validator overload. This is not full service admission.
Management v5 requires whole-string matches for scope identifiers and
decision names. The legacy final-LF exception does not apply to them.

Identity normalization removes descriptions only at model metadata locations,
preserves literal/default values and rule/ordinary-array order, sorts named
collections and set-like strings with UTF-16 ordinal comparison, then uses
RFC 8785 canonical JSON and SHA-256. Expression canonicalization is injected
through `ExpressionCanonicalizer`, implemented by `flaggo-expression`.
Omitting the adapter intentionally matches the existing
digest API's no-canonicalizer overload, not full service admission.
Executable digests preserve null rule entries and canonicalize only non-null
rules, matching the reference hashing API. Hashing does not validate an
executable; null rules still fault during executable validation.

Run `cargo test --locked -p flaggo-contract` and
`cargo clippy --locked -p flaggo-contract --all-targets -- -D warnings`.
The shared [v5 vectors](../../contracts/conformance/management-digests-v5.json)
exercise identity normalization with the expression compiler in
`flaggo-core-conformance`. The [historical .NET comparison](../../tools/core-parity/README.md)
does not define the v5 model.
