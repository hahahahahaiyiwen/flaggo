# Async Analysis

The worker polls **applications**, not the latest contract per name. It reads
Management v5 and materialized telemetry, runs an analyst off the request path,
and may submit inactive Candidates. It never activates an executable.
See [application analysis](../../docs/design/architecture/APPLICATION_ANALYSIS.md)
and the [workspace contract](../../modules/analysis-workspace/README.md).

## Local setup

Start Contract Service and materialization first. The evidence database must
exist. Configure one or more explicit application grants, for example:

```powershell
$env:FLAGGO_ANALYSIS_APPLICATIONS = @'
[
  {
    "scope": {"tenant":"local","application":"sender","environment":"test"},
    "telemetryGrants": [
      {"legacy":{"signal":"log","instrumentationScope":"@flaggo/sdk","signalName":"flaggo.decision.received"}}
    ]
  }
]
'@
cargo run --locked -p flaggo-async-analysis
```

Each scope must be unique. Choose [source grants](../../modules/evidence-store/src/telemetry.rs)
for the actual producer trust class, including SDK receipts for activity and
the ordinary signals the analyst may investigate. `legacy` here means the
local receiver's unknown producer class, not permission to read backend or
browser signals. Browser grants require an exact target. Grants do not come
from traffic, a decision definition or the analyst. A denied activity read
defers work rather than declaring the version dormant.

The default Copilot SDK provider uses GitHub login (`GH_TOKEN`, `GITHUB_TOKEN`
or the logged-in user) and optional `FLAGGO_ANALYSIS_MODEL`. For an
OpenAI-compatible endpoint set `FLAGGO_ANALYSIS_INFERENCE=byok`,
`FLAGGO_ANALYSIS_MODEL`, `OPENAI_BASE_URL`, `FLAGGO_ANALYSIS_BYOK_WIRE_API`
(`responses` or `completions`) and `OPENAI_API_KEY`. Only loopback permits
HTTP or a missing key. Use process-only credentials. Model inputs can contain
application data; use only an authorized provider.

| Setting | Default | Meaning |
| --- | --- | --- |
| `FLAGGO_DATABASE_URL` | `sqlite://flaggo.db` | Read-only evidence store |
| `FLAGGO_CONTRACT_SERVICE_URL` | `http://127.0.0.1:5000` | Management base URL |
| `FLAGGO_ANALYSIS_WORKSPACE_ROOT` | `./flaggo-analysis-workspaces` | Durable local application state |
| `FLAGGO_ANALYSIS_COPILOT_HOME` | `./flaggo-analysis-copilot` | Local SDK state |
| `FLAGGO_ANALYSIS_MAX_AGENTS` | `1` | Maximum concurrent application polls |
| `FLAGGO_ANALYSIS_POLL_INTERVAL_MS` | `5000` | Check for recovery and due work |
| `FLAGGO_ANALYSIS_CADENCE_SECONDS` | `3600` | Time from run finish to next run |
| `FLAGGO_ANALYSIS_RUN_TIMEOUT_SECONDS` | `1200` | Wall-clock run budget including waits and downtime |
| `FLAGGO_ANALYSIS_RUN_MAX_ATTEMPTS` | `8` | Durable budget including failed starts |
| `FLAGGO_ANALYSIS_MIN_DELAY_SECONDS` | `60` | Shortest observation request |
| `FLAGGO_ANALYSIS_DEFAULT_DELAY_SECONDS` | `300` | Wait when an observation request omits delay |
| `FLAGGO_ANALYSIS_MAX_DELAY_SECONDS` | `900` | Longest observation request |
| `FLAGGO_ANALYSIS_QUERY_MAX_ROWS` | `1000` | Rows per read |
| `FLAGGO_ANALYSIS_QUERY_MAX_BYTES` | `1048576` | Encoded row bytes per read |
| `FLAGGO_ANALYSIS_QUERY_TIMEOUT_MS` | `20000` | Per-query and per-HTTP-request timeout |
| `FLAGGO_ANALYSIS_PYTHON` | Checkout `.venv` Python | Interpreter with [local dependencies](requirements.txt) |
| `FLAGGO_ANALYSIS_PYTHON_TIMEOUT_SECONDS` | `60` | Per-cell deadline including SQL calls |
| `FLAGGO_ANALYSIS_PYTHON_MAX_OUTPUT_BYTES` | `16384` | Combined stdout/stderr capture per cell |

## Application analyst

The [round instructions](../../modules/analysis-agent/agent/prompts/application.md)
guide the analyst through prior predictions, telemetry discovery, interacting
decisions and comparisons across releases. A receipt is not proof of use;
compare actual application and later outcomes before attributing improvement.

`objective` rechecks the latest stored interpretation against the same
requirements as a new revision and this attempt's declaration. An invalid
revision stays in history for sealed submissions but cannot support new work.
`revise_objective` preserves the declaration verbatim or records
an inference with supporting references. A changed declaration requires a new
interpretation even for no change. With no declaration and no credible goal,
return `InsufficientEvidence`, explaining the gap and what to observe next.
The worker accepts no other judgment without a current interpretation.

Before `propose_executable`, read `get_policy` for that exact target in this
attempt. A read of another version is not sufficient. The host checks the
objective and target, not the truth of an analyst's causal claims. Contract
Service validates rules against the bound definition. Admission does not
authorize activation.

## Scheduling and recovery

The first run is due immediately. A busy workspace defers only that scope.
Each attempt gets a fresh session and scoped files and tools. Reports, notes,
objective revisions and saved inputs survive restarts. `Observe` commits a
report and releases the claim until due; resumption reports the actual wait.
`Conclude` does not require a Candidate. A failed attempt retries the same
round within budget. Explicit shutdown interrupts active analysis.

`list_decisions` refreshes all catalog pages, activity and observed releases.
The assessment retains the last successful analyst refresh. When a release
query hits its limit, `observed_releases_truncated` marks the partial list in
observations, reports and proposal manifests. Activity uses a separate aggregate.
`get_policy` reads a definition and active rules by exact target. An accepted
version can receive a new proposal only with a qualifying receipt in
`(now - 24h, now]`. Missing traffic never retires a contract. A rollout does
not stop a round. Pending submissions are reconciled before scheduling, even
during waits or after a run ends. Retries reuse the sealed target, rules,
proposal ID, attempt and manifest. A conflict leaves that target pending
without blocking other targets or scheduling. A definitive rejection ends
that submission. If Management denies submission (including a hidden
`resource-not-found`), restore authorization and restart the worker to retry
pending seals. Activation remains independent.

Python is **trusted local execution, not a sandbox**. Use an isolated host
with appropriate OS access. A temporary process and directory are scoped to
one attempt. `sql(statement)` calls the host's live read-only store with the
same grants and bounds as `run_sql`. Completed cell IDs return saved results;
an uncertain cell is never automatically executed again. Variables do not
survive process loss. Save durable notes in `/workspace/analysis`.

## Observability

Service `flaggo-async-analysis` uses scope `flaggo.async-analysis`. Application
spans identify tenant, application and environment. Round spans add run,
round and attempt. Admission events identify the exact contract name, digest,
proposal, recovery flag and outcome. `flaggo.analysis.application.polls`
and `flaggo.analysis.application.duration` (seconds) use bounded outcomes,
not identity dimensions. Standard OTLP/HTTP endpoint settings enable export.
Do not put prompts, evidence, credentials or workspace contents in logs.
