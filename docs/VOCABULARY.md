# Flaggo product vocabulary

Use these terms in the README, guides, SDK documentation and product UI.
When showing code, requests or diagnostics, use the actual identifiers from
the [versioned interfaces](../contracts/README.md). This guide names concepts;
it does not rename fields or introduce API aliases.

## Making a decision

| Term | Meaning | Worker example |
| --- | --- | --- |
| Decision | A named question the application asks at runtime. | How many jobs can run at once? |
| Decision definition | The scoped name, declared inputs, output constraints, default value and optional authored rules. | `concurrency` accepts two booleans and returns an integer from 1 to 32. |
| Evaluation context | The input values the application supplies for this evaluation. | The queue is growing; downstream capacity is available. |
| Default value | The defined result when no policy rule matches. It is not an SDK error fallback. | 16 |
| Policy | The logic that selects an allowed value from the inputs. | Return 32 if both conditions hold; otherwise return 16. |
| Evaluation | Applying the active policy to the complete runtime input. | Flaggo returns 32. |
| Outcome | What happened in the application afterward. | 95% of jobs finished on time. |

Use **input** for a declared attribute, **output** for the permitted result
type and range, and **value** for one answer. The complete runtime input
also includes any SDK-supplied evaluation data. Application telemetry is
not an implicit input. A **decision receipt** records the evaluation, not
whether the application used the value or what effect it had.

## Changing behavior

| Product term | Technical reference | What it identifies |
| --- | --- | --- |
| Decision definition | `DecisionContract` | The interface the application agrees to use. |
| Decision version | `contractDigest` | One immutable scoped definition. |
| Policy | `DecisionExecutable` | Immutable evaluation logic for one decision version. |
| Policy version | `executableDigest` | One exact policy, not a sequence number. |
| Initial policy | Default or authored executable | Behavior established when the decision version is first deployed. |
| Candidate policy | Candidate executable | A proposed policy; acceptance (admission) records it without making it active. |
| Active policy | Active executable | The policy selected by activation for that decision version. |

**Activation** changes which policy serves a decision version. It can be
automated when authorized. Acceptance does not mean activation, and
activation does not prove improvement.

Changing a learned threshold from 32 to 24 can change the policy version
without changing the decision version. Adding a required input changes the
definition, as does changing its authored rules. An **application release**
is a separate identity: two releases can use the same decision version, and
two decision versions can serve different callers at the same time.

## Learning from outcomes

In the [application-level design](design/architecture/APPLICATION_ANALYSIS.md),
learning is scoped to a tenant, application and environment.

- **Application objective** describes the outcome to improve. An **owner
  declaration** is the owner's original wording, when supplied.
- **Working objective** is the analyst's revisable interpretation, including
  measures, assumptions, unknowns and **guardrails** (outcomes that must
  stay within limits). If no declaration exists, label any inferred goal
  as inferred. A failed read does not establish absence. Neither an objective
  nor an inference grants permission to activate a policy.
- **Telemetry** is what the application and SDK report. **Evidence** is
  what those observations support about a specific question, including their
  limitations. An **experiment** deliberately compares alternatives; a
  before-and-after chart alone does not establish causation.
- **Analysis workspace** holds knowledge across investigations. A **run**
  is one bounded investigation, a **round** is one step that can request
  more observations, and an **attempt** is one execution of a round.

## Writing for developers

Prefer "Which policy returned 32?" to "Which executable produced the
runtime decision?" In a diagnostic, show the exact `contractDigest` and
`executableDigest` so the developer can identify both versions.

Use **rule** for one condition and result within a policy. Use **feature
flag** when the decision really controls feature availability. Neither
term describes every policy. Reserve **heuristic** for discussing a
particular learning method or rule of thumb.
