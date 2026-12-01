# Single-worker CFP implementation specs

These specifications describe one worker processing multiple leases. Cross-worker
balancing, generic takeover, and native or Go implementation remain deferred.
The topology design permits recovery authority for a suspended parent, but that
authority cannot process source data. The storage and diagnostics specifications
describe FFI constraints without authorizing foreign-provider implementation.

Each header records readiness, revision, implementation state, and validation
evidence. Ready means the design is ready for implementation, not that it has
been implemented or verified. Historical evidence applies only to its recorded
revision and scope. Untracked placeholders remain drafts.

1. `01-public-api-and-configuration.md`
2. `01a-lease-store-abstraction.md`
3. `02-workload-initialization.md`
4. `03-single-lease-ownership.md` - acquisition, heartbeats, release, and ownership loss.
5. `04-single-batch-eager-processing.md` - change feed polling, SDK callbacks, acknowledgment, and Eager checkpoints.
6. `05-shutdown-and-restart.md` - cancellation and cleanup by worker activity, followed by restart.
7. `06-topology-changes.md` - handling partition splits and partition merges.
8. `07-deferred-persistence.md` - persisted-processing-time checkpoint gate, coalesced safe progress, and final flush on cancellation.
9. `08-health-and-persistent-failures.md` - one latest failure per lifecycle phase per worker run, snapshot access across SDK and FFI boundaries, and application logs for history.

Batch processing depends on lease ownership. Verifying ownership alone does not
establish that callbacks or checkpoints work correctly.

Initialization and ownership depend on the lease-store contract. The public
API can be scaffolded first, but its storage input must be reviewed against
that contract before API approval.

## Contract authority

The specifications explain observable behavior and the reasons for required
ordering. They are not line-by-line coding plans. A description of a state does
not require a matching enum, persisted phase field, or function. Implementers
may choose the internal organization as long as it preserves the contract.

Contract sections and acceptance assertions are normative. Sections marked
Informative explain examples, precedents, or test execution. They add no runtime
behavior. Required APIs, persisted schemas, operation ordering, and resource
bounds are constraints, not suggestions. Unspecified internal mechanisms remain
implementation choices. An unresolved proposal is not an approved default.

| Rule | Authoritative definition |
| --- | --- |
| Public configuration, defaults, and open API decisions | `01-public-api-and-configuration.md` |
| Provider interface, conditional outcomes, and version guarantees | `01a-lease-store-abstraction.md`, sections 2-3 |
| Bootstrap, identity, record tags, and initial coverage | `02-workload-initialization.md`, sections 1-5 |
| Acquisition authority, lease-operation timing, retries, release mutation | `03-single-lease-ownership.md`, sections 2-3 |
| Source reads and retries, typed dispatch, and Eager acknowledgment | `04-single-batch-eager-processing.md`, sections 2-4 |
| Cancellation admission, Eager stop, cleanup ordering, restart | `05-shutdown-and-restart.md`, sections 1-9 |
| Topology handoff records, ordering, recovery, stage deadlines | `06-topology-changes.md`, sections 1-6 |
| Deferred gate, progress snapshots, final flush, split-link exception | `07-deferred-persistence.md`, sections 1-5 |
| Failure snapshots, customer dimensions, and logging | `08-health-and-persistent-failures.md` |

Each topic has one authoritative definition. Other specifications explain its
application rather than introduce a competing policy. If requirements conflict
or a bound is missing, report the gap instead of choosing a value or treating
current code as approval. An open decision blocks its affected surface and
dependents, not unrelated work. Do not invent signatures or layouts to bypass it.
Implementation plans remain separate from these contracts.

## Shared validation and reporting

Acceptance cases are planned requirements, not claims of execution.
Passing a fixture does not resolve an open design decision, and an unresolved service
result does not by itself make a precise requirement ambiguous.

- Use existing SDK, driver, in-memory, topology, and fault-injection fixtures.
  Assert actual delivery, storage, authority, and lifecycle outcomes.
- For Rust changes, run scoped formatting and builds, all-feature tests,
  Clippy with all features and targets, documentation, and required API and analyzer checks.
  Check Markdown, spelling, and links for documentation changes.
- Record commands, target SHA and spec revision, flags, counts, limitations, mode, source
  backend, and lease provider. Distinguish compiled-only, ignored, unexecuted,
  local, emulator, native ABI, host integration, and actual service coverage.
- Live tests and resource operations require established authorization. A planned case
  grants none. Use finite deadlines, preserve supplied-client and account settings,
  and clean up only test-owned resources.
