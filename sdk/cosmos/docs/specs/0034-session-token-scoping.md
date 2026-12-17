# Session token scoping on the Rust gateways

## Motivation and scope

A token is a lower bound on progress, not a routing instruction. After a split,
a response may carry child progress before the routing map lists the child.
Both gateways capture that progress immediately for use once routing is available.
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
| Refresh of an existing map fails | Both paths keep the last usable map. A retry can scope progress to a target learned from the previous response. |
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
shares background repair for unknown IDs **inside accepted response tokens**.
Known offline or retired ranges and malformed values do not trigger repair.
The data result returns without waiting or replaying. Repair uses metadata
transport timeouts, not the completed operation's deadline. Failure logs the
status, not the token, and preserves progress. A later response can retry repair.
Invalidation or dropping the driver cancels the work.

Request-side metadata preparation is separate: retries and hedge arms share one
lookup budget per pipeline call. The shared partition map read uses the default
read strategy, not a caller override intended for the data operation. An empty
snapshot awaiting eviction is not an initialized map. New attempts can re-scope
the original caller token; transport retries within an attempt reuse its prepared token.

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
ID before capture.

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
