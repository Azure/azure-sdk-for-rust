# Session token scoping on the Rust gateways

## Motivation and scope

A token is a lower bound on progress, not a routing instruction. After a split,
a response may carry child progress before the routing map lists the child.
Both gateways can repair the routing map independently of session capture.
This does not change account consistency, service validation, or `404/1002` recovery.

## Request selection and outcomes

An eligible request uses effective Session consistency and is a read, a batch,
or a multi-write operation. Query-plan requests do not carry a session token.
An explicit token takes precedence over automatic session progress even when
automatic capture is disabled.

| Input on an eligible request | Preparation and wire result |
| --- | --- |
| Explicit, no comma | Forward unchanged. A bare value, `0:100`, `9:bad`, and a token naming another range take the same path. No parsing, session-only lookup, or fallback. V2 omits empty strings during encoding. |
| Explicit compound (even a trailing comma) or nonempty automatic cache (even one range) | Resolve the online target from an explicit physical range, a complete logical key, or a range learned on an attempt. Select only target and recorded parent IDs. |
| Explicit compound, no partition map yet (bootstrap) | Load the initial map before data dispatch. Propagate the metadata error. If the lookup finishes without a usable map after bounded recovery, return `503/20305` (`ClientTopologyResolutionFailed`). Neither failure sends a data request. |
| Request preparation fails to refresh an existing map | Both paths keep the last usable map. A retry can scope progress to a target learned from the previous response. |
| All selected values are vectors | Merge them, including repeated caller IDs. Emit one token labeled with the **target** ID. Parent-only progress is usable without a forced refresh. |
| Selected simple LSN or invalid caller vector (including repeated region fields) | Omit the whole token and record a fallback. Never substitute cached progress. Invalid input alone does not cause a client error, refresh, or retry. |
| Unrelated value malformed, duplicated, or a simple LSN | Ignore it. Example: target `2`, parent `0`, token `3:bad,0:1#18,2:1#4,2:1#20,3:99` sends `2:1#20`. |
| Loaded map, target missing or offline, or no matching progress | Allow at most one lookup or forced refresh per pipeline call. If still unresolved, omit the token and record a fallback, even when all progress belongs to known siblings. |
| Automatic cache empty or disabled | Do not attach cached progress. No session-only metadata fetch. |
| Automatic progress, initial session-only lookup fails | Omit the token with a fallback diagnostic. |

Cancellation or an exhausted operation deadline before dispatch still stops the
request. Mandatory routing for the operation itself is separate from session scoping.

Caller segments are parsed after selection. The cache already holds parsed,
per-range values. Both paths merge all vectors of the newest version first,
taking the maximum global and per-region progress. Older versions can advance
overlapping regions only. For target `2` with parents `0` and `1`, both paths
omit `0:100,1:200` and resolve `0:1#100#7=9,1:2#12#8=6,2:2#11#7=1` to `2:2#12#7=9#8=6`.

## Response capture, state ownership, and retries

When enabled, automatic capture accepts success, `409`, `412`, and `404` other
than `404/1002` for a resolved container, excluding master reads. Only the
winning hedge advances the cache. Progress belongs to the container RID;
a retained map cannot use a replacement container's progress.

The [partition range cache](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0007-partition-key-range-cache.md)
shares background repair for unknown IDs in the serving range header or valid
session token segments on these partitioned responses. Disabling capture prevents
storage and automatic reuse, not routing repair. Cold maps stay cold. Known
offline or retired ranges, malformed segments, and responses for superseded
container RIDs do not trigger repair.
Ordinary data requests return without waiting or replaying. Repair uses metadata
transport timeouts, not the completed operation's deadline. Failure logs the
status, not the token, and preserves progress. A later response can retry repair.
Invalidation or dropping the driver cancels the work.

Request-side metadata preparation is separate: retries and hedge arms share one
lookup budget per pipeline call. The shared partition map read uses the default
read strategy, not a caller override intended for the data operation. An empty
snapshot awaiting eviction is not an initialized map. New attempts can re-scope
the original caller token; transport retries within an attempt reuse its prepared token.

### Correcting a stale scope

1. Check only a replay-safe partitioned read that sent a scoped caller compound
   and returned success (including `304`) or `404` other than `404/1002`. For a
   hedge, check only the winner. Exclude writes, batches, internal PATCH reads,
   query plans, single tokens, automatic progress, and omitted tokens. Never
   replay an initial change-feed `Now` poll (`If-None-Match: *`): a second poll
   could skip intervening writes. A concrete continuation fixes the start point.
2. Compare the sent prefix with the serving range ID, stripping a collection
   RID qualifier. If unavailable, use a single response token's prefix.
   A missing or matching ID needs no correction.
3. On mismatch, join or start a refresh unless a newer map already accounts
   for the serving range. A concurrent `304` alone doesn't confirm a child.
   The earlier of the operation deadline and metadata timeout bounds the wait.
   Return the actual refresh failure with operation diagnostics, or `503/20305`
   if no usable map remains.
4. Scope the original compound to the serving range and its parents. If that
   range is absent, use the refreshed logical key target. Never redirect a
   physically pinned request. Keep the first response if there's no safe
   barrier or the response already proves it. Equal-version vectors must have
   the same regions and no lower global or regional progress. A newer version
   must not regress in shared regions. Older, malformed, or ambiguous progress
   cannot prove the barrier.
5. Otherwise, retry once on the winning endpoint with the corrected token.
   Don't start another hedge or reset the deadline. Preserve both attempts
   and their charges. Normal service recovery still applies, including
   `404/1002`, `410`, and `449`. A second mismatch can't trigger another correction.

For example, the caller supplies `0:1#24,1:1#26`. A stale map puts the key in
parent `0`, so the request sends `0:1#24`. If the response reports child `1`,
the refreshed map confirms its parent and the required token is `1:1#26`.
The driver keeps a response with `1:1#30` but retries one with `1:1#25`.
Disabling capture changes neither decision.

### Omission and diagnostics

Omitting a token does **not** enforce its barrier. For example, if range `2` has
parent `0`, `2:1#10,0:bad`, `2:1#10,0:5`, and `0:99,2:4` all omit the token.
The single token `2:5` passes through, but `2:5,` is compound and is omitted. The
`compound_session_token_fallback` diagnostic records `session_downgraded_to_eventual`
when selected progress is unsafe or topology remains unresolved, including batches
and writes on multi-write accounts. If all progress IDs are known but none is in
the target lineage, the token is omitted without a fallback diagnostic. This label
describes the loss of the barrier, not a change to wire consistency or read strategy.

## Transport and implementation differences

Both Rust gateways make the same selection and error decision. V1 sends the
value in `x-ms-session-token`; V2 uses RNTBD request token `0x0005`. A missing
barrier means absence on the wire, not an empty token.

V2 expects one range-prefixed vector for API version `2020-07-15`. A forwarded
bare value, a simple `range:lsn`, or several values separated by commas or
semicolons can be rejected by the service. Ineligible requests strip the token;
the backend can validate a supplied token even when Session is not requested.
On responses, the thin transport pairs a bare vector with its response range
ID before capture. Repeated session or range fields cannot prove progress.

Compute's explicit-token helper parses each segment, then merges only target and
known parent segments (including duplicates). Malformed values fail parsing;
opposite selected kinds fail during merge. The HTTP mapping for a mixed-kind
merge is not verified. Compute's vector merge rejects incompatible equal-version
region sets; Rust keeps their union. Unlike Compute, Rust ignores malformed unrelated
values and continues without a token for any selected non-vector or invalid vector.
Server-side item routing must find a backend target independently
of the token; an unrelated ID present only in a token cannot select a route.
A successfully routed read can omit a token with no matching progress. This is
different from failing to find a backend target, where no item request can be sent
on that attempt. Neither a server routing error nor a particular public status for
an offline range follows from the client's scoping policy.
