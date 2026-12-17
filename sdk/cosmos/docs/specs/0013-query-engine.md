<!-- cspell:ignore queryengines LALR WCHAR bitflags STARTSWITH ENDSWITH LTRIM RTRIM sqlparser -->
# Cosmos DB Query Engine — Rust Implementation

## Summary

A subset of the C++ query engine has been ported to Rust, enabling:

1. **Client-side query plan generation** — Parse SQL text, extract partition key filters, and produce structural query info (aggregates, ORDER BY, GROUP BY, DISTINCT, etc.) without a Gateway roundtrip.
2. **In-memory query evaluation** — Match JSON documents against SQL WHERE clauses and apply SELECT projections, for use in test emulators.

The implementation lives entirely inside the `azure_data_cosmos_driver` crate. In normal builds the query subsystem remains crate-private; test builds and the `__internal_testing` feature expose temporary validation entry points (`query` and `__test_only_generate_query_plan_for_pk_paths`) so parity tests can exercise the local planner without making it part of the supported surface.

The supported SDK query path integrates the local planner as a pre-Gateway optimization in `CosmosDriver::resolve_query_plan`. It plans plain queries with simple container roots, validated array JOINs, scalar subqueries, UDFs, TOP, OFFSET/LIMIT, streaming ORDER BY, DISTINCT compositions, ordinary aggregates, and dotted-path GROUP BY. It reproduces the required service rewrites and falls back for derived-table or nested document sources, source-less aggregates, unsupported projection shapes, computed/indexed grouping keys, non-streaming ORDER BY, and hybrid-search metadata. Contradictory partition key filters short-circuit ordinary feeds to `DrainedLeaf`; aggregate queries keep a backend source so empty-input reductions still produce the required result.

---

## Architecture

### Buffered-query admission

Before allocating a client-buffering pipeline or issuing item-query requests,
the driver validates the normalized global plan from every provider. Metadata
and query-plan requests may precede this check. Non-streaming ORDER BY (including
buffered vector search) and unordered DISTINCT require a finite global TOP or
LIMIT, with OFFSET plus effective take at most the per-query
`max_buffered_query_window: u64` (default 1000). There is no opt-out, including
when the configured maximum is `u64::MAX`. Cross-partition GROUP BY uses this
same setting as a runtime cap on unique groups retained across all partitions
and pages, failing before it adds a group beyond the cap. GROUP BY does not
require TOP/LIMIT for this runtime cap. Ordering metadata does not exempt an
unordered DISTINCT stage.

Zero is a valid maximum and bound; TOP combined with LIMIT uses the smaller
value. OFFSET still counts when take is zero. Checked addition rejects overflow
as an admission error (400/20125), as it does missing bounds or excess windows.
OFFSET alone, page-size hints, fan-out, consumer-side take, nested subquery TOP,
and per-range rewritten bounds do not establish a global output bound.

Complete logical-partition-key pass-through and provably empty local resolutions
are exempt. Partial hierarchical keys and explicit ranges still use the policy,
even if they currently touch only one physical partition. Ordinary streaming
queries, streaming ORDER BY without unordered DISTINCT, and ordered DISTINCT
retain their existing behavior.

Non-streaming execution uses a bounded top-k heap with a checked OFFSET + take
window, then sorts retained candidates, applies OFFSET, and paginates the result.
There is no unbounded execution representation. Admission is fixed when the plan is built.
This is not a byte-level memory budget or a limit on documents scanned. The
GROUP BY limit caps group count, not the size of each group key or aggregate
state.

Raising the maximum does not enable unsupported query compositions. Cross-partition
plans using client-side unordered DISTINCT or non-streaming ORDER BY stages
reject continuation tokens with 400/20124. Complete logical-partition-key queries
bypass these stages and their client-side continuation restrictions.
Service validation remains authoritative. In particular, a service rejection of
a no-TOP vector query is not bypassed or replaced by a fabricated large TOP.
Deterministic buffered-node tests cover finite-window execution independently
of live service availability.

```text
SQL Text
  → Lexer (hand-crafted tokenizer)
  → Parser (recursive descent with Pratt precedence)
  → QueryPlan { pk_filters, query_info }
      ├── pk_filters: PartitionKeyFilter (Equality / InList / Unconstrained / Contradictory / NotEvaluated)
      └── query_info: LocalQueryInfo (structural analysis from the AST)

Gateway response (when issued)
  → GatewayQueryPlan { partition_key_ranges, query_info: GatewayQueryInfo }
```

The `LocalQueryInfo` and `GatewayQueryInfo` types are intentionally **not**
unified (see commit marker `F21`). `LocalQueryInfo` carries fields the AST
can populate (`has_join`, `has_subquery`, `has_where`, `has_udf`,
`has_select_value`, …). `GatewayQueryInfo` carries fields only the Gateway
can populate (`rewritten_query`, `group_by_aliases`, `d_count_info`,
`has_non_streaming_order_by`, …). The fields they share are compared by
`gateway_plan::shared_fields_match`, which is the parity surface the
`tests/gateway_query_plan_comparison.rs` suite asserts against. Splitting
the types avoids silently fabricating `false` for local-only booleans on
Gateway responses (and vice versa).

The pipeline goes directly from SQL AST to partition key extraction and structural analysis. No IL layer, no VM — direct AST interpretation.

---

## Module Structure

All modules live under `azure_data_cosmos_driver::query`. The module is `pub(crate)` in normal builds and exposed only for tests / `__internal_testing` validation:

```text
sdk/cosmos/azure_data_cosmos_driver/src/query/
├── mod.rs            # Module root, re-exports parse()
├── ast/mod.rs        # SQL AST types (SqlProgram, SqlQuery, SqlScalarExpression, etc.)
├── lexer/mod.rs      # Hand-crafted tokenizer (TokenKind, Lexer, keyword lookup)
├── parser/mod.rs     # Recursive descent parser, Pratt precedence for expressions
├── local_plan_adapter.rs # Production eligibility, provider adapter, and shared EPK conversion
├── plan/
│   ├── mod.rs        # Query plan generation + LocalQueryInfo type
│   └── tests/
│       └── query_plan_comparison.rs  # Exhaustive structural comparison tests
├── eval/mod.rs       # In-memory evaluator (gated on `__internal_in_memory_emulator`)
├── gateway_plan.rs   # Gateway response envelope (GatewayQueryPlan / GatewayQueryInfo + shared_fields_match)
├── common.rs         # Shared utilities (root alias extraction)
└── value.rs          # CosmosValue: type-aware comparison semantics (gated on `__internal_in_memory_emulator`)
```

### Why Inside the Driver Crate?

- Query plan generation is an internal implementation detail — no external consumer needs the types.
- The driver already has all required dependencies (`serde`, `serde_json`, `azure_core`).
- Keeps the supported public API surface at zero in normal builds; only test/internal feature gates expose validation hooks.
- The split `LocalQueryInfo` / `GatewayQueryInfo` types live next to the
  pieces that produce them (plan generator vs. response deserialization)
  while `gateway_plan::shared_fields_match` keeps the parity contract in
  one place.

---

## Implemented Features

### SQL Parser

Full recursive descent parser for the Cosmos DB SQL dialect:

- SELECT (star, list, VALUE), DISTINCT, TOP
- FROM with aliases, JOINs, array iterators, subqueries
- WHERE with all scalar expression types
- GROUP BY, ORDER BY, OFFSET/LIMIT
- Operators: arithmetic, comparison, logical, bitwise, string concat, coalesce, ternary
- IN, BETWEEN, LIKE (with ESCAPE), IS NULL / IS NOT NULL
- EXISTS, ARRAY, scalar subqueries
- UDF calls (`udf.name(args)`)
- Parameters (`@name`)
- Max nesting depth: 128

### Query Plan Generation

- Partition key filter extraction from WHERE clauses
- Single PK equality, IN lists, hierarchical PK (2 and 3 components)
- AND intersection logic (contradictory, redundant, narrowing)
- OR union logic (equality + equality, equality + IN, IN + IN) with duplicate-value deduplication
- Nested PK paths (e.g., `/address/city`)
- FROM alias resolution
- Full structural analysis populated by the AST: `LocalQueryInfo` with
  `distinct`, `top`, `offset`, `limit`, `order_by`, `group_by`,
  `aggregates`, `has_join`, `has_subquery`, `has_where`, `has_udf`,
  `has_select_value`.

### LocalQueryInfo / GatewayQueryInfo split

- **`LocalQueryInfo`** is produced by the local plan generator from the
  AST. Only fields the AST can populate are present (`has_join`,
  `has_subquery`, `has_where`, `has_udf`, `has_select_value`, plus the
  structural fields above).
- **`GatewayQueryInfo`** is what the Gateway returns over the wire. It
  carries Gateway-only fields (`rewritten_query`, `group_by_aliases`,
  `d_count_info`, `has_non_streaming_order_by`, …) in addition to the
  shared fields.
- `gateway_plan::shared_fields_match(&LocalQueryInfo)` is the comparison
  surface: it explicitly ignores the disjoint Gateway-only / local-only
  fields and only compares the fields both sides can populate. The
  parity test suite (`tests/gateway_query_plan_comparison.rs`) asserts
  through this contract so future divergences are caught early.

### In-Memory Evaluator

Gated behind the `__internal_in_memory_emulator` feature flag. Used by the
in-memory Cosmos DB emulator and inline unit tests. The evaluator
intentionally trades full Cosmos parity for emulator usability — see
`sdk/cosmos/docs/specs/0021-in-memory-emulator.md` for the documented trade-offs.

- `matches_query()`: WHERE clause evaluation against JSON documents
- `project()`: SELECT clause projection
- `query_documents()`: Full query execution (WHERE + SELECT + JOIN + GROUP BY + ORDER BY + TOP + OFFSET/LIMIT)
- 30+ built-in functions (CONTAINS, UPPER, ABS, ARRAY_CONTAINS, etc.)
- SQL LIKE with DP-based pattern matching
- Three-valued logic (undefined AND/OR semantics)
- Cosmos DB comparison semantics (type ordering, cross-type = undefined)
- JOIN expansion with multiple iterator bindings
- GROUP BY with aggregate evaluation (COUNT, SUM, AVG, MIN, MAX)

---

## Testing

- **Exhaustive structural plan comparison tests** covering every `QueryInfo` field, PK extraction pattern, hierarchical PK, AND/OR intersection, nested paths, aliases, and edge cases
- **Inline unit tests** in each module (lexer, parser, plan, eval, value), including typed `GatewayQueryPlan` deserialization coverage in `gateway_plan.rs`
- **Live Gateway validation tests** in `tests/gateway_query_plan_comparison.rs`, behind `__internal_testing`, comparing local plans against Gateway responses using `CosmosOperation::query_plan`
- **Provider-selection integration tests** against the in-memory emulator, proving eligible and contradictory queries avoid Gateway query-plan requests while rewrite-required queries retain Gateway behavior.
- **Production-adapter live tests** compare locally generated structural fields,
  rewrite presence, and canonical query ranges with Gateway plans, then execute
  representative supported shapes against a live account.

## Production provider and fallback contract

Normal builds resolve cross-partition query plans in this order:

1. Local Rust planner.
2. Gateway query-plan endpoint.

Set `PlanOptions::query_plan_mode` to `QueryPlanMode::GatewayOnly` to bypass
local planning, or use `QueryOptions::with_query_plan_mode` in the SDK.
Query-plan mode and `max_buffered_query_window` are per-query only, with defaults
of `LocalPreferred` and 1000. They have no client, account, runtime, or
environment defaults and no authoritative environment override.

When `__internal_native_query_plan` is enabled, the existing native-first behavior is preserved:

1. Native FFI provider (the QueryPlanInterop library bundled by
   `azure_cosmos_queryplan_sys`; skipped on targets without a bundled library,
   including musl).
2. Local Rust planner.
3. Gateway query-plan endpoint.

The local provider accepts plain `SELECT`/`WHERE`, projections, `SELECT VALUE`,
validated array JOINs, scalar subqueries, UDFs, partition-key equality/`IN`, TOP, OFFSET/LIMIT,
streaming ORDER BY, and DISTINCT combinations. ORDER BY and result-window
rewrites follow the service's ordering: ORDER BY first, then OFFSET/LIMIT, then
TOP, with partial DISTINCT results kept below the global window. It declines
composite aggregates, computed/indexed grouping keys, non-streaming ORDER BY, hybrid search, and any
projection whose required rewrite cannot be generated safely. Ordinary
`COUNT`, `SUM`, `AVG`, `MIN`, and `MAX` use local partial-result rewrites for
VALUE and SELECT-list projections. GROUP BY supports dotted-path keys,
including multiple keys and grouping without aggregates.

Every FROM clause must have a bare container-document source with an optional
bare alias. Array JOINs may iterate paths rooted in an already bound variable;
their aliases must be unique. Derived-table sources, nested document sources,
and standalone array iterators fall back, including inside nested queries.
Consequently, COUNT over a DISTINCT subquery requires native or Gateway planning.
Aggregate queries without FROM also fall back. For JOIN queries, partition-key
extraction requires the container-document alias explicitly; iterator bindings
are never interpreted as container partition keys.

Unescaped keyword aliases are rejected by the parser. Quoted SELECT aliases
remain supported, while collection aliases must be bare identifiers. SQL
rewrites use parser-recorded clause spans to distinguish an outer OFFSET clause
from nested windows, aliases, property names, comments, and strings.

Declining local generation does not mean a shape is unsupported by the
production driver. Native and Gateway providers remain available for shapes
the local adapter cannot reproduce. The driver combines backend-produced
partials; it does not evaluate their SQL locally. AVG uses sum/count partials,
MIN/MAX preserve empty-partial metadata, and SELECT-list projections carry
ordered aliases and scalar/aggregate slot mappings. See
`specs/0012-feed-operations-and-dataflow.md` for execution, retained-state, and
continuation behavior.

The in-memory emulator separately synthesizes service-style aggregate/GROUP BY
rewrites and canonical COUNT-over-DISTINCT metadata. Its backend evaluates
partition-local partials, including AVG sum/count state, so tests exercise these
production stages without an account. These test-only rewrites remain separate
from production local planning. Emulator partial paging and limitations are
documented in `specs/0021-in-memory-emulator.md`.

Local equality and `IN` filters are converted to canonical EPK ranges with the
container's partition-key definition. This includes hierarchical partition-key
prefix ranges. Unconstrained queries use the full EPK range; contradictory
filters produce a drained plan before topology or backend I/O for ordinary
feeds. Aggregate and distinct-count queries retain their empty-input result
semantics rather than returning an empty public feed.

Fallback occurs only while selecting a provider. After the local plan is
accepted, topology, pipeline, transport, and service errors retain their
original semantics and do not trigger another provider. Tracing records only
bounded provider and fallback-reason identifiers; it never records query text
or parameter/partition-key values.

---

## Known Limitations / Parity Gaps

These are deliberate (and small) divergences from the Gateway, tracked here so
a future PR can close the gap without re-discovering it from scratch.

| Area                              | Gap                                                                                                                                                                                               | Notes                        |
| --------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------- |
| PK extraction                     | `c["pk"]` and `c.address["city"]` style indexer references are not extracted as PK references; the local plan falls back to cross-partition routing for them. The Gateway recognizes these forms. | F5 in the post-review notes. |
| `LENGTH` builtin                  | The local evaluator counts Unicode scalar values; the Gateway returns UTF-16 code-unit count (matching JS / .NET `string.Length`). Surrogate-pair characters diverge.                             | F35.                         |
| Bitwise ops on `f64`              | `&` `\|` `^` `<<` `>>` use `f64 as i64` saturating cast; the Gateway uses C++/JS int32 truncation. Documented inline in `eval::int_op`.                                                           | F23.                         |
| Parameterized `TOP @n`            | Locally accepted when the parameter is bound; the Gateway rejects parameterized `TOP` with HTTP 400 even when bound. The integration layer must avoid sending such queries to the Gateway.        | F14.                         |
| `LIKE … ESCAPE 'xy'` (multi-char) | Local evaluator returns `Undefined` (row does not match); the Gateway rejects the query. Plan-level shape is unaffected.                                                                          | F15.                         |
| `~` on fractional `Number`        | Local evaluator returns `Undefined`; the Gateway rejects non-integral bitwise input.                                                                                                              | F22.                         |

Grouping-only `ORDER BY` execution is an existing execution gap on the available
emulator: the Gateway rejects its own rewritten `c._rid` projection with SC2102
when `_rid` is not a grouping key. Local and Gateway-only execution fail alike;
plan metadata and rewrites are still compared. No new execution stage is introduced.

## What Is Explicitly Not Implemented

| Component                                    | Reason                                                                   |
| -------------------------------------------- | ------------------------------------------------------------------------ |
| IL compilation pipeline                      | Direct AST interpretation suffices                                       |
| VM runtime / bytecode execution              | Backend-only concern                                                     |
| Index plans / physical plans                 | Backend-only concern                                                     |
| Distributed query coordination               | Gateway's responsibility                                                 |
| KQL / JavaScript query support               | Not needed                                                               |

Composite aggregates and computed/indexed grouping keys fall back to another
planner. Disabled aggregate features remain unadvertised.

## Alternatives considered

This implementation is a port of the Cosmos SQL native engine; an off-the-shelf parser like
[`sqlparser-rs`](https://crates.io/crates/sqlparser) was not adopted because (a) Cosmos SQL
has dialect-specific JSON-path syntax (`c.address.city`, array subscripts, `IN` over arrays)
and operators (`??`, ternary, `EXISTS`/`ARRAY` subqueries) that don't map cleanly onto a
generic SQL parser's AST, (b) the porting strategy validates correctness against the
Gateway via `tests/gateway_query_plan_comparison.rs`
for end-to-end parity, and (c) hand-written parsing keeps the AST under tight control for
the partition-key extraction and plan-generation passes that are the main reason the local
plan generator exists.
