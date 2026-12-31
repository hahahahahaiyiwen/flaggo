# Decision contracts and executables

## Status

This document defines the two core primitives in the target Flaggo model:
`DecisionContract` and `DecisionExecutable`.

[Management v5](../../../contracts/openapi/flaggo-management-v5.yaml) exposes
each scoped decision name as a versioned resource. Its application catalog
lists every accepted digest and serving executable, not just the current
version. Runtime v4 continues to evaluate an exact version.

Lifecycle behavior belongs in [Decision contract lifecycle](LIFECYCLE.md).

## Purpose

A `DecisionContract` is one atomic contract-as-code unit for a named decision.
It owns the runtime interface and optional authored behavior. Deployment
binds the definition to an application scope before computing `contractDigest`.

A `DecisionExecutable` is an immutable runtime artifact generated under one
exact contract:

```text
DecisionContract {
  authority,
  name,
  expression_syntax,
  attributes,
  result,
  authoredExecutable?
}
  -> Executable Generation
  -> DecisionExecutable

DecisionExecutable + RuntimeInput
  -> RuntimeDecision
```

The primitives remain distinct even when the contract contains an
`authoredExecutable`. That field is source material for executable generation;
it is not active runtime authority. Evidence-based generation may later
produce other executables without mutating the accepted contract.

## Decision Contract

A `DecisionContract` defines the complete user-authored declaration for one
logical decision. Its conceptual shape is:

```yaml
name: tetris.dropInterval
expression_syntax: flaggo.cel/v1

attributes:
  - name: user_id
    schema:
      type: string
      description: Application-provided user identifier.

  - name: user_group
    schema:
      type: string
      description: Application-provided user grouping.

  - name: session_id
    schema:
      type: string
      description: Current game session.

  - name: board_pressure_mean_5s
    schema:
      type: number
      minimum: 0
      maximum: 1
      description: Time-weighted mean board pressure over the trailing five seconds.

  - name: board_pressure_max_5s
    schema:
      type: number
      minimum: 0
      maximum: 1
      description: Maximum board pressure over the trailing five seconds.

  - name: current_level
    schema:
      type: integer
      minimum: 0
      description: Current game level.

  - name: placement_time_mean_ms_5s
    schema:
      type: number
      minimum: 0
      description: Mean placement time for pieces locked in the trailing five seconds.

  - name: recovery_failures_5s
    schema:
      type: integer
      minimum: 0
      description: Failed recovery attempts for pieces locked in the trailing five seconds.

  - name: pieces_locked_5s
    schema:
      type: integer
      minimum: 0
      description: Pieces locked in the trailing five seconds.

result:
  schema:
    type: number
    minimum: 100
    maximum: 1000
  default: 500

authoredExecutable:
  rules:
    - name: high-pressure
      description: Slow placement when the occupied board creates high risk.
      when:
        expression: attributes.board_pressure_mean_5s >= 0.75
      return:
        value: 250

    - name: recovery
      description: Give the player more time after a failed recovery.
      when:
        condition: A recent recovery attempt failed.
      return:
        value: 700

    - name: level-adjustment
      description: Increase difficulty for experienced play.
      when:
        expression: attributes.current_level >= 10
      return:
        expression: 1000.0 - double(attributes.current_level) * 25.0
```

This example shows the authored definition before authority binding.
`authoredExecutable` is optional. `learning` is rejected.

The contract does not contain an active executable, runtime attribute values,
collected evidence, activation state, or lifecycle history.
Deployment metadata such as repository, commit, build, owner, and timestamps
also remains outside its semantic content.

### Attributes

`attributes` is a list of named attribute declarations. Each declaration
contains an explicitly labeled JSON Schema:

```yaml
attributes:
  - name: board_pressure_mean_5s
    schema:
      type: number
      minimum: 0
      maximum: 1
      description: Time-weighted mean board pressure over the trailing five seconds.
```

Attribute names are unique. List order is not semantic; canonicalization orders
declarations by name. Each schema uses the bounded
`flaggo.value-schema/v1` profile of JSON Schema 2020-12.

The initial profile supports exactly:

| Value kind | Supported keywords |
| --- | --- |
| `null` | `type`, `description` |
| `boolean` | `type`, `description` |
| `integer`, `number` | `type`, `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`, `description` |
| `string` | `type`, `minLength`, `maxLength`, `description` |
| `array` | `type`, `items`, `minItems`, `maxItems`, `uniqueItems`, `description` |
| `object` | `type`, `properties`, `required`, `additionalProperties`, `minProperties`, `maxProperties`, `description` |

Every schema selects exactly one value kind. Union types, `$ref`, `$defs`,
`enum`, `const`, combinators, conditionals, pattern matching, dependent or
unevaluated keywords, and custom vocabularies are rejected. Object schemas
must declare `properties` and set `additionalProperties: false`; array schemas
must declare one recursive `items` schema. `description` is the only accepted
annotation and is excluded from semantic digest input.

The profile applies these implementation limits before evaluation:

- signed 64-bit JSON integers and finite IEEE 754 JSON numbers;
- at most 16 nested array/object levels;
- at most 256 items or properties in one collection;
- at most 16,384 UTF-8 bytes in one string; and
- at most 262,144 UTF-8 bytes in the complete runtime request body.

A schema may impose tighter limits. It cannot increase these profile limits.

Attributes are ordinary decision data. A user ID, principal ID, session ID,
request ID, or similar value may influence runtime evaluation or learning, but
never authenticates a caller, authorizes access, or selects application or
environment scope.

Attribute declarations do not assign authority or source bindings. Users bind
application activity to contract attributes through the SDK:

```text
application request or activity
  -> user SDK binding
  -> RuntimeInput.attributes
```

The initial model permits callers to supply any schema-valid subset of
attributes. Every user-declared attribute is optional at runtime.

Runtime handles supplied and missing values differently:

- an attribute not declared by the contract is rejected;
- a supplied value that violates its schema is rejected;
- a missing value is permitted;
- a rule is eligible only when every attribute referenced by its predicate and
  result expression is present;
- an ineligible rule is skipped; and
- if no eligible rule matches, runtime returns `result.default`.

Invalid supplied values, invalid executables, and evaluation failures are not
no-match conditions and must not be disguised as a default result.

### Internal Attributes

Flaggo reserves attribute names beginning with `_`. Users cannot declare,
bind, or override them. The SDK adds internal attributes when it constructs the
complete `RuntimeInput`; the runtime server validates but does not generate or
persist them.

The initial internal attribute is:

| Attribute | Schema | Meaning |
| --- | --- | --- |
| `_random` | Number in `[0, 1)` | Uniform value generated once for a new runtime decision, available to probability-based rules. |

For example:

```yaml
when:
  expression: attributes._random < 0.1
```

`_random` is part of the complete `RuntimeInput`. Evaluation remains
deterministic for the same active executable and complete runtime input. The
SDK generates it once for one logical evaluation and reuses it for transport
retries rather than drawing a new value.

The accepted contract format/version pins the available internal attributes
and their semantics. Adding or changing an internal attribute requires a
versioned contract-semantics change rather than an unannounced runtime
extension.

### Result

`result.schema` is an explicitly labeled JSON Schema for every decision value.
`result.default` is a required literal sibling of the schema. Runtime validates
authored constants, generated executables, evaluated values, and the default
against `result.schema`.

`result.default` is a required literal value used only when no executable rule
matches the supplied attributes. It must satisfy `result.schema`.

A dynamic calculation is executable behavior rather than a contract default.
Users express a dynamic baseline as a rule expression; if that rule is not
eligible or does not match, the literal contract default remains available.

Every accepted contract has a valid default, so Flaggo can generate a bounded
constant executable:

```text
DecisionContract.result.default
  -> DefaultExecutable
  -> ActiveExecutable
```

Default executable generation and activation are automatic. Contract
deployment reports runtime readiness only after this activation succeeds.
Authored or evidence-based candidates may later replace it, but their absence,
validation failure, or failed activation never makes the contract unable to
return a runtime decision.

The initial model does not add a generic `constraints` collection. Type and
value constraints belong in the attribute and result schemas. Rule
predicates and calculations belong in the executable. Activation eligibility,
pause state, and activation controls belong to governance and lifecycle
boundaries. New contract constraints require a concrete invariant that cannot
be represented by these existing owners.

### Authored Executable

`authoredExecutable` is an optional, user-authored source representation for
the initial executable. Its inclusion in `DecisionContract` binds the exact
bootstrap behavior to the same `contractDigest` as the runtime interface.

Top-level `expression_syntax` identifies the expression language for the whole
contract. It applies consistently to authored `when.expression` and
`return.expression`. The initial syntax is a
versioned Flaggo profile of the Common Expression Language:

```text
expression_syntax = flaggo.cel/v1
```

Rule names are unique within the authored executable. `description` explains
the rule for people but is not semantic digest input.

Rule array order is the priority mechanism. The first listed eligible rule has
the highest precedence, so reordering rules changes contract and executable
identity. The contract does not add a separate `priority` property or define
tie-breaking rules for duplicate priorities.

`when` is an object with exactly one of two possible representations:

| Field | Meaning |
| --- | --- |
| `condition` | Natural-language condition used as generation intent. |
| `expression` | Deterministic CEL condition that can be compiled directly. |

`condition` and `expression` cannot coexist in one rule. A rule with neither is
invalid.

Rules with a deterministic expression are ordered. The first eligible rule
whose expression evaluates to `true` returns its literal value or result
expression. If no rule matches, runtime returns `result.default`.

A natural-language-only rule cannot enter runtime evaluation directly.
Executable Generation must turn it into deterministic candidate behavior,
record the generation provenance, and pass candidate validation before
activation. Runtime never evaluates natural language.

The profile uses CEL syntax and core semantics while restricting the available
types, functions, extensions, and evaluation cost. Contract Acceptance parses
and type-checks expressions against the attribute and result schemas, rejects
unsupported CEL features, and compiles accepted expressions before runtime.
Runtime never parses or type-checks expression source.

`flaggo.cel/v1` supports literals; `attributes.<name>` selection; grouping;
arithmetic, comparison, equality, boolean, and conditional operators; and the
standard `bool`, `double`, `int`, `string`, and `size` conversions/functions.
It rejects comprehensions and macros, regex, timestamps, durations, optionals,
reflection, dynamic function registration, and access outside the
`attributes` root. Predicates must check as `bool`; return expressions must
check against `result.schema`.

An expression is limited to 4,096 UTF-8 bytes, 32 AST levels, 256 AST nodes,
and a static cost of 1,000. For size-dependent operations such as string
equality, declare `maxLength` on string attributes. The static estimate uses
at most two UTF-16 units per allowed Unicode scalar; an unbounded estimate
is rejected. Runtime evaluation has a cost budget of 10,000.
Compilation produces canonical expression text, a checked representation, and
the exact set of referenced attributes. Canonical expression text participates
in executable identity. The checked protobuf is derived storage data protected
by its own checksum; it does not independently change `executableDigest`.
Runtime receives only validated checked expressions, and a process restart may
materialize program objects from that stored representation without reparsing
or type-checking source.

Missing-attribute handling is Flaggo rule eligibility behavior, not CEL null or
unknown propagation. The initial profile does not allow expressions to branch
on attribute absence.

### Application analysis

The application emits telemetry independently of decision definitions.
[Analysis](../architecture/APPLICATION_ANALYSIS.md) discovers relevant
signals and correlations across the application. A decision receipt alone
does not prove the application acted on the result.

Contract Service stores the owner's optional declaration by tenant,
application and environment. Analysis keeps its working interpretation,
measures and guardrails in its workspace. It infers an objective on successful
absence, not on a failed read. Changing intent does not redeploy decisions.
Any proposed executable must still target one exact accepted version.

### Identity Model

The decision name is the user-owned identity of the logical decision:

```text
decisionName = "tetris.dropInterval"
```

The contract digest identifies one exact named contract:

```text
contractDigest = digest(canonical({
  authority,
  name,
  expression_syntax,
  attributes,
  result,
  authoredExecutable?
}))
```

The digest commits to the bound authority and decision content. Changing the decision
name, expression syntax, attribute or result schema, default, rule name,
`when` condition or expression, or returned behavior produces a new digest.

Descriptions are non-semantic and do not affect the digest, including
`description` annotations nested inside JSON Schemas. Formatting, comments,
attribute list order, and deployment metadata also do not change the
digest. Canonicalization applies these collection rules:

- attribute declarations sort by unique `name`;
- JSON Schema `required` arrays sort by UTF-16 code units, including in
  nested value schemas;
- authored and generated executable rules preserve authored order because the
  first matching rule wins; and
- arrays used as literal values, defaults, or schema-valid application data
  preserve element order.

Ordered collections do not gain a second `priority` field. Their array
position is the single source of precedence.

Expression canonicalization must use the accepted CEL profile and canonical
expression text rather than raw author formatting. Its checked protobuf is
validated derived storage data, not an additional identity input. The v5
digest profile fixes the internal attribute semantics, including `_random`;
changing those semantics requires a versioned identity profile.

The identity model has two levels:

| Identity | Meaning |
| --- | --- |
| `decisionName` | Stable, user-facing identity of the logical decision. |
| `contractDigest` | Exact identity of one immutable atomic contract declaration. |

The server never resolves an implicit latest contract for a runtime request.
Application code carries the digest derived from the exact decision contract
with which it was built.

Flaggo does not infer compatibility between contract digests. An older digest
retains its existing activation for applications still carrying that digest;
the new digest begins its own executable-generation lifecycle.

## Decision Executable

A `DecisionExecutable` is immutable, bounded behavior that conforms to one
exact decision contract. It consumes the contract's `RuntimeInput` and
produces its `RuntimeDecision`.

Its conceptual shape is:

```yaml
contractDigest: sha256:...
kind: rules

rules:
  - name: high-pressure
    when:
      expression: attributes.board_pressure_mean_5s >= 0.75
    return:
      value: 250

  - name: level-adjustment
    when:
      expression: attributes.current_level >= 10
    return:
      expression: 1000.0 - double(attributes.current_level) * 25.0
```

```text
DecisionExecutable + RuntimeInput
  -> RuntimeDecision
```

A decision executable must:

- bind to exactly one `contractDigest`;
- use the `expression_syntax` pinned by that contract;
- accept only runtime input permitted by that contract;
- produce only results permitted by that contract;
- satisfy the contract's attribute and result schemas, default, and
  executable-kind semantics;
- execute within declared resource and capability bounds;
- avoid request-time evidence queries or asynchronous analysis; and
- produce the same runtime decision for the same executable and runtime input.

Any value that may influence the result, including time or caller state, must
be explicit in `RuntimeInput` or immutable executable content. It cannot come
from undeclared ambient state.

The initial executable kind is `rules`. Its rules are ordered, contain only
deterministic `when.expression` conditions, and return exactly one literal
`value` or deterministic `expression`. Natural-language `condition` fields
never appear in a `DecisionExecutable`; Executable Generation must resolve
them before producing a candidate.

A rule is eligible only when every attribute referenced by its `when`
expression and return expression is present. The first eligible matching rule
wins. If no rule matches, runtime returns the bound contract's
`result.default`.

The automatically generated default executable is the empty rule set:

```yaml
contractDigest: sha256:...
kind: rules
rules: []
```

It deterministically reaches the contract default for every runtime input.

The following terms describe representations or lifecycle roles of this
primitive rather than separate decision primitives:

| Term | Meaning |
| --- | --- |
| `AuthoredExecutable` | Optional source representation contained in `DecisionContract` and supplied to executable generation. It may differ from Flaggo's internal executable representation. |
| `DefaultExecutable` | Constant executable generated and activated automatically from `result.default` so every accepted contract is runtime-ready. |
| `CandidateExecutable` | Immutable generated executable that conforms to one contract but is not yet active. |
| `ActiveExecutable` | Candidate executable selected as runtime authority for its exact contract digest. |

Compilation may translate an `AuthoredExecutable` into a different internal
representation. Evidence-based analysis may generate that internal
representation directly. Once generated, both paths produce the same
`DecisionExecutable` primitive and follow the same validation and activation
boundary.

Authored, evidence-based, and default origin is generation provenance rather
than executable type. Origin does not change runtime evaluation semantics.

### Identity Model

The executable digest identifies one exact executable bound to one exact
contract:

```text
executableDigest = digest(canonical({
  contractDigest,
  kind,
  rules
}))
```

`contractDigest` already commits to `expression_syntax`, attribute and result
schemas, default behavior, and internal-attribute semantics. `kind` and
canonical ordered rules identify the remaining executable behavior.

Provenance such as default, authored, or analyzed origin; analysis method;
evidence references; timestamps; and activation attempts is recorded
alongside the executable but does not alter its semantic identity.

The identity model has two linked digests:

| Identity | Meaning |
| --- | --- |
| `contractDigest` | Exact contract to which the executable must conform. |
| `executableDigest` | Exact immutable executable semantics under that contract. |

Including `contractDigest` in executable identity prevents an executable from
being silently reused under another contract, even when its executable body is
byte-for-byte identical.

`CandidateExecutable` and `ActiveExecutable` retain the same
`executableDigest`. Activation changes the executable's lifecycle role, not
its identity or content.

Server-generated record IDs may identify deployment, generation, or
activation events, but they do not replace these semantic identities.

## Primitive invariants

1. `decisionName` identifies the user-owned logical decision.
2. `contractDigest` identifies one exact scoped decision contract, including
   optional authored rules.
3. `executableDigest` identifies one immutable executable bound to one exact
   contract digest.
4. A decision contract never contains active runtime authority.
5. A decision executable never widens or changes its decision contract.
6. Authored and evidence-based generation produce the same executable
   primitive.
7. Every generated executable contains deterministic behavior only and inherits
   one top-level contract `expression_syntax`.
8. Candidate and active are lifecycle roles of one executable identity.
9. Activation does not mutate executable content or identity.
10. Flaggo does not infer compatibility across contract digests.
11. Runtime behavior depends only on the active executable and complete
    runtime input, including SDK-generated internal attributes.
12. Every accepted contract has an automatically activated default executable
    derived from `result.default`.

## Deferred Design Issues

The conceptual boundary is established. The following issues are
explicitly deferred:

1. **Natural-language rules.** Define generation, validation, and activation
   requirements for condition-only rules.
2. **Internal randomness.** Define the random source, distribution tests, and
   whether future stable bucketing uses another internal attribute.
3. **Evidence interpretation.** Define analysis-owned metric temporality,
   distribution interpretation, rates, aggregation, and value derivation from
   complete materialized candidates.
4. **Evidence correlation failures.** Define behavior for a missing or unknown
   decision ID, missing correlation attributes, attribute mismatch, or
   ambiguous evidence.

Activation actor roles, retention, and operational scheduling remain lifecycle
or service concerns rather than additional fields in this conceptual contract
shape.

## Related documents

- [Decision contract lifecycle](LIFECYCLE.md)
- [Runtime evaluation model](RUNTIME_EVALUATION.md)
- [Contract clients and Contract Service](../architecture/CONTRACT_SERVICE.md)
- [Decision authority](../architecture/AUTHORITY.md)
- [Runtime client and Decision Service](../architecture/RUNTIME.md)
