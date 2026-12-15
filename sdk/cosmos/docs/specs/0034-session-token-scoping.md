# Session token scoping on the Rust gateways

## Motivation and scope

A session token carries a lower bound on progress, not a routing instruction.
A request routed to one physical partition may need progress from that range
and its parents, but not from unrelated ranges. After a split, a service
response can supply a child barrier before the client's routing map lists the
child. The next read should be able to use that barrier when routing is available.
The current read may also have sent a parent token while a child served it.
Detect that mismatch from the response instead of checking every outgoing range
ID against the routing map on every request.

This design covers request preparation and response capture on Gateway V1 and
Gateway V2. It does not change account consistency, service validation,
or the protocol for retrying a `404/1002`. Single caller tokens are opaque:
passing one through does not mean the service will accept it.

In 1.1.1, even a single range-prefixed token could trigger a lookup. A failed
lookup, duplicate selected ID, malformed selected value, or mix of selected
token kinds could cause the driver to drop the token and switch a Session read
to Eventual. The rules below distinguish invalid caller input from missing
progress. Neither omission nor refresh failure changes the configured consistency
or read strategy.

## Request selection and outcomes

An eligible request uses effective Session consistency and is a read, a batch,
or a multi-write operation. Query-plan requests do not carry a session token.
An explicit token takes precedence over automatic session progress even when
automatic capture is disabled.

| Input on an eligible request | Preparation and wire result |
| --- | --- |
| Explicit, no comma | Forward unchanged. A bare value, `0:100`, `9:bad`, and a token naming another range take the same path. No parsing, session-only lookup, or fallback. V2 omits empty strings during encoding. |
| Explicit, contains a comma | Resolve the target from an explicit physical range, a complete logical key, or a range learned on an attempt. Select target and recorded parent IDs before parsing values. |
| Explicit compound, no partition map yet (bootstrap) | Load the initial map before data dispatch. Propagate the metadata error. If the lookup finishes without a usable map after bounded recovery, return `503/20305` (`ClientTopologyResolutionFailed`). Neither failure sends a data request. |
| Explicit compound, refresh of an existing map fails | Keep the last usable map. Send safely scoped target or parent progress if available; otherwise omit the token and record a fallback diagnostic. A retry can use a target learned from the previous response. |
| Selected values are valid and all simple or all vector | Merge them, including repeated IDs. Emit one token labeled with the **target** ID. Parent-only progress is usable without a forced refresh. |
| Malformed selected value, repeated region in a value, or selected simple and vector values mixed | Send the request without a token and record a fallback diagnostic. Never send a partial merge or substitute cached progress. Invalid input alone does not cause a client error, refresh, or retry. |
| Unrelated value malformed, duplicated, or of another kind | Ignore it. Example: target `2`, parent `0`, token `3:bad,0:99,2:4,2:5` sends `2:99`. |
| Loaded map, target missing or offline, or no matching progress | Allow at most one lookup or forced refresh per pipeline call. Re-evaluate the original token. Omit it if there is still no usable target progress. This is not a bootstrap error. |
| Automatic cache empty or disabled | Do not attach cached progress. No session-only metadata fetch. |
| Automatic cache contains progress | Scope even a single cached range. An online untouched range stays at Session without a token when other cached IDs are known present. Unknown or possibly ancestral retired IDs make the result ambiguous. |
| Automatic selected values mix simple and vector | Omit the token with a fallback diagnostic. Do not turn retained client state into a persistent invalid-caller error. |
| Automatic progress, session-only lookup or refresh fails | Omit the token with a fallback diagnostic, even if this was the first lookup. |

Cancellation or an exhausted operation deadline before dispatch still stops the
request. Mandatory routing for the operation itself is separate from session scoping.

Same-kind merge is version-aware: simple values use the higher LSN. Equal-version
vectors take the maximum global and per-region progress; a newer vector version
supplies the global LSN and region set, retaining higher progress in overlapping
regions. This avoids inventing progress from the global LSN of an older version.

## Response capture, state ownership, and retries

1. Capture progress for a resolved container when automatic session management
   is enabled, independent of the read strategy. Eligible statuses are success,
   `409`, `412`, and `404` other than `404/1002`. Exclude master reads. In a hedge,
   only the winning response advances the cache.
2. Merge parseable response segments into that container generation's session
   state. If an initialized map neither lists an accepted range ID nor marks it
   gone, await one incremental routing refresh. Capture uses the ID **inside the
   response token**, independently of the scope check below. Known
   offline IDs, retired IDs, and malformed values do not trigger this lookup.
3. Concurrent responses for the same snapshot join a cache-owned fill. A newer
   map cannot be replaced by an older observation. A cold lazy map stays cold;
   this does not prevent subsequent request-side topology resolution.
4. Wait no longer than the remaining operation deadline or metadata timeout.
   A failed or timed-out refresh preserves the response (including a service error)
   and captured progress. Diagnostics record `session_topology_refresh_failed`
   without the token. Cancellation detaches that waiter, not the shared fill.
   A later response can retry if the range is still unknown.

Request-side metadata preparation is separate: retries and hedge arms share one
lookup budget per pipeline call. The shared partition map read uses the default
read strategy, not a caller override intended for the data operation. An empty
snapshot awaiting eviction is not an initialized map. New attempts can re-scope
the original caller token; transport retries within an attempt reuse its prepared token.

### Correcting a stale scope

1. Check a successful, replay-safe partitioned read or an ordinary item `404`
   (absent or zero substatus) that actually sent a scoped explicit compound.
   For a hedge, check only the winner. Exclude writes, batches, internal PATCH
   operations, single tokens, cached-only progress, and omitted tokens.
   Never replay a change feed from `Now` (`If-None-Match: *`): preserve the
   first checkpoint so a second poll cannot skip intervening writes. A concrete
   continuation replaces `*` and fixes the starting position.
   `404/1002`, `410`, and other service errors keep their existing handlers.
2. Compare the range prefix **sent on this attempt** with the serving range
   reported in the response. A missing or matching ID needs no correction.
   Neither a response token prefix, a request routing hint, nor an ID learned
   on a previous attempt is evidence of which range served this response.
3. On mismatch, check the latest partition map. Refresh the observed snapshot
   if still current, sharing the same fill as automatic capture. This works
   with capture disabled and without a response token. Keep the first response
   on refresh error, timeout, or if the map cannot confirm the new scope.
4. Resolve the original key or physical constraint on the refreshed map. Never
   route by the header or change a pinned range. Require an online target
   matching the serving ID and a valid token from the **original compound**
   scoped to that target and its parents. Do not replay without a barrier,
   substitute captured progress, or retry with an unchanged scope.
5. Keep the first result if its session token proves the serving range already
   meets the corrected barrier. Compare only this response, never cached or
   merged progress. Simple LSNs must meet or exceed the required LSN. For
   equal vector versions, require the same region set and no regression in
   global or regional LSNs. A newer topology can change the region set and
   global LSN, but progress in shared regions must not regress.
6. Otherwise, including for absent, malformed, wrong-range, older, or
   incomparable evidence, retry once per pipeline invocation without a fresh hedge or
   deadline. The corrected attempt can incur additional RUs. The same operation
   diagnostics retain both requests and their charges. Hedge diagnostics
   identify the race winner; `serving_region()` identifies the final attempt
   if a subsequent retry produced the response. Normal transport and
   regional recovery still apply; this correction does not consume the
   `404/1002` retry budget. A second mismatch cannot trigger another correction.

For example, `0:1#14,3:1#40` scopes to `0:1#14` on a stale map. If range `2`
served the read and the map now places the key in `2` with parent `0`, the
retry sends `2:1#14`. The ID is part of the barrier; the LSN need not increase.
If the caller also supplied `2:1#25`, the retry instead sends `2:1#25`.
In that case, a response of `2:1#20` still needs the retry, but `2:1#25`
or `2:1#30` avoids the extra read. Both paths repair the map.

### Omission and diagnostics

Omitting a token does **not** enforce its barrier. For example, if range `2` has
parent `0`, neither `2:1#10,0:bad` nor `2:1#10,0:5` sends a token. The
`compound_session_token_fallback` diagnostic records `session_downgraded_to_eventual`
for every fallback, including batches and writes on multi-write accounts. This
label describes the loss of the barrier, not a change to wire consistency or read strategy.

## Transport and implementation differences

Both Rust gateways make the same selection and error decision. V1 sends the
value in `x-ms-session-token`; V2 uses RNTBD request token `0x0005`. A missing
barrier means absence on the wire, not an empty token.

V2 expects one range-prefixed vector for the current API version. A forwarded
bare value, a simple `range:lsn`, or several values separated by commas or
semicolons can be rejected by the service. Ineligible requests strip the token;
the backend can validate a supplied token even when Session is not requested.
On responses, the thin transport pairs a bare vector with its response range
ID before capture. For the mismatch check, V1 reads the actual
`x-ms-documentdb-partitionkeyrangeid` response header. V2 uses the separate
RNTBD response range field, not the reconstructed token. Whether a service
returns this evidence for any particular request is not guaranteed.

| Aspect | Rust | [Java gateway proposal](https://github.com/Azure/azure-sdk-for-java/pull/51626) |
| --- | --- | --- |
| Compound input | Comma selects scoping, including a trailing comma. No comma means opaque passthrough. | Recognizes comma and semicolon separators. |
| Parsing | Validates only selected values. Omits the token for malformed or mixed selected values and ignores malformed unrelated progress. | Validates every segment up front, even after a match. Its gateway design specifies vector parsing; do not infer a mixed-kind HTTP mapping from it. |
| Duplicates and vector merge | Merges same-kind target and parent duplicates. Equal-version region sets can be combined. | Also merges selected duplicates, but documents an error for incompatible same-version region sets. |
| Stale map | Usable parent progress suffices on the first attempt. Unknown response progress triggers inline capture repair. A serving-range mismatch can trigger one map-confirmed retry of an explicit compound read. | Requires an exact target match on the first pass, refreshes on a miss, then considers parents. Metadata errors and valid no-match have distinct outcomes. |

Compute's explicit-token helper parses each segment, then merges only target and
known parent segments (including duplicates). Malformed values fail parsing;
opposite selected kinds fail during merge. The HTTP mapping for a mixed-kind
merge is not verified. Compute's vector merge rejects incompatible equal-version
region sets; Rust keeps their union. Unlike Compute, Rust ignores malformed unrelated
values and continues without a token for invalid or mixed selected progress.
Server-side item routing must find a backend target independently
of the token; an unrelated ID present only in a token cannot select a route.
A successfully routed read can omit a token with no matching progress. This is
different from failing to find a backend target, where no item request can be sent
on that attempt. Neither a server routing error nor a particular public status for
an offline range follows from the client's scoping policy.
