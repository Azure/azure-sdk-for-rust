# Session token scoping on the Rust gateways

## Motivation and scope

A session token carries a lower bound on progress, not a routing instruction.
A request routed to one physical partition may need progress from that range
and its parents, but not from unrelated ranges. After a split, a service
response can supply a child barrier before the client's routing map lists the
child. The next read should be able to use that barrier when routing is available.

This design covers request preparation and response capture on Gateway V1 and
Gateway V2. It does not change account consistency, service validation,
or the protocol for retrying a `404/1002`. Single caller tokens are opaque:
passing one through does not mean the service will accept it.

## Request selection and outcomes

An eligible request uses effective Session consistency and is a read, a batch,
or a multi-write operation. Query-plan requests do not carry a session token.
An explicit token takes precedence over automatic session progress even when
automatic capture is disabled.

| Input on an eligible request | Preparation and wire result |
| --- | --- |
| Explicit, no comma | Forward unchanged. A bare value, `0:100`, `9:bad`, and a token naming another range take the same path. No parsing, session-only lookup, or fallback. V2 omits empty strings during encoding. |
| Explicit, contains a comma (even a trailing comma) | Resolve the target from an explicit physical range, a complete logical key, or a range learned on an attempt. Select target and recorded parent IDs before parsing values. |
| Explicit compound, no partition map yet (bootstrap) | Load the initial map before data dispatch. Propagate the metadata error. If the lookup finishes without a usable map after bounded recovery, return `503/20305` (`ClientTopologyResolutionFailed`). Neither failure sends a data request. |
| Explicit compound, refresh of an existing map fails | Keep the last usable map. Send safely scoped target or parent progress if available; otherwise omit the token and record a fallback diagnostic. A retry can use a target learned from the previous response. |
| Explicit compound, all selected values are valid vectors | Merge them, including repeated IDs. Emit one token labeled with the **target** ID. Parent-only progress is usable without a forced refresh. |
| Explicit compound, any selected value is a simple LSN or malformed vector (including repeated region fields) | Send the request without a token and record a fallback diagnostic. Never send a partial merge or substitute cached progress. Invalid input alone does not cause a client error, refresh, or retry. |
| Unrelated value malformed, duplicated, or a simple LSN | Ignore it. Example: target `2`, parent `0`, token `3:bad,0:1#18,2:1#4,2:1#20,3:99` sends `2:1#20`. |
| Loaded map, target missing or offline, or no matching progress | Allow at most one lookup or forced refresh per pipeline call. Re-evaluate the original token. Omit it if there is still no usable target progress. This is not a bootstrap error. |
| Automatic cache empty or disabled | Do not attach cached progress. No session-only metadata fetch. |
| Automatic cache contains progress | Scope even a single cached range. An online untouched range stays at Session without a token when other cached IDs are known present. Unknown or possibly ancestral retired IDs make the result ambiguous. |
| Automatic selected values mix simple and vector | Omit the token with a fallback diagnostic. Do not turn retained client state into a persistent invalid-caller error. |
| Automatic progress, session-only lookup or refresh fails | Omit the token with a fallback diagnostic, even if this was the first lookup. |

Cancellation or an exhausted operation deadline before dispatch still stops the
request. Mandatory routing for the operation itself is separate from session scoping.

Only automatic scoping merges simple values, using the higher LSN. Equal-version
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
   gone, schedule a background routing refresh. Capture uses the ID **inside the
   response token**. Known offline IDs, retired IDs, and malformed values
   do not trigger this lookup.
3. Concurrent responses for the same snapshot share one cache-owned fill. A newer
   map cannot be replaced by an older observation. A cold lazy map stays cold;
   this does not prevent subsequent request-side topology resolution.
4. Return the data result, including any service error, without waiting for
   repair. Reads can use the old map until publication. The fill uses metadata
   transport timeouts, not the completed operation's deadline. Failure logs a
   warning with the status, not the token, and leaves captured progress intact.
   Invalidation or dropping the driver cancels the work. A later response can
   trigger another repair if the range is still unknown.

Request-side metadata preparation is separate: retries and hedge arms share one
lookup budget per pipeline call. The shared partition map read uses the default
read strategy, not a caller override intended for the data operation. An empty
snapshot awaiting eviction is not an initialized map. New attempts can re-scope
the original caller token; transport retries within an attempt reuse its prepared token.

Response capture repairs routing for future requests. It does not replay
the request that returned the token.

### Omission and diagnostics

Omitting a token does **not** enforce its barrier. For example, if range `2` has
parent `0`, `2:1#10,0:bad`, `2:1#10,0:5`, and `0:99,2:4` all omit the token.
The single token `2:5` passes through, but `2:5,` is compound and is omitted. The
`compound_session_token_fallback` diagnostic records `session_downgraded_to_eventual`
for every fallback, including batches and writes on multi-write accounts. This
label describes the loss of the barrier, not a change to wire consistency or read strategy.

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
