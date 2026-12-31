# Flaggo

**Flaggo helps applications improve runtime decisions by learning from
outcomes. No model call is needed to evaluate a decision.**

Should a worker run 16 jobs at once or 32? A growing queue might call for
more workers, or it might mean a downstream service is already overloaded.

Developers define the **decision**: what inputs are available, which values
are allowed and what to return by default. A **policy** selects a value
for the current conditions. Flaggo analyzes application telemetry in the
background and can propose a better policy.

## How the loop works

```text
Evaluation context + active policy -> value -> application chooses what to do
                                                            |
                                                            v
Activate an accepted policy <- validate a proposal <- analyze outcomes
```

The application requests an exact decision version. The same active policy
and complete inputs produce the same value. Only authorized activation can
change the active policy. A proposal is not a rollout, and a returned
value is not proof that the application used it.

The current local stack supports authored policies, deterministic evaluation,
telemetry collection, asynchronous analysis and automated activation.
The [application-level redesign](docs/design/architecture/APPLICATION_ANALYSIS.md)
extends learning across related decisions and concurrent releases.

## Where Flaggo fits

Flaggo is for contextual, high-change runtime choices where explicit contracts,
observable outcomes, and governed activation are better than fixed thresholds
or manually operated configuration. Feature-flag and configuration-like
decisions are one application of this model, not its entire purpose.

It is not a general-purpose agent task runner, an LLM call on every request,
or a replacement for application execution. Not every branch should become
a decision call, and not every decision needs AI. The application still owns
what happens after receiving a result.

## Try the playground

![Flaggo Tetris playground showing gameplay, active policies, and asynchronous analysis](image.png)

*Flaggo in action: human and autonomous gameplay produce evidence;
asynchronous analysis proposes candidate policies. Only activated policies
affect subsequent evaluations. Tetris demonstrates the control
loop, not a proven optimal policy.*

Run the browser playground to play Tetris and observe a complete local
decision/evidence/analysis/activation loop. Tetris demonstrates the architecture;
it is not the product boundary.

Prepare the [Python analysis environment](examples/README.md#python-environment-for-live-analysis)
first. From the repository root, configure BYOK with an OpenAI-compatible
endpoint and launch the playground:

```powershell
npm ci

$env:FLAGGO_ANALYSIS_INFERENCE = "byok"
$env:FLAGGO_ANALYSIS_BYOK_WIRE_API = "responses"
$env:FLAGGO_ANALYSIS_MODEL = "<model-or-deployment-name>"
$env:OPENAI_BASE_URL = "<openai-compatible-api-base-url>"
$env:OPENAI_API_KEY = [System.Net.NetworkCredential]::new(
    "", (Read-Host "Provider API key" -AsSecureString)
).Password

npm run tetris:playground
```

Set your provider's full API base URL and model (or deployment name), and run
in the same terminal. Never commit your API key. BYOK uses the Copilot
SDK/runtime without GitHub authentication or fallback.

See [inference configuration](examples/README.md#inference-for-live-analysis)
for protocol options and the GitHub-backed alternative (`GH_TOKEN` or
`GITHUB_TOKEN`), or the [BYOK guide](apps/async-analysis/README.md#byok-inference)
for supported endpoints, credential limits, and validation status.

Play the human game alongside ten autonomous greedy-player
slots, with three bot sessions visible at a time. Use `--mode=benchmark` for the separate credential-free,
deterministic controlled comparison. The launcher starts pinned Collector and
Grafana LGTM containers plus all real Flaggo services and prints dynamic
loopback URLs. See the
[playground guide](examples/tetris-playground/README.md) for the telemetry
boundary, Copilot mode, retained diagnostics, and verification workflow.

For a terminal integration, see the
[interactive Tetris guide](examples/tetris-integration/README.md).

## Learn more

- [Manifesto](docs/MANIFESTO.md): why learn between decisions
- [Product vocabulary](docs/VOCABULARY.md): decisions, policies and outcomes
- [Documentation home](docs/README.md): product and technical guides
- [Architecture overview](docs/design/architecture/OVERVIEW.md)
- [Application boundaries and lifecycle](docs/design/architecture/APP_BOUNDARIES.md)
- [Project roadmap](https://github.com/users/hahahahahaiyiwen/projects/3)
- [Contributing](CONTRIBUTING.md): development and verification

## Repository layout

```text
apps/          Runnable application composition roots
modules/       Internal business capabilities and owned ports
packages/      Reusable SDK and data-contract packages
contracts/     OpenAPI, JSON Schema, OTel profiles, fixtures, and conformance
tests/         Cross-module and end-to-end verification
examples/      Integrations and showcase links
deploy/        Fixture-container assets; production service topology is deferred
tools/         Repository development commands
docs/          Product, architecture, scenarios, and boundary designs
```

All Flaggo service processes are Rust binaries; normal builds and launchers
require no .NET SDK or runtime. Logical architecture is defined by service and
store ownership, not by the binary count. Prefer the smallest complete end-to-end behavior over
speculative platform breadth.
