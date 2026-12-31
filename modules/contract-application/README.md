# Shared contract application

`flaggo-contract-application` owns the scoped **v5** management HTTP routes,
validation, default/authored compilation, Candidate admission policy, management
projections, activation worker and observability. It depends on public domain
types and `ContractAuthority`, not SQLx, SQLite, host paths or runnable apps.

Construct `ContractLifecycle::new(Arc<dyn ContractAuthority>)` and pass it to
`router` (with `RequestSecurity`) and `worker::ActivationWorker::new` (with
its own `CandidateAuthorizer`). `CandidateActor` binds a principal to the
deployment's operation policy. The HTTP principal comes from middleware;
configure the worker principal explicitly, never from proposal provenance.
One adapter owns the whole authority transaction domain.
The shared [authorized request-admission hook](../hosting/README.md#authorized-request-admission)
runs before handler validation or lookup, including HEAD and paginated catalog
reads. It is separate from Candidate admission: metered adapters charge accepted
authorized attempts even when the handler later returns an error. Existing
security adapters remain non-metered by default; health is excluded.
`publish_ready` commits full-resource ownership, immutable acceptance,
bootstrap activation and current selection together. `admit_candidate` checks
the exact scoped version before retry lookup in the same transaction as insertion.
Candidate writes recheck the actor's permission under the write fence, without
charging request quota again. Activation never depends on submission permission.
Workspace claims are internal to Analysis, not an admission precondition.
Validation and compilation happen before these semantic commands, not inside
provider-specific copies of service rules.

`objective` and `replace_objective` read and replace only the owner's verbatim
declaration. Successful absence is explicit null; errors propagate. Analysis
owns interpretation. `catalog` pages through all accepted versions in scope
and resolves each active digest independently, not via the current pointer.

The local app uses `SqliteContractAuthority` without a workspace provider.
Local `TrustedLocal` authentication is not hosted identity qualification.
See the [extraction record](../../docs/design/architecture/CORE_EXTRACTION.md).
