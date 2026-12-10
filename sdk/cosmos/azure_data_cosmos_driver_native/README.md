<!-- cspell:ignore azurecosmosdriver cdylib staticlib corrosion cbindgen ctest dotnet pinvoke pinvokeimpl pkgconfig cgo ctypes findlibrary ldflags downcallhandle nativelinker symbolloader symbollookup invokeexact byref byrefparam dllimport unmanagedfunctionpointer extern jna jansi callconv dlopen dlsym fixedstring nullable lifo lpdouble lpwchar lpwstr ptypes ofvoid invokestatic linkedhashmap nonblocking jvmti addr gchandle -->

# Azure Cosmos DB Driver — Native C Bindings (`azure_data_cosmos_driver_native`)

C ABI wrapper around [`azure_data_cosmos_driver`](https://github.com/Azure/azure-sdk-for-rust/tree/main/sdk/cosmos/azure_data_cosmos_driver),
designed for cross-language SDK reuse (.NET, Java, Go, Python, native C/C++).
The full design is in
[the native wrapper specification](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0019-native-wrapper.md);
the picture-first overview is in
[the native async invocation overview](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0020-native-async-invocation.md);
this README is a short orientation and a quick-start for each supported
binding language.

See the [Cosmos SDK project documentation](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/README.md) for the broader
project and architecture context.

The native SemVer and C FFI compatibility policy, implemented Rust release
gates, and proposed downstream and host-SDK propagation model are documented in
[Native driver versioning and releases](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/azure_data_cosmos_driver_native/docs/NATIVE_VERSIONING_AND_RELEASES.md).
Release operators should follow the
[native driver release guide](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/azure_data_cosmos_driver_native/docs/RELEASE_GUIDE.md).

## What this crate ships

- A `cdylib` + `staticlib` named `azurecosmosdriver`
  (`libazurecosmosdriver.{so,dylib,dll}`).
- A C header at [include/azurecosmosdriver.h](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/azure_data_cosmos_driver_native/include/azurecosmosdriver.h),
  regenerated on every build and **checked in** so language-binding consumers
  can vendor it without a Rust toolchain.
- A small C test harness under [c_tests/](https://github.com/Azure/azure-sdk-for-rust/tree/main/sdk/cosmos/azure_data_cosmos_driver_native/c_tests) driven by CMake +
  [corrosion](https://github.com/corrosion-rs/corrosion).

## Status

The wrapper supports end-to-end CRUD against a real Cosmos account. The
remaining items below are surface-area additions on top of a functional core.
See [the spec](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0019-native-wrapper.md)
for the full design.

### Capability matrix (current)

| Capability | Status |
| --- | --- |
| Master-key authentication | ✅ |
| AAD token-credential authentication | ✅ via host credential bridge |
| Resource-token authentication | ⏳ follow-up |
| Sync driver creation (`_blocking`) | ✅ |
| Async driver creation (`_submit`) | ✅ |
| Same-endpoint clients sharing cached container references | ✅ runtime-owned container cache |
| Sync + async `resolve_container` | ✅ |
| Single + hierarchical partition keys | ✅ |
| Item-CRUD operations (read / create / upsert / replace / delete) | ✅ |
| Item PATCH | ✅ (preview exposure is controlled by the consuming SDK) |
| Container-CRUD operations (read / replace / delete) | ✅ |
| Database + account-scope operations | ✅ |
| `cosmos_submit_singleton_operation` (point ops) | ✅ |
| `cosmos_submit_operation` (legacy feeds) | ✅ with explicit errors for unrepresentable results |
| Response status / RU / body / activity-id / session-token / etag / continuation | ✅ |
| Retained query/read-feed/change-feed cursors | Supported through `cosmos_cursor_*` |
| Read-many with optional scoped filters | `cosmos_read_many_open_submit` uses the retained cursor lifecycle |
| Multi-part response body iteration | All buffers in cursor completions |
| Diagnostics accessors | Supported through completion diagnostics |
| Patch instruction builder | ⏳ planned |
| Transactional batch sub-operation builder | ⏳ planned |
| Custom per-operation request headers | ✅ via `cosmos_CosmosOperationOptions.custom_headers` (array of `cosmos_CosmosHeaderKv`) |
| Driver fault injection | Supported through `cosmos_driver_options_config_t` |

## Runtime and client configuration

Zero-initialize `cosmos_runtime_options_t` and
`cosmos_driver_options_config_t`, then pass them to `cosmos_runtime_build` and
`cosmos_driver_options_build`. These are the only runtime/client configuration
records and builders; they have no default helpers, version-specific variants, or
size/version headers. Pass a NULL options/config pointer to use defaults.
Fault-injection rule records retain their own size/version headers; set
`fault_injection_rule_stride` only when supplying rules. The optional error
output receives a rich error when available; free it with `cosmos_error_free`.
Validation failures return a status without a rich error. Runtime fields expose
identity, transport/pooling, and diagnostics defaults/retention. Client fields
expose regions, fault-injection rules, resource-name validation, topology/failover,
ordered bootstrap backups, and independent identity. Both accept the existing
optional `cosmos_operation_options_t` pointer; NULL inherits.
All borrowed strings, arrays, rules, and operation options are copied during
construction. Preserve explicit optional numeric, duration, and tri-state values;
zero initialization leaves those fields unset.
Native builders retain environment/default precedence and validation.
NULL/0 client identity inherits the runtime identity; non-NULL/0 omits the suffix for that client.
Backup endpoint NULL/0 inherits the account list; non-NULL/0 clears it.

Exact endpoint-unavailability TTL, throttle-wait, and hedge-threshold defaults
live only on `cosmos_operation_options_t` as `cosmos_duration_t` fields:
`endpoint_unavailability_ttl`, `max_throttle_retry_wait_time`, and
`hedge_threshold`. Configure them through the `operation_options` pointer on
runtime or client options; NULL inherits. `is_set` distinguishes unset from an
explicit zero duration and must be 0 or 1; an explicitly set hedge threshold
must be positive.
Nanoseconds must be less than 1,000,000,000 and unset payloads must be zero.
Monotonic-clock overflow and native option bounds are rejected. The configuration
and exact-duration changes are pre-adoption; no compatibility commitment was
made for those configuration APIs. Unrelated legacy records and entry points
keep their published layouts and meanings.

These configuration and exact-duration changes require a matching newly built
native library and header. The published v0.4.0 platform modules use the previous
released configuration layouts, which predate this configuration surface. A local build is not a
published platform-module/header/checksum/provenance release.
Use release builds for distribution. Debug driver builds can reject differing
process-wide CPU sampling intervals with a runtime-construction error; release
builds retain the first initialized interval, as in the published driver.

## Feed ranges

`cosmos_feed_range_t` is a caller-constructible value containing two counted
`cosmos_string_view_t` bounds: `min_inclusive` and `max_exclusive`. There are no
native range constructors, parsers, comparison helpers, or destructors.
Hosts can construct the full range as `""..FF` and serialize bounds locally.
Inputs accept either hexadecimal case; outputs use uppercase and preserve
trailing zero bytes. Comparison ignores case and trailing zero bytes:
`3A00` and `3A0000` denote the same EPK. Equal bounds denote a point;
other ranges use half-open `[min, max)` semantics.

Discover ranges with `cosmos_container_read_feed_ranges_submit` on an ordinary
completion queue. A failed refresh can return cached ranges. Read the result
using `cosmos_completion_feed_ranges`, which borrows a contiguous `ranges` array
and `count` from the completion. Each entry is a `cosmos_feed_range_t`.
Copy bound bytes before `cosmos_completion_queue_free_completions`; never free
the list, entries, or strings separately. Repeated accessor calls do not detach
anything. An empty successful list has `count == 0` and `ranges == NULL`;
a NULL list means no discovery result.

For partition-key-derived bounds, `cosmos_feed_range_for_partition_key` uses
the container definition and fills `cosmos_feed_range_owned_t { range, storage }`.
The views borrow from one `cosmos_bytes_t` buffer containing `min\0max\0`;
their lengths exclude the terminators. Copy the bytes before freeing storage
with `cosmos_bytes_free`, or keep storage until submit returns. Free it once;
copying the output struct does not create another owner.

For queries or change feeds, set `operation.feed_range` to a bounds value.
Submit synchronously copies and validates it; malformed or inverted bounds
fail before dispatch. The empty minimum requires a non-NULL, zero-length view.
Bounds alone never carry logical identity. To target a logical key or prefix,
supply `operation.partition_key` or inline `partition_key_components`.
Bounds and a key are mutually exclusive: supplying both fails synchronously,
even for identical or padding-equivalent bounds.
With neither input, the operation targets the full range.
Explicit equal-bound EPK ranges are rejected by query and change-feed planning;
complete logical keys remain supported. Do not widen a rejected range.

To resume, callers must reuse the same container, query, and feed scope.
Client-issued checkpoints validate operation kind, container RID, and change-feed
mode, but do not record or generally validate the original scope. Changing the
scope can expand or otherwise change the resumed work without an error.
Streaming `ORDER BY` checkpoints with a query fingerprint are an exception:
they validate the query and scope; older ones without it only check saved-range
containment and pipeline shape. Opaque server tokens are passed through only
where supported and do not provide client-side scope validation.

These bounds were introduced in native 0.4.0; 0.3.x used opaque range handles.
`cosmos_cursor_request_init` sets request `abi_version = 2`; version 1 is
rejected before nested pointers are read. Ordinary operation requests have no
version field: hosts must rebuild bindings and bundle the matching 0.5.0
header/library together, checking exact version and artifact hashes before use.
Dynamic loaders must check `cosmos_version()` before initialization.
Neither request size nor a pointer value identifies an old opaque range;
never pass one to these APIs. Local previews require their exact matching
header and library hashes, not just the version string.

## Typed creation throughput

For database and container creation, `cosmos_submit_singleton_operation_with_throughput_submit`
accepts `cosmos_throughput_options_t`. No initializer function is needed:

```c
cosmos_throughput_options_t throughput = {
    .struct_size_bytes = sizeof(cosmos_throughput_options_t),
    .abi_version = 1,
};
```

The size must cover at least the known record and must not exceed the actual
readable allocation. Any extension bytes beyond the known record must be zero;
the driver reads all declared extension bytes. The ABI version must be 1.
Throughput kind 0 is unset, 1 selects positive
`manual_throughput`, and 2 selects positive `autoscale_max_throughput`. Inactive
payloads must be zero; manual and autoscale settings cannot be combined. Autoscale
preserves absent or present-empty auto-upgrade policies, an optional nested
throughput policy, and the full `uint32_t` increment percentage. Presence flags
accept only 0 or 1; a nested policy requires its parent.

Positive-value validation at the ABI boundary is basic. Service-specific throughput
limits and policy constraints can still fail asynchronously and are reported in
the operation completion.

These are native typed request headers: inherited runtime/client custom headers
remain available, and typed throughput wins a conflicting header name. Do not
inject typed throughput through the replacement `custom_headers` map. NULL or an
size/version-stamped record with zero payload fields preserves the existing singleton
behavior. Zeroing the payload fields clears the typed override, not inherited custom
headers; keep the size/version fields valid. Inputs are copied before submit returns.
An inherited opposite-mode throughput header is rejected before dispatch, so
manual and autoscale headers are not sent together. Set options capture native
configuration at admission when the request did not supply a snapshot.
Use the existing operation `precondition_kind` and `precondition_etag` fields for
typed If-Match/If-None-Match conditions; they also preserve header inheritance.

These exports are available in the published v0.4.0 platform modules; use a
matching native library and header.

## Read-many cursors

Initialize `cosmos_read_many_request_t` with `cosmos_read_many_request_init`,
set its container, and select either key/id pairs (`selection_kind = 1`) or
partition keys (`selection_kind = 2`). Supply counted identities;
partition selections must leave each item id unset. Duplicate selections are
removed, empty selections read nothing, and missing items are omitted.

An optional scalar SQL predicate using alias `c` narrows the selection.
Bind values through the counted parameter array, with names including `@` and
values encoded as JSON. Filters cannot replace the selection. Full SELECT
queries, subqueries, projections, ordering, and aggregates belong in the query
API. Both selection modes support complete keys and nonempty hierarchical
prefixes. A prefix plus an item id returns every matching document across
descendant logical partitions, not necessarily one document. Overlapping
prefixes do not duplicate results, including across query batches. Empty keys
are rejected; an empty selection array reads nothing.

Only eligible unfiltered singleton selections with complete keys use point
reads. Prefix selections and filtered selections use queries, including on
containers whose final partition-key component is `/id`. When only that final
component is omitted in a key/id pair, the SDK completes it from the supplied id.

Submit through `cosmos_read_many_open_submit` on a cursor queue, then use the
existing Next, completion, and Free APIs. Input buffers can be released as soon
as submit returns. Pages expose every item buffer and remain valid until their
completion is freed, even after advancing or freeing the cursor.
Empty pages are not End. Results are unordered and not a transactional snapshot.

Durable checkpoints and resume are unsupported for both selection modes;
an unsupported checkpoint does not stop live iteration. The Rust SDK uses the
same plan, with an explicit `collect_all` helper for callers willing to buffer
all results in memory.

### Request unit cost

A point read of a roughly 1 KB item typically costs about 1 RU with Session or
Eventual consistency. Treat that as a reference, not a guaranteed read-many
charge per returned item. Stronger consistency, item size, index utilization,
filtering, and the number of contacted partitions can change the cost.

Partial hierarchical keys do not inherently offer an RU advantage. They select
a broader scope than complete keys and can require more requests and return
more items. Even a prefix/id pair can match several documents. Read-many routes
to relevant physical ranges and uses bounded query batches rather than one
unbounded selection expression, but still incurs query parsing and execution
cost. A broad prefix may span many or all physical partitions; adding a filter
does not guarantee that fewer returned items means a lower charge.

Use complete keys when known and when they express the intended selection.
Measure RU consumption across all pages and attempts using completion
diagnostics; the Rust SDK's `ReadManyResponse::request_charge()` reports the
aggregate for `collect_all()`. Neither lower RU consumption nor lower latency
relative to another API is guaranteed without measuring the workload.

## Building

Version **0.5.0** is a breaking C ABI revision. Check `cosmos_version()` against
`AZURECOSMOSDRIVER_H_VERSION` before any layout-sensitive call, including options
returned by value. Rebuild host bindings and vendor the generated header together
with the matching library; do not mix headers and libraries from different versions.

### Operation defaults and admission snapshots

The same `cosmos_operation_options_t` supplies request, driver and runtime defaults.
Initialize it with `cosmos_operation_options_default()`, not zero initialization:
negative numeric values inherit, while zero retry counts are explicit. The three
exact duration fields use `is_set` to distinguish unset from explicit zero;
hedge threshold must be positive.
Retry counts and throughput buckets accept the complete `uint32_t` range through
checked `int64_t` fields. Non-NULL, zero-length regions/headers clear inherited
collections. Throughput and throttle members inherit independently; binary flags
replace their whole group. Hedging environment overrides retain driver precedence.

Set `cosmos_runtime_options_t.operation_options` during construction or atomically
replace the complete runtime group with `cosmos_runtime_set_operation_options`.
NULL resets the defaults; rejected updates do not change them. Inputs are copied.

Before lazy initialization, call `cosmos_operation_options_snapshot_create` with
the runtime, client defaults and request overrides. It returns a resolved timeout
in milliseconds (-1 if absent) and an owned snapshot. Put the handle in
`cosmos_operation_request_t.options_snapshot`; the shared fields in `request.options`
are then ignored, but its query-plan mode still applies. Submit copies the snapshot,
so it may be freed immediately afterward. A driver from another runtime is rejected.
All native retries and client-side patch stages retain the same configuration
generation, including unset values and environment overrides.
Account metadata refreshes triggered during recovery also retain the admitted
throttle retry count and wait budget, including regional and HTTP-version fallback.
Independently scheduled background refreshes use current runtime defaults.

Cursor requests can carry the same admission snapshot in their common operation
fields. The cursor retains it across opening and page requests: the original
deadline includes time the host spends between pages, rather than restarting
for each page. A snapshot from another runtime is rejected before admission.

The snapshot starts its deadline at capture, deducting time spent in host
initialization before execution; it never restarts the full budget at submit.
Rust clamps configured latency below one second. Hosts may impose a stricter
context deadline independently. Bootstrap/metadata initialization remains separate
work, governed by the host's same deadline and the driver's metadata policy.

Endpoint-unavailability TTL is resolved per operation during routing without
mutating shared cooldown settings. The existing TTL environment variable is
captured at runtime construction; background probes retain their construction policy.

Drivers sharing a runtime reuse its container-reference cache, including name/RID
lookups and recreation refreshes. Cached references retain the credentials used
to create them, so same-account clients on one runtime must use compatible
credentials. Use separate runtimes when credential isolation is required.

Host-requested cancellation is not supported: dropping an in-flight driver future
can discard its diagnostics. The CANCELLED outcome and handle-state values remain
reserved. Hosts must retain operation cookies and drain terminal completions even
if their own callers stop waiting. Admission deadlines remain enforced separately;
an admission timeout does not guarantee partial driver diagnostics.

### Commands

```bash
# Rust side (produces the cdylib / staticlib and regenerates the header).
cargo build --release -p azure_data_cosmos_driver_native

# Same, but keep the system allocator instead of the default mimalloc.
cargo build --release -p azure_data_cosmos_driver_native --no-default-features

# C test harness (requires CMake ≥ 3.20 and a C compiler).
cmake -B build sdk/cosmos/azure_data_cosmos_driver_native
cmake --build build
ctest --test-dir build --output-on-failure
```

The Cosmos Azure DevOps CI pipeline runs the Rust unit tests and C ABI suite
on dedicated Linux, macOS, and Windows matrix legs whenever Cosmos CI runs,
including pull requests changing this crate. These legs enable the driver's
test-setup hook with `AZURE_COSMOS_NATIVE_TESTS=true`; other legs are unchanged.
C ABI results appear in the pipeline's Tests tab. These tests need no Cosmos
account credentials; supply-chain publishing remains manual-only.

The resulting shared library lands at:

- Linux:   `target/release/libazurecosmosdriver.so`
- macOS:   `target/release/libazurecosmosdriver.dylib`
- Windows: `target/release/azurecosmosdriver.dll`

Language bindings should either bundle the library next to their executable,
publish it to the system loader path, or use a per-language helper to point
at the build output (`LD_LIBRARY_PATH=…`, `[DllImport]` resolver, etc.).

## Retained feed cursors

Use `cosmos_cursor_*` for queries, read feeds, and change feed. The cursor retains
the driver's plan between pages, including buffered queries that cannot produce
a serialized continuation. See
[the cursor specification](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0029-native-feed-cursor.md)
for the complete contract.

Read feeds preserve the driver's existing scope limits: database/container and
single-partition item reads are supported; full-container item read-all returns
`400/20112` (fan-out required). The cursor does not add read-feed range traversal.

Initialize `cosmos_cursor_request_t` with `cosmos_cursor_request_init`, which
sets `abi_version` to 2. Open rejects version 1 before reading nested pointers.
Ordinary queries/read feeds use
`request.operation.kind`; change feeds set that kind to 0 and select
`change_feed_mode` (1: LatestVersion, 2: AllVersionsAndDeletes).
The fresh change-feed `start_from` values are 1: Beginning, 2: Now, 3: PointInTime
(with counted RFC 3339 `start_time`). Use 0 when resuming with a token.
AllVersionsAndDeletes supports Now/resume; other well-formed starts and account
opt-in/retention restrictions surface service errors.

Create a dedicated queue with `cosmos_cursor_queue_create(runtime, capacity)`.
Capacity counts admitted work as well as queued results; 0 is unbounded.
The cursor stays bound to that queue. Open/Next/Checkpoint return operation
handles, just like legacy submissions. Drain with `cosmos_cursor_queue_wait`,
which returns allocated completion pointers. Never mix the legacy and cursor
wait APIs: the new API returns a format error; legacy wait cannot return a
packed error, so it logs an error and returns zero without consuming results.

| Successful `result_kind` | Meaning |
| --- | --- |
| 1 | Opened; detach with `cosmos_cursor_completion_take_cursor`. |
| 2 | Page, including empty pages and change-feed 304 idle responses. |
| 3 | Checkpoint; copy the counted token before freeing its completion. |
| 4 | End of a finite feed; repeated Next returns End without I/O. |

Check `common.status`/`common.outcome` before interpreting the result kind.
For a Page, `body_kind` is 0: NoPayload, 1: RawBytes (`common.body`/`body_len`),
or 2: Items (`items`/`items_len`, every buffer in order). RawBytes may be a whole
feed envelope. Never infer payload shape from JSON field names, and never assume
binary-negotiated bytes are UTF-8. Set operation
`binary_encoding_request_text_response = 2` when the host needs text output.
Free each result with `cosmos_cursor_completion_free`, not the legacy array-free
function; do not separately free its embedded common record.

The following bounded helper reads at most `page_budget` pages from an already
opened cursor on an otherwise idle queue. `consume` must copy bytes it retains after returning; the complete
page remains valid until its completion is freed.

```c
#include "azurecosmosdriver.h"

static cosmos_status_code_t read_pages(
    cosmos_cursor_t *cursor, cosmos_completion_queue_t *queue,
    unsigned page_budget, void (*consume)(const cosmos_cursor_completion_t *))
{
    for (unsigned page = 0; page < page_budget; ++page) {
        cosmos_status_code_t status = COSMOS_STATUS_SUCCESS;
        cosmos_operation_handle_t *op =
            cosmos_cursor_next_submit(cursor, 0, &status);
        if (!op) return status;
        cosmos_cursor_completion_t *result = NULL;
        size_t count = 0;
        status = cosmos_cursor_queue_wait(queue, &result, 1, UINT32_MAX, &count);
        if (!status && count == 0) {
            status = cosmos_operation_handle_status(op);
            if (!status) status = cosmos_cursor_status(cursor);
            if (!status) status = (503 << 16) | COSMOS_SUB_STATUS_CLIENT_FFI_QUEUE_SHUTDOWN;
        }
        cosmos_operation_handle_free(op);
        if (status || count == 0) return status;
        status = result->common.status;
        bool stop = result->result_kind == 4 ||
                    result->common.http_status_code == 304;
        if (!status && result->result_kind == 2) consume(result);
        cosmos_cursor_completion_free(result);
        if (status || stop) return status;
    }
    return COSMOS_STATUS_SUCCESS;
}
```

For a query, set `operation.kind = COSMOS_OPERATION_KIND_QUERY_ITEMS`, supply the
resolved container and a JSON query body, then submit Open and take the cursor
from its completion. For a change feed, set `change_feed_mode = 1`,
`start_from = 2`, and the container instead of a query body. The helper stops
at 304 to let the caller choose a polling delay; 304 does not close the cursor.
Always free the cursor and its queue when finished.

`cosmos_cursor_checkpoint_submit` is separate from Next. DISTINCT and buffered
non-streaming ORDER BY can reject a checkpoint while still allowing subsequent
pages; ordinary read-feed checkpoints also retain the driver's existing
unsupported status. A token is never required to advance a live cursor.
Checkpoint errors indicating corrupted progress and execution failures terminate
the cursor; inspect `cosmos_cursor_status` for its failure.

Change-feed checkpoints can be captured before the first Next. They preserve the
original start, saved ETags, and the next range to poll. On resume, set
`start_from = 0` to omit a new start; a conflicting supplied start does not replace
checkpoint-owned state. Unpolled LatestVersion `Now` is evaluated at request time,
not at Open or Checkpoint.

A partition key with fewer components than the container's hierarchy selects its
prefix and fans out across every overlapping physical range. Query checkpoints
use `c1.` so drivers that only support `c1.` can resume them. Queries resumed
from either `c1.` or `c2.` emit `c1.` at the next checkpoint. Change-feed
checkpoints use `c2.`; drivers that only support `c1.` reject them.
Legacy change-feed checkpoints remain readable
with the following limitations. Older unpolled single-request checkpoints require
the original start because it wasn't recorded; older prefix checkpoints with a
single saved ETag are rejected rather than guessing missing per-range positions.

Only one operation per cursor may be outstanding, until its result is transferred
by the wait call. Overlap returns Busy. **Wrapper-managed prefetch is supported**:
request another page after transfer while keeping earlier page completions alive.
Bound that buffering in the host SDK. Capture and associate supported checkpoints
with page boundaries before advancing, and persist only the token matching
application-consumed progress. Native automatic prefetch/polling is not performed.

On-demand cancellation is not supported; configure the operation's end-to-end
timeout to bound execution. Free is non-blocking and does not cancel admitted work. Synchronize raw handle
Free against new calls. Queue shutdown permits admitted work to drain, whereas
queue Free abandons undelivered results and makes affected cursors unusable.
Use `cosmos_operation_handle_status` to observe delivery loss even without a
completion. Successful pages and driver errors, including timeouts, expose borrowed
diagnostics through `common.diagnostics`, valid until the cursor completion is freed.

**Legacy migration:** existing ABI layouts are unchanged, but one-shot feed
submission now returns an explicit error for unsupported checkpoints or Items
payloads instead of silently returning incomplete output. Feed kinds passed to
the singleton entry point use the feed path and its guards. Normal point
operations and representable raw feed responses keep their existing behavior.

---

## Driver options and fault injection

Native hosts can configure resource-name validation and install
the driver's existing fault-injection rules when they construct driver options.
Zero-initialize `cosmos_driver_options_config_t` and call
`cosmos_driver_options_build`. Passing NULL for the config uses defaults.

Initialize fault-injection rule records with their existing helpers:

```c
cosmos_fault_injection_rule_t rule = cosmos_fault_injection_rule_default();
cosmos_fault_injection_condition_t condition =
    cosmos_fault_injection_condition_default();
cosmos_fault_injection_result_t result =
    cosmos_fault_injection_result_default();

rule.id = SV("throttle-reads");
condition.operation_type =
    COSMOS_FAULT_INJECTION_OPERATION_TYPE_READ_ITEM;
result.custom_status_code = 429;
result.custom_sub_status = 3200;
result.retry_after_ms = 0;
rule.condition = &condition;
rule.result = &result;
rule.hit_limit = 1;

cosmos_driver_options_config_t config = {0};
config.resource_name_validation_enabled = 1; /* disabled for compatibility */
config.fault_injection_rules = &rule;
config.fault_injection_rules_len = 1;
config.fault_injection_rule_stride = sizeof(rule);

cosmos_driver_options_t *options = NULL;
cosmos_status_code_t status =
    cosmos_driver_options_build(account, &config, &options, NULL);
```

`resource_name_validation_enabled` is a tri-state boolean: `0` leaves the
driver default unchanged, `1` disables validation, and `2` enables validation.
Validation is enabled by default. When enabled, the driver rejects unsafe
user-defined names before request planning, including item names supplied to
Create and Upsert so newly written items remain addressable by later point
operations. It does not parse IDs from request bodies or transactional protocol
fields.

Condition fields match the operation/resource pair, region, container id, and
Gateway/GatewayV2 transport. Results support the driver's predefined HTTP and
transport failures, custom HTTP status/substatus, response headers and body,
retry-after, delay, probability, hit limit, start delay, and expiration.
Custom responses take precedence over predefined errors. Values of `-1` mean
"unset" for optional signed fields; zero remains a configured value.

Fault-injection rule records retain their existing size/version headers, and
the rule array is explicitly strided. Use
`sizeof(cosmos_fault_injection_rule_t)` as the stride. The input records and
every pointer reachable from them are borrowed only for
`cosmos_driver_options_build`: the function validates and copies rule ids,
strings, headers, and body bytes before returning. The resulting options handle
owns the rules and is freed with `cosmos_driver_options_free`. Driver creation
clones rule ownership, so the host may free the options immediately after
creating the driver. There are no independently allocated rule handles and no
additional rule free function.

Faults enter below retry/failover. Consequently, a retryable injected response
may be consumed by normal driver retries, and hit limits count transport
attempts rather than top-level submissions.

---

## Error & status model

Every fallible C function returns a **packed 32-bit status**
(`cosmos_status_code_t`) instead of a bespoke error enum, so hosts learn one
taxonomy that is shared with wire responses:

```text
cosmos_status_code_t = (http_status << 16) | sub_status
```

- `COSMOS_STATUS_SUCCESS` (`0`) means success.
- Decode with `http = code >> 16` and `sub = code & 0xFFFF`; a `sub` of `0`
  means the operation had no sub-status.
- Pre-flight / plumbing failures that never hit the wire (a NULL argument,
  invalid UTF-8, a shut-down completion queue, …) still use a real HTTP status
  paired with a synthetic `CLIENT_FFI_*` / `CLIENT_*` sub-status, so they fit
  the same integer as service errors.

The synthetic sub-status codes the driver can produce are re-exported as
`cosmos_sub_status_t` / `COSMOS_SUB_STATUS_*` constants in the generated header.
These are a **named mirror of the driver's canonical
`azure_data_cosmos_driver::error::status_codes::substatus` constants** — the
`CosmosSubStatus` enum in `src/error.rs` re-exports each value so C hosts get
stable, documented constant names. A host can therefore switch on
`sub == COSMOS_SUB_STATUS_CLIENT_FFI_NULL_ARGUMENT`, etc.

Synchronous entry points also hand back an owned, flat **rich error**
(`cosmos_error_t`) through their `out_error` slot — it carries the same packed
status plus the message and wire diagnostics inline, and is freed with
`cosmos_error_free`. Asynchronous failures surface the same information as
inline fields on `cosmos_completion_t` (`status`, `http_status_code`,
`sub_status`, `message`, `activity_id`, and the other diagnostic fields), so no
separate error object needs to be taken or freed.

---

## Usage examples — binding-language quick-starts

All four examples below run the same workflow against the local Cosmos DB
emulator (`https://localhost:8081/` with the well-known emulator master
key). The flow is:

```text
1. Build runtime + completion queue.
2. Build account ref → driver → resolved container.
3. Build a partition key.
4. CREATE → READ → DELETE one item, draining the completion queue between
   each step.
5. Free everything in reverse (LIFO).
```

The examples are minimal. The Go and Python samples show the production-shape
error handling (check every return code and outcome, read the rich error);
the C# and Java samples abbreviate it for space. All four skip the production
"receive-loop" thread pattern. See
[Notes that apply to all four bindings](#notes-that-apply-to-all-four-bindings)
below for the production-shape guidance.

> **API migration note.** The per-operation factory + mutator surface
> (`cosmos_operation_create_item`, `cosmos_operation_with_body`,
> `cosmos_operation_options_builder_*`, `cosmos_driver_submit`, …) has been
> **removed**. Operations are now described by a single flat,
> self-describing `cosmos_operation_request_t` struct (kind-tagged via
> `cosmos_CosmosOperationKind`, with per-call settings on the tri-state
> `cosmos_CosmosOperationOptions` seeded by `cosmos_operation_options_default`)
> and executed through two entry points:
>
> - `cosmos_submit_singleton_operation` — point operations
>   (create / read / replace / delete / patch item, database & container CRUD,
>   read/replace offer).
> - `cosmos_submit_operation` — feed/paginated operations
>   (queries, read-all, change feed); resumes from and surfaces a continuation
>   token.
>
> Item PATCH, `patch_max_attempts`, and bounded tracking are fields on the
> canonical `cosmos_operation_request_t`. Per-operation PATCH execution is
> selected through `cosmos_operation_options_t.patch_strategy`; leave it
> `COSMOS_PATCH_STRATEGY_UNSET` to inherit, or set `AUTO`, `CLIENT_SIDE`, or
> `SERVER_SIDE`. Consuming language SDKs decide whether and how to expose PATCH
> as preview. For unsafe instruction lists executed client-side, the driver
> stores `_azsdkPatchTracking` on the item. Passing NULL/0 for
> `patch_tracking_id` generates an ID for the invocation. Retrieve the effective
> UUID from `cosmos_completion_patch_tracking_id`, then persist and reuse it for
> application retries. The wrapper resolves the ID before starting the driver
> operation, so it is available on the completion regardless of outcome. Entries use a
> 5-minute retention window by default;
> `patch_tracking_retention_seconds` configures a positive whole-second window.
> The default capacity is 1024; when full, the oldest entry is evicted. Duplicate
> suppression is bounded by the earlier of retention expiry or FIFO eviction.
> Every writer must preserve the reserved property and marker order.
>
> Query-plan selection is per operation through
> `cosmos_operation_options_t.query_plan_mode`. Leave it
> `COSMOS_QUERY_PLAN_MODE_UNSET` for the `LocalPreferred` default, or set
> `COSMOS_QUERY_PLAN_MODE_LOCAL_PREFERRED` or
> `COSMOS_QUERY_PLAN_MODE_GATEWAY_ONLY` for an individual query. The
> setting is per-query only; no client/runtime or environment defaults apply.
>
> The v1 functions take `(driver, const cosmos_operation_request_t *request, queue,
> user_data, out_pre_error)` and return a `cosmos_operation_handle_t *`.
> The checked-in [header](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/azure_data_cosmos_driver_native/include/azurecosmosdriver.h) is the authoritative
> source for the struct field layout and the 25 operation kinds. All four
> examples below use the current counted-input ABI and flat request layout.
>
> **Minimizing FFI round-trips.** Two parts of the surface let a host avoid
> chatty per-field calls:
>
> - **Inline partition keys.** Instead of the
>   `cosmos_partition_key_builder_new` / `_add_*` / `_build` / `_free` dance,
>   fill an array of `cosmos_partition_key_component_t` (each entry is a
>   `kind` byte plus a nested `value` union whose active leg —
>   `value.string_value` / `value.number_value` / `value.bool_value` — is
>   selected by `kind`). String values use
>   `cosmos_string_view_t { data, len }`, so the declared UTF-8 byte range may
>   contain embedded NULs and needs no terminator. Point
>   `cosmos_CosmosOperationRequest.partition_key_components` /
>   `partition_key_len` at it. When set, this takes precedence over the
>   `partition_key` handle and is assembled in one shot. The pre-built handle
>   path still works for reusable keys.
> - **Flat completions.** A drained `cosmos_completion_t` carries status and
>   body directly; header-derived metadata (including RU) is in its typed
>   `headers` array. All borrowed output data remains valid until
>   `cosmos_completion_queue_free_completions`. The examples print status/body;
>   inspect the response-header value's discriminant before reading its union.

### .NET (C# 12 / .NET 8+)

Copy `azurecosmosdriver.{dll,so,dylib}` next to the executable, then
`dotnet run`.

```csharp
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;

internal static class Cosmos
{
    const string Lib = "azurecosmosdriver";

    [DllImport(Lib)] public static extern int  cosmos_runtime_build(IntPtr options, out IntPtr runtime, out IntPtr err);
    [DllImport(Lib)] public static extern void cosmos_runtime_free(IntPtr runtime);

    [DllImport(Lib)] public static extern IntPtr  cosmos_completion_queue_create(IntPtr runtime, IntPtr options);
    [DllImport(Lib)] public static extern UIntPtr cosmos_completion_queue_wait(IntPtr q, out Completion outComp, UIntPtr max, uint timeoutMs);
    [DllImport(Lib)] public static extern void    cosmos_completion_queue_free(IntPtr q);
    [DllImport(Lib)] public static extern void    cosmos_completion_queue_free_completions(ref Completion completions, UIntPtr count);

    [DllImport(Lib)] public static extern int  cosmos_account_ref_with_master_key(StringView endpoint, StringView key, out IntPtr acct, out IntPtr err);
    [DllImport(Lib)] public static extern void cosmos_account_ref_free(IntPtr a);
    [DllImport(Lib)] public static extern int  cosmos_driver_get_or_create_blocking(IntPtr rt, IntPtr acct, IntPtr opts, out IntPtr drv, out IntPtr err);
    [DllImport(Lib)] public static extern void cosmos_driver_free(IntPtr d);
    [DllImport(Lib)] public static extern int  cosmos_driver_resolve_container_blocking(IntPtr rt, IntPtr drv, StringView db, StringView coll, out IntPtr c, out IntPtr err);
    [DllImport(Lib)] public static extern void cosmos_container_ref_free(IntPtr c);

    [DllImport(Lib)] public static extern int  cosmos_partition_key_create(ref PartitionKeyComponent components, UIntPtr len, out IntPtr pk);
    [DllImport(Lib)] public static extern void cosmos_partition_key_free(IntPtr pk);

    // Operation kinds (subset — see `cosmos_CosmosOperationKind` in the header).
    public const int KIND_CREATE_ITEM = 19;
    public const int KIND_READ_ITEM   = 20;
    public const int KIND_DELETE_ITEM = 23;
    public const int OUTCOME_OK       = 0;

    [StructLayout(LayoutKind.Sequential)]
    public struct StringView
    {
        public IntPtr  data;
        public UIntPtr len;
    }

    [StructLayout(LayoutKind.Explicit)]
    public struct PartitionKeyComponentValue
    {
        [FieldOffset(0)] public StringView string_value;
        [FieldOffset(0)] public double number_value;
        [FieldOffset(0)] public byte bool_value;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct PartitionKeyComponent
    {
        public byte kind; // 0 = STRING
        public PartitionKeyComponentValue value;
    }

    // Flat, self-describing request (mirrors `cosmos_operation_request_t`).
    // Fill only the fields the `kind` needs; leave the rest NULL / sentinel.
    [StructLayout(LayoutKind.Sequential)]
    public struct OpRequest
    {
        public int       kind;
        public IntPtr    account;
        public IntPtr    database;
        public IntPtr    container;
        public StringView item_id;
        public StringView resource_link;
        public IntPtr    partition_key;
        public IntPtr    partition_key_components; // borrowed component array
        public UIntPtr   partition_key_len;
        public IntPtr    feed_range;
        public IntPtr    body;                     // const uint8_t* — NULL iff body_len == 0
        public UIntPtr   body_len;                 // 0 = no body
        public StringView session_token;
        public StringView activity_id;
        public StringView continuation_token;
        public int       max_item_count;           // < 0 = unset
        public uint      max_fan_out;               // 0 = unset
        public byte      patch_max_attempts;       // 0 = unset
        public sbyte     populate_index_metrics;   // tri-state bool (0/1/2)
        public sbyte     populate_query_metrics;   // tri-state bool (0/1/2)
        public int       precondition_kind;        // 0 = none
        public StringView precondition_etag;
        public IntPtr    options;                  // cosmos_operation_options_t*
        public StringView patch_tracking_id;              // UUID, NULL/0 = generate
        public ushort    patch_tracking_capacity;          // 0 = driver default
        public uint      patch_tracking_retention_seconds; // 0 = driver default
        public IntPtr    options_snapshot;                 // NULL = no admission snapshot
    }

    // A drained completion. All pointers are borrowed until free_completions.
    [StructLayout(LayoutKind.Sequential)]
    public struct Completion
    {
        public int     outcome;
        public int     status;
        public IntPtr  user_data;
        public ushort  http_status_code;
        public byte    is_from_wire;
        public IntPtr  message;
        public IntPtr  next_continuation;
        public IntPtr  backtrace;
        public IntPtr  headers;
        public UIntPtr headers_len;
        public IntPtr  body;
        public UIntPtr body_len;
        public IntPtr  diagnostics;
        public IntPtr  driver;
        public IntPtr  container;
        public IntPtr  backing;
    }

    // The two — and only two — execution entry points.
    [DllImport(Lib)] public static extern IntPtr cosmos_submit_singleton_operation(IntPtr drv, ref OpRequest req, IntPtr q, IntPtr ud, out int preErr);
    [DllImport(Lib)] public static extern IntPtr cosmos_submit_operation(IntPtr drv, ref OpRequest req, IntPtr q, IntPtr ud, out int preErr);
    [DllImport(Lib)] public static extern void   cosmos_operation_handle_free(IntPtr h);
    [DllImport(Lib)] public static extern void   cosmos_error_free(IntPtr e);

    public sealed class NativeText : IDisposable
    {
        public StringView View { get; private set; }
        public NativeText(string text)
        {
            var bytes = Encoding.UTF8.GetBytes(text);
            var data = Marshal.AllocHGlobal(Math.Max(1, bytes.Length));
            Marshal.Copy(bytes, 0, data, bytes.Length);
            View = new StringView { data = data, len = (UIntPtr)bytes.Length };
        }
        public void Dispose()
        {
            Marshal.FreeHGlobal(View.data);
            View = default;
        }
    }
    public static int PackedHttp(int code) => (int)((uint)code >> 16);
    public static int PackedSub(int code) => (int)((uint)code & 0xffff);
    public static bool HasSub(int code) => PackedSub(code) != 0;
    public static string FormatStatus(int code) => code == 0 ? "success" : HasSub(code) ? $"http={PackedHttp(code)} sub={PackedSub(code)} raw={code}" : $"http={PackedHttp(code)} raw={code}";

    public static void CheckStatus(int status, IntPtr err, string what)
    {
        try
        {
            if (status != 0) throw new InvalidOperationException($"{what} failed: {FormatStatus(status)}");
        }
        finally
        {
            if (err != IntPtr.Zero) cosmos_error_free(err);
        }
    }
}

internal sealed record OperationResult(int Status, int HttpStatusCode, byte[] Body, string? Message);

internal static class Program
{
    static OperationResult SubmitAndWait(IntPtr drv, ref Cosmos.OpRequest req, IntPtr q)
    {
        var h = Cosmos.cosmos_submit_singleton_operation(drv, ref req, q, IntPtr.Zero, out int pre);
        if (h == IntPtr.Zero) throw new InvalidOperationException($"submit pre-flight failed: {Cosmos.FormatStatus(pre)}");

        var comp = new Cosmos.Completion();
        UIntPtr n = UIntPtr.Zero;
        try
        {
            n = Cosmos.cosmos_completion_queue_wait(q, out comp, (UIntPtr)1, 30_000);
            if (n == UIntPtr.Zero) throw new InvalidOperationException("queue drained or shut down before a completion arrived");

            var message = comp.message == IntPtr.Zero ? null : Marshal.PtrToStringUTF8(comp.message);
            var body = Array.Empty<byte>();
            if (comp.body != IntPtr.Zero && comp.body_len != UIntPtr.Zero)
            {
                var len = checked((int)comp.body_len.ToUInt64());
                body = new byte[len];
                Marshal.Copy(comp.body, body, 0, len);
            }

            var result = new OperationResult(comp.status, comp.http_status_code, body, message);
            if (comp.outcome != Cosmos.OUTCOME_OK)
            {
                throw new InvalidOperationException($"operation failed ({Cosmos.FormatStatus(result.Status)}): {result.Message}");
            }
            return result;
        }
        finally
        {
            if (n != UIntPtr.Zero) Cosmos.cosmos_completion_queue_free_completions(ref comp, n);
            Cosmos.cosmos_operation_handle_free(h);
        }
    }

    static void Main()
    {
        // 1. Runtime + queue. Pass NULL for defaults. For overrides, zero-initialize
        //    cosmos_runtime_options_t, set the desired fields, and pass its address.
        Cosmos.CheckStatus(Cosmos.cosmos_runtime_build(IntPtr.Zero, out var rt, out var err), err, "runtime build");
        var q = Cosmos.cosmos_completion_queue_create(rt, IntPtr.Zero);

        // 2. Account → driver → container
        using var endpoint = new Cosmos.NativeText("https://localhost:8081/");
        using var key = new Cosmos.NativeText("C2y6yDjf5/R+ob0N8A7Cgv30VRDJIWEHLM+4QDU5DE2nQ9nDuVTqobD4b8mGGyPMbIZnqyMsEcaGQy67XIw/Jw==");
        using var database = new Cosmos.NativeText("sample-db");
        using var collection = new Cosmos.NativeText("sample-coll");
        using var itemId = new Cosmos.NativeText("doc1");
        Cosmos.CheckStatus(Cosmos.cosmos_account_ref_with_master_key(
            endpoint.View, key.View,
            out var acct, out err), err, "account ref");
        Cosmos.CheckStatus(Cosmos.cosmos_driver_get_or_create_blocking(rt, acct, IntPtr.Zero, out var drv, out err), err, "driver create");
        Cosmos.CheckStatus(Cosmos.cosmos_driver_resolve_container_blocking(rt, drv, database.View, collection.View, out var coll, out err), err, "resolve container");

        // 3. Partition key
        var pkBytes = Encoding.UTF8.GetBytes("tenant-42");
        var pkPin = GCHandle.Alloc(pkBytes, GCHandleType.Pinned);
        IntPtr pk;
        try
        {
            var component = new Cosmos.PartitionKeyComponent
            {
                kind = 0,
                value = new Cosmos.PartitionKeyComponentValue
                {
                    string_value = new Cosmos.StringView
                    {
                        data = pkPin.AddrOfPinnedObject(),
                        len = (UIntPtr)pkBytes.Length,
                    },
                },
            };
            Cosmos.CheckStatus(Cosmos.cosmos_partition_key_create(ref component, (UIntPtr)1, out pk), IntPtr.Zero, "partition key create");
        }
        finally { pkPin.Free(); }

        // 4. CREATE — fill a flat request and submit it through the singleton path.
        var body = JsonSerializer.SerializeToUtf8Bytes(new { id = "doc1", pk = "tenant-42", name = "hello" });
        var bodyPin = GCHandle.Alloc(body, GCHandleType.Pinned);
        try
        {
            var req = new Cosmos.OpRequest
            {
                kind           = Cosmos.KIND_CREATE_ITEM,
                container      = coll,
                partition_key  = pk,
                item_id        = itemId.View,
                body           = bodyPin.AddrOfPinnedObject(),
                body_len       = (UIntPtr)body.Length,
                max_item_count = -1,
            };
            var create = SubmitAndWait(drv, ref req, q);
            Console.WriteLine($"CREATE status={create.HttpStatusCode}");
        }
        finally { bodyPin.Free(); }

        // 5. READ — item-id addressed, no body.
        var idBytes = Encoding.UTF8.GetBytes("doc1");
        var idPin = GCHandle.Alloc(idBytes, GCHandleType.Pinned);
        try
        {
            var req = new Cosmos.OpRequest
            {
                kind           = Cosmos.KIND_READ_ITEM,
                container      = coll,
                partition_key  = pk,
                item_id        = new Cosmos.StringView { data = idPin.AddrOfPinnedObject(), len = (UIntPtr)idBytes.Length },
                max_item_count = -1,
            };
            var read = SubmitAndWait(drv, ref req, q);
            Console.WriteLine($"READ status={read.HttpStatusCode} body={Encoding.UTF8.GetString(read.Body)}");

            // 6. DELETE — same shape as READ, different kind.
            var del = new Cosmos.OpRequest
            {
                kind           = Cosmos.KIND_DELETE_ITEM,
                container      = coll,
                partition_key  = pk,
                item_id        = new Cosmos.StringView { data = idPin.AddrOfPinnedObject(), len = (UIntPtr)idBytes.Length },
                max_item_count = -1,
            };
            var delete = SubmitAndWait(drv, ref del, q);
            Console.WriteLine($"DELETE status={delete.HttpStatusCode}");
        }
        finally { idPin.Free(); }

        // 7. Tear-down (LIFO)
        Cosmos.cosmos_partition_key_free(pk);
        Cosmos.cosmos_container_ref_free(coll);
        Cosmos.cosmos_driver_free(drv);
        Cosmos.cosmos_account_ref_free(acct);
        Cosmos.cosmos_completion_queue_free(q);
        Cosmos.cosmos_runtime_free(rt);
    }
}
```

### Java (Java 22+ with the FFM API — `java.lang.foreign`)

No JNI; no JNA. Compile with `--enable-native-access=ALL-UNNAMED`.

```java
import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;
import static java.lang.foreign.ValueLayout.*;
import java.nio.charset.StandardCharsets;

public final class CosmosSample {
    static final Linker LINKER = Linker.nativeLinker();
    static final SymbolLookup LOOKUP = SymbolLookup.libraryLookup("azurecosmosdriver", Arena.global());

    static MethodHandle h(String name, FunctionDescriptor fd) {
        return LINKER.downcallHandle(LOOKUP.find(name).orElseThrow(), fd);
    }
    // This example targets 64-bit LP64/LLP64; size_t and pointers are 8 bytes.
    static final GroupLayout STRING_VIEW = MemoryLayout.structLayout(
        ADDRESS.withName("data"), JAVA_LONG.withName("len"));
    static {
        if (ADDRESS.byteSize() != Long.BYTES) throw new UnsupportedOperationException("64-bit example");
    }
    static MemorySegment text(Arena arena, String value) {
        byte[] bytes = value.getBytes(StandardCharsets.UTF_8);
        MemorySegment data = arena.allocate(Math.max(1, bytes.length));
        MemorySegment.copy(bytes, 0, data, JAVA_BYTE, 0, bytes.length);
        MemorySegment view = arena.allocate(STRING_VIEW);
        view.set(ADDRESS, 0, data);
        view.set(JAVA_LONG, ADDRESS.byteSize(), (long) bytes.length);
        return view;
    }

    static final MethodHandle RT_BUILD         = h("cosmos_runtime_build", FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle RT_FREE          = h("cosmos_runtime_free", FunctionDescriptor.ofVoid(ADDRESS));
    static final MethodHandle CQ_CREATE        = h("cosmos_completion_queue_create", FunctionDescriptor.of(ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle CQ_WAIT          = h("cosmos_completion_queue_wait", FunctionDescriptor.of(JAVA_LONG, ADDRESS, ADDRESS, JAVA_LONG, JAVA_INT));
    static final MethodHandle CQ_FREE          = h("cosmos_completion_queue_free", FunctionDescriptor.ofVoid(ADDRESS));
    static final MethodHandle CQ_FREE_COMPS    = h("cosmos_completion_queue_free_completions", FunctionDescriptor.ofVoid(ADDRESS, JAVA_LONG));
    static final MethodHandle ACCT_WITH_KEY    = h("cosmos_account_ref_with_master_key", FunctionDescriptor.of(JAVA_INT, STRING_VIEW, STRING_VIEW, ADDRESS, ADDRESS));
    static final MethodHandle ACCT_FREE        = h("cosmos_account_ref_free", FunctionDescriptor.ofVoid(ADDRESS));
    static final MethodHandle DRV_GOC_BLK      = h("cosmos_driver_get_or_create_blocking", FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle DRV_FREE         = h("cosmos_driver_free", FunctionDescriptor.ofVoid(ADDRESS));
    static final MethodHandle RESOLVE_BLK      = h("cosmos_driver_resolve_container_blocking", FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, STRING_VIEW, STRING_VIEW, ADDRESS, ADDRESS));
    static final MethodHandle CONTAINER_FREE   = h("cosmos_container_ref_free", FunctionDescriptor.ofVoid(ADDRESS));
    static final MethodHandle PK_CREATE        = h("cosmos_partition_key_create", FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_LONG, ADDRESS));
    static final MethodHandle PK_FREE          = h("cosmos_partition_key_free", FunctionDescriptor.ofVoid(ADDRESS));
    static final MethodHandle SUBMIT_SINGLETON = h("cosmos_submit_singleton_operation", FunctionDescriptor.of(ADDRESS, ADDRESS, ADDRESS, ADDRESS, JAVA_LONG, ADDRESS));
    static final MethodHandle OP_HND_FREE      = h("cosmos_operation_handle_free", FunctionDescriptor.ofVoid(ADDRESS));
    static final MethodHandle ERR_FREE         = h("cosmos_error_free", FunctionDescriptor.ofVoid(ADDRESS));

    // Operation kind values (cosmos_CosmosOperationKind) and completion outcome values.
    static final int KIND_CREATE_ITEM = 19;
    static final int KIND_READ_ITEM = 20;
    static final int KIND_DELETE_ITEM = 23;
    static final int OUTCOME_OK = 0;

    // Layout of cosmos_partition_key_component_t on LP64/LLP64.
    static final UnionLayout PK_VALUE = MemoryLayout.unionLayout(
        STRING_VIEW.withName("string_value"),
        JAVA_DOUBLE.withName("number_value"),
        JAVA_BYTE.withName("bool_value"));
    static final GroupLayout PK_COMPONENT = MemoryLayout.structLayout(
        JAVA_BYTE.withName("kind"),
        MemoryLayout.paddingLayout(7),
        PK_VALUE.withName("value"));

    // Layout of the flat cosmos_operation_request_t. Field order MUST match the
    // header; cbindgen emits the C struct in declaration order.
    static final GroupLayout REQUEST = MemoryLayout.structLayout(
        JAVA_INT.withName("kind"),
        MemoryLayout.paddingLayout(4),
        ADDRESS.withName("account"),
        ADDRESS.withName("database"),
        ADDRESS.withName("container"),
        STRING_VIEW.withName("item_id"),
        STRING_VIEW.withName("resource_link"),
        ADDRESS.withName("partition_key"),
        ADDRESS.withName("partition_key_components"),
        JAVA_LONG.withName("partition_key_len"),
        ADDRESS.withName("feed_range"),
        ADDRESS.withName("body"),
        JAVA_LONG.withName("body_len"),
        STRING_VIEW.withName("session_token"),
        STRING_VIEW.withName("activity_id"),
        STRING_VIEW.withName("continuation_token"),
        JAVA_INT.withName("max_item_count"),
        JAVA_INT.withName("max_fan_out"),
        JAVA_BYTE.withName("patch_max_attempts"),
        JAVA_BYTE.withName("populate_index_metrics"),
        JAVA_BYTE.withName("populate_query_metrics"),
        MemoryLayout.paddingLayout(1),
        JAVA_INT.withName("precondition_kind"),
        STRING_VIEW.withName("precondition_etag"),
        ADDRESS.withName("options"),
        STRING_VIEW.withName("patch_tracking_id"),
        JAVA_SHORT.withName("patch_tracking_capacity"),
        MemoryLayout.paddingLayout(2),
        JAVA_INT.withName("patch_tracking_retention_seconds"),
        ADDRESS.withName("options_snapshot"));

    // Layout of cosmos_completion_t. Pointers and intptr_t/uintptr_t are 8 bytes.
    static final GroupLayout COMPLETION = MemoryLayout.structLayout(
        JAVA_INT.withName("outcome"),
        JAVA_INT.withName("status"),
        JAVA_LONG.withName("user_data"),
        JAVA_SHORT.withName("http_status_code"),
        JAVA_BYTE.withName("is_from_wire"),
        MemoryLayout.paddingLayout(5),
        ADDRESS.withName("message"),
        ADDRESS.withName("next_continuation"),
        ADDRESS.withName("backtrace"),
        ADDRESS.withName("headers"),
        JAVA_LONG.withName("headers_len"),
        ADDRESS.withName("body"),
        JAVA_LONG.withName("body_len"),
        ADDRESS.withName("diagnostics"),
        ADDRESS.withName("driver"),
        ADDRESS.withName("container"),
        ADDRESS.withName("backing"));

    static final long PK_KIND = PK_COMPONENT.byteOffset(MemoryLayout.PathElement.groupElement("kind"));
    static final long PK_STRING_DATA = PK_COMPONENT.byteOffset(
        MemoryLayout.PathElement.groupElement("value"),
        MemoryLayout.PathElement.groupElement("string_value"),
        MemoryLayout.PathElement.groupElement("data"));
    static final long PK_STRING_LEN = PK_COMPONENT.byteOffset(
        MemoryLayout.PathElement.groupElement("value"),
        MemoryLayout.PathElement.groupElement("string_value"),
        MemoryLayout.PathElement.groupElement("len"));
    static final long REQ_KIND = REQUEST.byteOffset(MemoryLayout.PathElement.groupElement("kind"));
    static final long REQ_CONTAINER = REQUEST.byteOffset(MemoryLayout.PathElement.groupElement("container"));
    static final long REQ_ITEM_ID = REQUEST.byteOffset(MemoryLayout.PathElement.groupElement("item_id"));
    static final long REQ_PARTITION_KEY = REQUEST.byteOffset(MemoryLayout.PathElement.groupElement("partition_key"));
    static final long REQ_BODY = REQUEST.byteOffset(MemoryLayout.PathElement.groupElement("body"));
    static final long REQ_BODY_LEN = REQUEST.byteOffset(MemoryLayout.PathElement.groupElement("body_len"));
    static final long REQ_MAX_ITEM_COUNT = REQUEST.byteOffset(MemoryLayout.PathElement.groupElement("max_item_count"));
    static final long C_OUTCOME = COMPLETION.byteOffset(MemoryLayout.PathElement.groupElement("outcome"));
    static final long C_STATUS = COMPLETION.byteOffset(MemoryLayout.PathElement.groupElement("status"));
    static final long C_HTTP_STATUS = COMPLETION.byteOffset(MemoryLayout.PathElement.groupElement("http_status_code"));
    static final long C_MESSAGE = COMPLETION.byteOffset(MemoryLayout.PathElement.groupElement("message"));
    static final long C_BODY = COMPLETION.byteOffset(MemoryLayout.PathElement.groupElement("body"));
    static final long C_BODY_LEN = COMPLETION.byteOffset(MemoryLayout.PathElement.groupElement("body_len"));

    record Result(int status, int httpStatus, byte[] body) {}

    static int packedHttp(int code) { return code >>> 16; }
    static int packedSub(int code) { return code & 0xffff; }
    static boolean hasSub(int code) { return packedSub(code) != 0; }
    static String formatStatus(int code) {
        if (code == 0) return "success";
        return hasSub(code)
            ? "http=" + packedHttp(code) + " sub=" + packedSub(code) + " raw=" + code
            : "http=" + packedHttp(code) + " raw=" + code;
    }

    static MemorySegment outAddress(Arena arena) {
        MemorySegment out = arena.allocate(ADDRESS);
        out.set(ADDRESS, 0, MemorySegment.NULL);
        return out;
    }

    static void checkStatus(int status, MemorySegment outErr, String what) throws Throwable {
        MemorySegment err = outErr.equals(MemorySegment.NULL) ? MemorySegment.NULL : outErr.get(ADDRESS, 0);
        try {
            if (status != 0) {
                throw new RuntimeException(what + " failed: " + formatStatus(status));
            }
        } finally {
            if (!err.equals(MemorySegment.NULL)) {
                ERR_FREE.invokeExact(err);
            }
        }
    }

    static MemorySegment itemRequest(Arena arena, int kind, MemorySegment coll, MemorySegment pk, MemorySegment itemId, byte[] body) {
        MemorySegment req = arena.allocate(REQUEST);
        req.set(JAVA_INT, REQ_KIND, kind);
        req.set(ADDRESS, REQ_CONTAINER, coll);
        req.set(ADDRESS, REQ_PARTITION_KEY, pk);
        if (itemId != null && !itemId.equals(MemorySegment.NULL)) {
            MemorySegment.copy(itemId, 0, req, REQ_ITEM_ID, STRING_VIEW.byteSize());
        }
        if (body != null && body.length > 0) {
            MemorySegment bodySeg = arena.allocate(body.length);
            MemorySegment.copy(body, 0, bodySeg, JAVA_BYTE, 0, body.length);
            req.set(ADDRESS, REQ_BODY, bodySeg);
            req.set(JAVA_LONG, REQ_BODY_LEN, (long) body.length);
        }
        req.set(JAVA_INT, REQ_MAX_ITEM_COUNT, -1);
        return req;
    }

    static Result submit(Arena arena, MemorySegment drv, MemorySegment q, MemorySegment req, String name) throws Throwable {
        MemorySegment preErr = arena.allocate(JAVA_INT);
        MemorySegment hdl = (MemorySegment) SUBMIT_SINGLETON.invokeExact(drv, req, q, 0L, preErr);
        if (hdl.equals(MemorySegment.NULL)) {
            throw new RuntimeException("submit pre-flight failed: " + formatStatus(preErr.get(JAVA_INT, 0)));
        }

        MemorySegment comp = arena.allocate(COMPLETION);
        long n;
        try {
            n = (long) CQ_WAIT.invokeExact(q, comp, 1L, 30_000);
        } finally {
            OP_HND_FREE.invokeExact(hdl);
        }
        if (n == 0) {
            throw new RuntimeException("queue drained or shut down before a completion arrived");
        }

        try {
            int outcome = comp.get(JAVA_INT, C_OUTCOME);
            int status = comp.get(JAVA_INT, C_STATUS);
            int http = Short.toUnsignedInt(comp.get(JAVA_SHORT, C_HTTP_STATUS));
            MemorySegment msgPtr = comp.get(ADDRESS, C_MESSAGE);
            String message = msgPtr.equals(MemorySegment.NULL) ? "" : msgPtr.reinterpret(Long.MAX_VALUE).getUtf8String(0);
            MemorySegment bodyPtr = comp.get(ADDRESS, C_BODY);
            long bodyLen = comp.get(JAVA_LONG, C_BODY_LEN);
            byte[] body = bodyPtr.equals(MemorySegment.NULL) || bodyLen == 0
                ? new byte[0]
                : bodyPtr.reinterpret(bodyLen).toArray(JAVA_BYTE);

            if (outcome != OUTCOME_OK) {
                throw new RuntimeException(name + " failed (" + formatStatus(status) + "): " + message);
            }
            return new Result(status, http, body);
        } finally {
            CQ_FREE_COMPS.invokeExact(comp, n);
        }
    }

    public static void main(String[] args) throws Throwable {
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment rt = MemorySegment.NULL;
            MemorySegment q = MemorySegment.NULL;
            MemorySegment acct = MemorySegment.NULL;
            MemorySegment drv = MemorySegment.NULL;
            MemorySegment coll = MemorySegment.NULL;
            MemorySegment pk = MemorySegment.NULL;
            try {
                // 1. Runtime + queue. Pass NULL for defaults. For overrides,
                //    zero-initialize cosmos_runtime_options_t and set desired fields.
                MemorySegment outRt = outAddress(arena);
                MemorySegment outErr = outAddress(arena);
                checkStatus((int) RT_BUILD.invokeExact(MemorySegment.NULL, outRt, outErr), outErr, "runtime build");
                rt = outRt.get(ADDRESS, 0);
                q = (MemorySegment) CQ_CREATE.invokeExact(rt, MemorySegment.NULL);

                // 2. Account -> driver -> container
                MemorySegment outAcct = outAddress(arena);
                outErr = outAddress(arena);
                checkStatus((int) ACCT_WITH_KEY.invokeExact(
                    text(arena, "https://localhost:8081/"),
                    text(arena, "C2y6yDjf5/R+ob0N8A7Cgv30VRDJIWEHLM+4QDU5DE2nQ9nDuVTqobD4b8mGGyPMbIZnqyMsEcaGQy67XIw/Jw=="),
                    outAcct, outErr), outErr, "account ref");
                acct = outAcct.get(ADDRESS, 0);

                MemorySegment outDrv = outAddress(arena);
                outErr = outAddress(arena);
                checkStatus((int) DRV_GOC_BLK.invokeExact(rt, acct, MemorySegment.NULL, outDrv, outErr), outErr, "driver create");
                drv = outDrv.get(ADDRESS, 0);

                MemorySegment outColl = outAddress(arena);
                outErr = outAddress(arena);
                checkStatus((int) RESOLVE_BLK.invokeExact(rt, drv, text(arena, "sample-db"), text(arena, "sample-coll"), outColl, outErr), outErr, "resolve container");
                coll = outColl.get(ADDRESS, 0);

                // 3. Partition key
                MemorySegment component = arena.allocate(PK_COMPONENT);
                byte[] pkBytes = "tenant-42".getBytes(StandardCharsets.UTF_8);
                MemorySegment pkData = arena.allocate(Math.max(1, pkBytes.length));
                MemorySegment.copy(pkBytes, 0, pkData, JAVA_BYTE, 0, pkBytes.length);
                component.set(JAVA_BYTE, PK_KIND, (byte) 0);
                component.set(ADDRESS, PK_STRING_DATA, pkData);
                component.set(JAVA_LONG, PK_STRING_LEN, (long) pkBytes.length);
                MemorySegment outPk = outAddress(arena);
                checkStatus((int) PK_CREATE.invokeExact(component, 1L, outPk), MemorySegment.NULL, "partition key create");
                pk = outPk.get(ADDRESS, 0);

                byte[] body = "{\"id\":\"doc1\",\"pk\":\"tenant-42\",\"name\":\"hello\"}".getBytes(StandardCharsets.UTF_8);

                // 4. CREATE — host SDK serializes its own JSON (Jackson, Gson, ...).
                Result create = submit(arena, drv, q, itemRequest(arena, KIND_CREATE_ITEM, coll, pk, text(arena, "doc1"), body), "CREATE");
                System.out.printf("CREATE status=%d%n", create.httpStatus());

                // 5. READ.
                Result read = submit(arena, drv, q, itemRequest(arena, KIND_READ_ITEM, coll, pk, text(arena, "doc1"), null), "READ");
                System.out.printf("READ status=%d body=%s%n", read.httpStatus(), new String(read.body(), StandardCharsets.UTF_8));

                // 6. DELETE.
                Result delete = submit(arena, drv, q, itemRequest(arena, KIND_DELETE_ITEM, coll, pk, text(arena, "doc1"), null), "DELETE");
                System.out.printf("DELETE status=%d%n", delete.httpStatus());
            } finally {
                // 7. Tear-down (LIFO)
                if (!pk.equals(MemorySegment.NULL)) PK_FREE.invokeExact(pk);
                if (!coll.equals(MemorySegment.NULL)) CONTAINER_FREE.invokeExact(coll);
                if (!drv.equals(MemorySegment.NULL)) DRV_FREE.invokeExact(drv);
                if (!acct.equals(MemorySegment.NULL)) ACCT_FREE.invokeExact(acct);
                if (!q.equals(MemorySegment.NULL)) CQ_FREE.invokeExact(q);
                if (!rt.equals(MemorySegment.NULL)) RT_FREE.invokeExact(rt);
            }
        }
    }
}
```

### Go

Pure `cgo`. `go run` after the linker can find `libazurecosmosdriver.{so,dylib,dll}`.

```go
package main

/*
#cgo LDFLAGS: -lazurecosmosdriver
#include <azurecosmosdriver.h>
#include <stdlib.h>

static inline cosmos_partition_key_component_t string_partition_key_component(
    const uint8_t *data, uintptr_t len)
{
    cosmos_partition_key_component_t component = {0};
    component.kind = COSMOS_PARTITION_KEY_COMPONENT_KIND_STRING;
    component.value.string_value.data = data;
    component.value.string_value.len = len;
    return component;
}
*/
import "C"

import (
    "encoding/json"
    "fmt"
    "log"
    "unsafe"
)

type Doc struct {
    ID   string `json:"id"`
    Pk   string `json:"pk"`
    Name string `json:"name"`
}

const (
    kindCreateItem = 19
    kindReadItem   = 20
    kindDeleteItem = 23
    outcomeOK      = 0
)

type result struct {
    status        C.cosmos_status_code_t
    httpStatus    uint16
    body          []byte
}

// Allocate in C memory, including a non-NULL allocation for explicitly empty text.
func text(value string) (C.cosmos_string_view_t, func()) {
    bytes := []byte(value)
    length := len(bytes)
    if length == 0 { bytes = []byte{0} }
    data := C.CBytes(bytes)
    return C.cosmos_string_view_t{
        data: (*C.uint8_t)(data), len: C.uintptr_t(length),
    }, func() { C.free(data) }
}

func packedHTTP(code C.cosmos_status_code_t) uint16 {
    return uint16(uint32(int32(code)) >> 16)
}

func packedSub(code C.cosmos_status_code_t) uint16 {
    return uint16(uint32(int32(code)) & 0xffff)
}

func hasSub(code C.cosmos_status_code_t) bool {
    return packedSub(code) != 0
}

func formatStatus(code C.cosmos_status_code_t) string {
    if code == 0 {
        return "success"
    }
    if hasSub(code) {
        return fmt.Sprintf("http=%d sub=%d raw=%d", packedHTTP(code), packedSub(code), int32(code))
    }
    return fmt.Sprintf("http=%d raw=%d", packedHTTP(code), int32(code))
}

func checkStatus(rc C.cosmos_status_code_t, err *C.cosmos_error_t, what string) {
    if rc != 0 {
        if err != nil {
            C.cosmos_error_free(err)
        }
        log.Fatalf("%s failed: %s", what, formatStatus(rc))
    }
    if err != nil {
        C.cosmos_error_free(err)
    }
}

// submit issues one request through the singleton entry point and blocks for
// its single completion. The drained completion owns borrowed allocations until
// C.cosmos_completion_queue_free_completions releases them.
//
// The request struct (and every pointer it carries) is only borrowed for the
// duration of the submit call, so all the C strings allocated by callers can be
// freed after submit returns — no ownership crosses the boundary.
func submit(drv *C.cosmos_driver_t, q *C.cosmos_completion_queue_t, req *C.cosmos_operation_request_t) (result, error) {
    var pre C.cosmos_status_code_t
    h := C.cosmos_submit_singleton_operation(drv, req, q, C.intptr_t(0), &pre)
    if h == nil {
        return result{}, fmt.Errorf("submit pre-flight failed: %s", formatStatus(pre))
    }

    var comp C.cosmos_completion_t
    n := C.cosmos_completion_queue_wait(q, &comp, C.uintptr_t(1), C.uint32_t(30000))
    C.cosmos_operation_handle_free(h)
    if n == 0 {
        return result{}, fmt.Errorf("queue drained or shut down before a completion arrived")
    }
    defer C.cosmos_completion_queue_free_completions(&comp, n)

    r := result{
        status:        C.cosmos_status_code_t(comp.status),
        httpStatus:    uint16(comp.http_status_code),
    }
    if comp.body != nil && comp.body_len > 0 {
        r.body = C.GoBytes(unsafe.Pointer(comp.body), C.int(comp.body_len))
    }
    if comp.outcome != outcomeOK {
        message := ""
        if comp.message != nil {
            message = C.GoString(comp.message)
        }
        return result{}, fmt.Errorf("operation failed (%s): %s", formatStatus(r.status), message)
    }
    return r, nil
}

// itemRequest builds a flat request for an item operation. partition_key,
// item_id, and body are all borrowed by the submit call, so the caller keeps
// ownership and frees them after submit returns.
func itemRequest(kind C.int32_t, container *C.cosmos_container_ref_t, pk *C.cosmos_partition_key_t, itemID C.cosmos_string_view_t, body []byte) (C.cosmos_operation_request_t, func()) {
    req := C.cosmos_operation_request_t{
        kind:              kind,
        container:         container,
        partition_key:     pk,
        item_id:           itemID,
        max_item_count:    -1,
        precondition_kind: 0,
    }
    var data unsafe.Pointer
    if len(body) > 0 {
        data = C.CBytes(body) // No Go pointer stored inside the request passed to C.
        req.body = (*C.uint8_t)(data)
        req.body_len = C.uintptr_t(len(body))
    }
    return req, func() { C.free(data) }
}

func main() {
    // 1. Runtime + queue. Pass nil for defaults. For overrides, zero-initialize
    //    cosmos_runtime_options_t, set the desired fields, and pass &options.
    var rt *C.cosmos_runtime_t
    var err *C.cosmos_error_t
    checkStatus(C.cosmos_runtime_build(nil, &rt, &err), err, "runtime build")
    defer C.cosmos_runtime_free(rt)
    q := C.cosmos_completion_queue_create(rt, nil)
    defer C.cosmos_completion_queue_free(q)

    // 2. Account -> driver -> container.
    endp, freeEndpoint := text("https://localhost:8081/")
    key, freeKey := text("C2y6yDjf5/R+ob0N8A7Cgv30VRDJIWEHLM+4QDU5DE2nQ9nDuVTqobD4b8mGGyPMbIZnqyMsEcaGQy67XIw/Jw==")
    var acct *C.cosmos_account_ref_t
    err = nil
    rc := C.cosmos_account_ref_with_master_key(endp, key, &acct, &err)
    freeEndpoint()
    freeKey()
    checkStatus(rc, err, "account ref")
    defer C.cosmos_account_ref_free(acct)

    var drv *C.cosmos_driver_t
    err = nil
    checkStatus(C.cosmos_driver_get_or_create_blocking(rt, acct, nil, &drv, &err), err, "driver create")
    defer C.cosmos_driver_free(drv)

    db, freeDatabase := text("sample-db")
    collName, freeCollection := text("sample-coll")
    var container *C.cosmos_container_ref_t
    err = nil
    rc = C.cosmos_driver_resolve_container_blocking(rt, drv, db, collName, &container, &err)
    freeDatabase()
    freeCollection()
    checkStatus(rc, err, "resolve container")
    defer C.cosmos_container_ref_free(container)

    // 3. Partition key.
    pkText, freePKText := text("tenant-42")
    component := C.string_partition_key_component(
        pkText.data,
        pkText.len,
    )
    var pk *C.cosmos_partition_key_t
    rc = C.cosmos_partition_key_create(&component, C.uintptr_t(1), &pk)
    freePKText()
    if rc != 0 {
        log.Fatalf("partition key create failed: %s", formatStatus(rc))
    }
    defer C.cosmos_partition_key_free(pk)

    docID, freeID := text("doc1")
    defer freeID()

    // 4. CREATE.
    body, _ := json.Marshal(Doc{ID: "doc1", Pk: "tenant-42", Name: "hello"})
    createReq, freeCreate := itemRequest(C.int32_t(kindCreateItem), container, pk, docID, body)
    create, errGo := submit(drv, q, &createReq)
    freeCreate()
    if errGo != nil {
        log.Fatalf("CREATE: %v", errGo)
    }
    fmt.Printf("CREATE status=%d\n", create.httpStatus)

    // 5. READ.
    readReq, freeRead := itemRequest(C.int32_t(kindReadItem), container, pk, docID, nil)
    read, errGo := submit(drv, q, &readReq)
    freeRead()
    if errGo != nil {
        log.Fatalf("READ: %v", errGo)
    }
    fmt.Printf("READ status=%d body=%s\n", read.httpStatus, read.body)

    // 6. DELETE.
    deleteReq, freeDelete := itemRequest(C.int32_t(kindDeleteItem), container, pk, docID, nil)
    deleteResult, errGo := submit(drv, q, &deleteReq)
    freeDelete()
    if errGo != nil {
        log.Fatalf("DELETE: %v", errGo)
    }
    fmt.Printf("DELETE status=%d\n", deleteResult.httpStatus)

    // All owned handles are released by the deferred frees above, in reverse
    // order of creation.
}
```

### Python (3.10+ with `ctypes`)

No build step. Stdlib `ctypes` only.

```python
import ctypes
import ctypes.util
import json
import sys

_path = ctypes.util.find_library("azurecosmosdriver") or "./libazurecosmosdriver.so"
lib = ctypes.CDLL(_path)

def _decl(name, argtypes, restype):
    fn = getattr(lib, name)
    fn.argtypes = argtypes
    fn.restype = restype
    return fn

void_p = ctypes.c_void_p
size_t = ctypes.c_size_t
intptr_t = ctypes.c_ssize_t
u8_p = ctypes.POINTER(ctypes.c_uint8)
c_char_p = ctypes.c_char_p

# Operation kind values (cosmos_CosmosOperationKind) and completion outcome values.
KIND_CREATE_ITEM = 19
KIND_READ_ITEM   = 20
KIND_DELETE_ITEM = 23
OUTCOME_OK = 0
ERROR_CODE_SUCCESS = 0


def packed_http(code: int) -> int:
    return ctypes.c_uint32(code).value >> 16


def packed_sub(code: int) -> int:
    return ctypes.c_uint32(code).value & 0xffff


def has_sub(code: int) -> bool:
    return packed_sub(code) != 0


def format_status(code: int) -> str:
    if code == 0:
        return "success"
    if has_sub(code):
        return f"http={packed_http(code)} sub={packed_sub(code)} raw={code}"
    return f"http={packed_http(code)} raw={code}"


class CosmosStringView(ctypes.Structure):
    _fields_ = [
        ("data", u8_p),
        ("len", size_t),
    ]

def text(value):
    if value is None:
        return CosmosStringView()
    data = value.encode("utf-8")
    buffer = ctypes.create_string_buffer(data, max(1, len(data)))
    result = CosmosStringView(ctypes.cast(buffer, u8_p), len(data))
    result._buffer = buffer
    return result


class CosmosPartitionKeyComponentValue(ctypes.Union):
    _fields_ = [
        ("string_value", CosmosStringView),
        ("number_value", ctypes.c_double),
        ("bool_value", ctypes.c_uint8),
    ]


class CosmosPartitionKeyComponent(ctypes.Structure):
    _fields_ = [
        ("kind", ctypes.c_uint8),
        ("value", CosmosPartitionKeyComponentValue),
    ]


# Flat #[repr(C)] request struct. Only the fields used by item operations are
# populated; everything else stays NULL / sentinel.
class CosmosOperationRequest(ctypes.Structure):
    _fields_ = [
        ("kind", ctypes.c_int32),
        ("account", void_p),
        ("database", void_p),
        ("container", void_p),
        ("item_id", CosmosStringView),
        ("resource_link", CosmosStringView),
        ("partition_key", void_p),
        ("partition_key_components", ctypes.POINTER(CosmosPartitionKeyComponent)),
        ("partition_key_len", size_t),
        ("feed_range", void_p),
        ("body", u8_p),
        ("body_len", size_t),
        ("session_token", CosmosStringView),
        ("activity_id", CosmosStringView),
        ("continuation_token", CosmosStringView),
        ("max_item_count", ctypes.c_int32),
        ("max_fan_out", ctypes.c_uint32),
        ("patch_max_attempts", ctypes.c_uint8),
        ("populate_index_metrics", ctypes.c_int8),
        ("populate_query_metrics", ctypes.c_int8),
        ("precondition_kind", ctypes.c_int32),
        ("precondition_etag", CosmosStringView),
        ("options", void_p),
        ("patch_tracking_id", CosmosStringView),
        ("patch_tracking_capacity", ctypes.c_uint16),
        ("patch_tracking_retention_seconds", ctypes.c_uint32),
        ("options_snapshot", void_p),
    ]


# A drained completion. All pointers are borrowed until free_completions.
class CosmosCompletion(ctypes.Structure):
    _fields_ = [
        ("outcome", ctypes.c_int32),
        ("status", ctypes.c_int32),
        ("user_data", intptr_t),
        ("http_status_code", ctypes.c_uint16),
        ("is_from_wire", ctypes.c_uint8),
        ("message", c_char_p),
        ("next_continuation", c_char_p),
        ("backtrace", c_char_p),
        ("headers", void_p),
        ("headers_len", size_t),
        ("body", u8_p),
        ("body_len", size_t),
        ("diagnostics", void_p),
        ("driver", void_p),
        ("container", void_p),
        ("backing", void_p),
    ]


req_p = ctypes.POINTER(CosmosOperationRequest)
comp_p = ctypes.POINTER(CosmosCompletion)
component_p = ctypes.POINTER(CosmosPartitionKeyComponent)

_runtime_build         = _decl("cosmos_runtime_build", [void_p, ctypes.POINTER(void_p), ctypes.POINTER(void_p)], ctypes.c_int32)
_runtime_free          = _decl("cosmos_runtime_free", [void_p], None)
_cq_create             = _decl("cosmos_completion_queue_create", [void_p, void_p], void_p)
_cq_wait               = _decl("cosmos_completion_queue_wait", [void_p, comp_p, size_t, ctypes.c_uint32], size_t)
_cq_free               = _decl("cosmos_completion_queue_free", [void_p], None)
_cq_free_completions   = _decl("cosmos_completion_queue_free_completions", [comp_p, size_t], None)
_acct_with_key         = _decl("cosmos_account_ref_with_master_key", [CosmosStringView, CosmosStringView, ctypes.POINTER(void_p), ctypes.POINTER(void_p)], ctypes.c_int32)
_acct_free             = _decl("cosmos_account_ref_free", [void_p], None)
_driver_goc_blk        = _decl("cosmos_driver_get_or_create_blocking", [void_p, void_p, void_p, ctypes.POINTER(void_p), ctypes.POINTER(void_p)], ctypes.c_int32)
_driver_free           = _decl("cosmos_driver_free", [void_p], None)
_resolve_container_blk = _decl("cosmos_driver_resolve_container_blocking", [void_p, void_p, CosmosStringView, CosmosStringView, ctypes.POINTER(void_p), ctypes.POINTER(void_p)], ctypes.c_int32)
_container_free        = _decl("cosmos_container_ref_free", [void_p], None)
_pk_create             = _decl("cosmos_partition_key_create", [component_p, size_t, ctypes.POINTER(void_p)], ctypes.c_int32)
_pk_free               = _decl("cosmos_partition_key_free", [void_p], None)
_submit_singleton      = _decl("cosmos_submit_singleton_operation", [void_p, req_p, void_p, intptr_t, ctypes.POINTER(ctypes.c_int32)], void_p)
_op_hnd_free           = _decl("cosmos_operation_handle_free", [void_p], None)
_error_free            = _decl("cosmos_error_free", [void_p], None)


def check_status(code: int, err: void_p, what: str) -> None:
    try:
        if code != ERROR_CODE_SUCCESS:
            raise RuntimeError(f"{what} failed: {format_status(code)}")
    finally:
        if err:
            _error_free(err)


def submit(drv, q, req):
    """Issue one request and block for its single completion.

    Returns copied completion data on success. The request struct is only
    borrowed for the call, so the caller's buffers stay valid here and can be
    released afterward.
    """
    pre = ctypes.c_int32(0)
    h = _submit_singleton(drv, ctypes.byref(req), q, intptr_t(0), ctypes.byref(pre))
    if not h:
        raise RuntimeError(f"submit pre-flight failed: {format_status(pre.value)}")
    comp = CosmosCompletion()
    n = 0
    try:
        n = _cq_wait(q, ctypes.byref(comp), 1, 30_000)
    finally:
        _op_hnd_free(h)
    if n == 0:
        raise RuntimeError("queue drained or shut down before a completion arrived")

    try:
        message = comp.message.decode("utf-8") if comp.message else ""
        body = ctypes.string_at(comp.body, comp.body_len) if comp.body and comp.body_len else b""
        if comp.outcome != OUTCOME_OK:
            raise RuntimeError(f"operation failed ({format_status(comp.status)}): {message}")
        return {
            "status": comp.status,
            "http_status": comp.http_status_code,
            "body": body,
        }
    finally:
        _cq_free_completions(ctypes.byref(comp), n)


def item_request(kind, container, pk, item_id=None, body=b""):
    """Build a flat request for an item operation. `container`, `pk`, `item_id`,
    and `body` are borrowed by the submit call; the caller keeps ownership."""
    req = CosmosOperationRequest()
    req.kind = kind
    req.container = container
    req.partition_key = pk
    req._item_text = text(item_id)
    req.item_id = req._item_text
    req.max_item_count = -1
    if body:
        buf = (ctypes.c_uint8 * len(body)).from_buffer_copy(body)
        req.body = ctypes.cast(buf, u8_p)
        req.body_len = len(body)
        req._body_buf = buf  # keep the backing buffer alive for the call
    return req


def main() -> int:
    rt = void_p()
    q = None
    acct = void_p()
    drv = void_p()
    container = void_p()
    pk = void_p()
    try:
        # 1. Runtime + queue. Pass None for defaults. For overrides, zero-initialize
        #    cosmos_runtime_options_t, set the desired fields, and pass byref(options).
        err = void_p()
        check_status(_runtime_build(None, ctypes.byref(rt), ctypes.byref(err)), err, "runtime build")
        q = _cq_create(rt, None)

        # 2. Account -> driver -> container.
        err = void_p()
        check_status(_acct_with_key(
            text("https://localhost:8081/"),
            text("C2y6yDjf5/R+ob0N8A7Cgv30VRDJIWEHLM+4QDU5DE2nQ9nDuVTqobD4b8mGGyPMbIZnqyMsEcaGQy67XIw/Jw=="),
            ctypes.byref(acct), ctypes.byref(err),
        ), err, "account ref")
        err = void_p()
        check_status(_driver_goc_blk(rt, acct, None, ctypes.byref(drv), ctypes.byref(err)), err, "driver create")
        err = void_p()
        check_status(_resolve_container_blk(rt, drv, text("sample-db"), text("sample-coll"), ctypes.byref(container), ctypes.byref(err)), err, "resolve container")

        # 3. Partition key.
        pk_bytes = b"tenant-42"
        pk_buffer = ctypes.create_string_buffer(pk_bytes, max(1, len(pk_bytes)))
        component = CosmosPartitionKeyComponent(
            kind=0,
            value=CosmosPartitionKeyComponentValue(
                string_value=CosmosStringView(
                    data=ctypes.cast(pk_buffer, u8_p),
                    len=len(pk_bytes),
                ),
            ),
        )
        check_status(_pk_create(ctypes.byref(component), 1, ctypes.byref(pk)), None, "partition key create")

        # 4. CREATE.
        body = json.dumps({"id": "doc1", "pk": "tenant-42", "name": "hello"}).encode("utf-8")
        create = submit(drv, q, item_request(KIND_CREATE_ITEM, container, pk, "doc1", body=body))
        print(f"CREATE status={create['http_status']}")

        # 5. READ.
        read = submit(drv, q, item_request(KIND_READ_ITEM, container, pk, "doc1"))
        print(f"READ status={read['http_status']} body={read['body'].decode('utf-8')}")

        # 6. DELETE.
        delete = submit(drv, q, item_request(KIND_DELETE_ITEM, container, pk, "doc1"))
        print(f"DELETE status={delete['http_status']}")
        return 0
    finally:
        # Tear down every owned handle that was successfully created, in
        # reverse order. The guards make this safe even if an early step
        # raised before its handle was populated.
        if pk:
            _pk_free(pk)
        if container:
            _container_free(container)
        if drv:
            _driver_free(drv)
        if acct:
            _acct_free(acct)
        if q:
            _cq_free(q)
        if rt:
            _runtime_free(rt)


if __name__ == "__main__":
    sys.exit(main())
```

---

## Notes that apply to all four bindings

1. **Handle every return code and outcome.** The Go and Python samples above
   show the pattern end-to-end: check the pre-flight `cosmos_status_code_t`,
   check `cosmos_completion_outcome` against `OK`, and on a non-OK outcome pull
   `cosmos_completion_take_error` to read the rich `cosmos_error_t` (then free
   it) before deciding whether to retry / surface / log. The C# and Java
   samples abbreviate this for space, but production bindings should follow the
   Go/Python shape.
2. **Single producer / single consumer per queue is the v1 contract.**
   Multiple producers (one per submit thread) are fine; multiple concurrent
   `cosmos_cq_wait` consumers on the same queue are undefined behavior. Most
   language bindings will dedicate one "receive-loop" thread that
   demultiplexes completions into per-call condition variables / channels via
   the `user_data` correlation pointer.
3. **`user_data`** is opaque — round-tripped verbatim onto the completion. The
   standard pattern is to allocate a small per-call struct on the heap, pass
   its pointer as `user_data`, and use it on the consumer side to correlate
   the completion with the calling thread.
4. **Lifetime ownership cheat-sheet:**
   - `_blocking` / `_create` / `_get_or_create_*` / `_build` produce handles
     the caller owns and must `_free`.
   - The submit entry points
     (`cosmos_submit_singleton_operation` /
     `cosmos_submit_operation`) only **borrow** the
     `cosmos_CosmosOperationRequest` and every pointer it carries for the
     duration of the call; the wrapper copies what it needs before returning,
     so the host may free its buffers immediately afterward.
   - `cosmos_completion_take_response` / `_take_error` transfer ownership out
     of the completion; the response/error is freed independently.
   - Completion handles must be freed via `cosmos_completion_free`.
   - Operation handles (`cosmos_operation_handle_t *`) returned by the submit
     entry points are freed via `cosmos_operation_handle_free`.
5. **Schema-agnostic data plane.** The wrapper never serializes user
   payloads — host SDKs build JSON (or any other body format the service
   accepts) themselves and hand the bytes to the request via
   `cosmos_operation_request_t.body` / `.body_len`.
   Bytes are **copied** before the submit call returns; callers may release
   their source buffer immediately.
6. **Diagnostics on every completion.** When an operation produces driver
   diagnostics, the completion's `diagnostics` field points at an opaque
   `cosmos_diagnostics_t` owned by the completion (NULL when none are
   available). It is populated on success and on errors that carry
   diagnostics — including timeouts — and stays valid until the completion is
   freed; do not free it separately. Read it with the NULL-safe
   `cosmos_diagnostics_*` accessors: scalar rollups
   (`total_request_charge`, `total_elapsed_micros`, `request_count`),
   operation-level status (`is_completed`, `is_failure`),
   the `iter_regions_contacted` / `iter_attempts` visitors (per-attempt
   endpoint, region, status + sub-status, latency, and RU), and a borrowed
   JSON snapshot via `to_json` (which takes a verbosity selector). Under a
   retry storm the per-attempt list can be a compacted subset — `is_compacted`
   / `retained_request_count` report that, while `request_count` and
   `total_request_charge` stay exact.
7. **Shared runtime caches.** Every construction creates a fresh driver, but
   container references, account metadata and runtime transport resources are
   shared. Cached container references can reuse another same-account client's
   credentials; use separate runtimes when that is not intended.

## Repository archaeology — files removed by PR #4103

The earlier `azure_data_cosmos_native` crate (removed in
[PR #4103](https://github.com/Azure/azure-sdk-for-rust/pull/4103),
commit `ccf43caae`) shipped a handful of files that have **not** been
reintroduced in this crate; their content now lives elsewhere:

| Old file | New location |
| --- | --- |
| `azurecosmos.pc.in` (pkg-config template) | This crate ships a sibling `azurecosmosdriver.pc.in` with the same shape but a new package name. |
| `docs/next_generation_sdks_design_principles.md` | Folded into [sdk/cosmos/docs/specs/0019-native-wrapper.md section 2](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0019-native-wrapper.md). |
| `c_tests/test_common.h` runtime / client / database fixtures | Re-added incrementally as the corresponding C entry points land. |

If you are spelunking the git history of the old crate looking for a behavior
or test that "should be here", that table is the first place to check.
