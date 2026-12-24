# SDK review evaluation

This contributor harness compares the distilled `review-sdk` skill with a
link-only baseline using [Microsoft Vally](https://microsoft.github.io/vally/).
Both review [#5486](https://github.com/Azure/azure-sdk-for-rust/pull/5486) at
base `7352475fc80a58845d75a0f2d089eb8e9dd09359` and
head `d637f1ed47ee209c06d1aefffada9f672dfaee7d`.
See the [repository contribution guide](https://github.com/Azure/azure-sdk-for-rust/blob/main/CONTRIBUTING.md).

## Setup and execution

Requires Node.js 22.15+, npm, authenticated `gh`, and a GitHub account with
Copilot model access. Vally's pinned official CLI and SDK install locally; no
global installation or authentication changes are made.

```sh
cd eng/evals/review-sdk
npm ci --ignore-scripts
npm test
node harness.mjs run --model gpt-6.1-sol --trials 3
```

`run` fetches the exact commit comparison and complete changed files through
authenticated `gh api`, never checking out or changing a user branch. It fetches
every page in [sources.json](sources.json), preserves their complete main
content as Markdown, hashes the bodies and PR files, and snapshots both skills.
The six required pages must remain present, with Rust introduction followed by
Rust implementation first in precedence. Additional canonical same-site
guideline pages are allowed; duplicate IDs/URLs and off-site URLs are rejected.
Missing/truncated files or documentation abort preparation. Generated fixtures,
specs, runtime state, and results stay in ignored `.runs/`; nothing is vendored.
Prepare without model calls or a model selection using `npm run fixture`
(equivalently, `node harness.mjs prepare`). Only `run` generates a model-specific
Vally spec. Its model/trial arguments are checked before any network preparation.
Select an explicit model available to your Copilot account; the original plan's
`gpt-5.4` is not assumed to remain available. Automatic routing is rejected so
the two arms cannot silently use different underlying models. To reuse frozen
inputs, pass `--prepared .runs/RUN` to `run`; all input hashes are verified.

Validate a generated spec without model calls:

```sh
npx vally lint --eval-spec .runs/RUN/eval.yaml --grader-plugin ./graders.mjs --strict
```

Vally's separate standalone-skill lint rejects links outside a skill directory.
These repository-bound skills intentionally link sibling skills and repository
files; that portability check does not apply to this evaluation.

### Refresh only the candidate

`--prepared` alone reuses the frozen candidate, baseline, documentation skill,
and material. To test an improved skill against the same material, fork a new
immutable input snapshot:

```sh
node harness.mjs run --prepared .runs/OLD \
  --candidate ../../../.github/skills/review-sdk \
  --directory .runs/NEW --model gpt-5.6-sol-fast --trials 3
```

`--candidate` requires `--prepared`; `--directory` must identify a new directory
(a timestamped directory is chosen when omitted). The original snapshot is
never edited. Only the candidate and shared output-schema snapshot are replaced;
the verified PR/guideline material, baseline, and documentation skill are copied
unchanged. Candidate edits after preparation cannot affect the new snapshot.
Use `prepare` instead of `run` to create the fork without model calls.

For an explicit baseline/protocol correction, add `--refresh-baseline`. This
also snapshots the current eval-only `baseline.txt`, never silently altering
the old baseline. Protocol version 2 corrects source-modal severity and introduces
the shared schema. Legacy snapshots can be verified and forked, but need a new
protocol snapshot before running the new contract. Manifests record protocol
version, parent-manifest hash, candidate/baseline provenance, and every input
hash. Keep pre-correction and corrected results separate; they are not the same
protocol or a direct skill-only longitudinal comparison.

Each pair uses the same model, material, prompt, read-only tools, limits, and
public API documentation skill. Fresh isolated Vally workspaces contain only
the selected arm's `review-sdk` skill. `baseline.txt` is an eval-only template,
not a repository skill; it becomes `SKILL.md` only inside the isolated baseline
trial. The optimized agent cannot read the other arm,
the harness, answer rubric, results, host credentials, or arbitrary host files
through its tools. This is tool-level isolation, not a container security
boundary for hostile runtime code.

The official Vally executor is extended only to restrict its SDK session to
confined read/list operations and native skill activation; shell, writes,
network, delegation, configuration discovery, extensions, and hosted GitHub
tools are unavailable. `eval_fetch_guideline` returns a complete frozen fetched
page, without truncation or summarization. Both arms can use it, but the
baseline must load every full page; this is deterministically verified against
the captured body hashes. Offline replay removes network/cache variability
while still charging the baseline's actual model input tokens for those bodies.
The optimized skill loads its distilled checks and may consult sources for gaps.
The skill's sibling files and common repository/README context remain available.

## Quality and measured comparison

Trial order alternates baseline-first and optimized-first; execution is serial,
with no retries. Order-prefixed stimulus IDs preserve this order through Vally's
lexicographically sorted planner; the comparison verifies actual result order.
Three or more pairs are required before the report marks
an efficiency claim eligible, and eligibility also requires a positive measured
mean token reduction. One pair is useful only as an authentication
or harness smoke test. Runtime/model errors remain failures, never zero-cost
successes. Model calls and rubric grading can consume paid Copilot usage.

Deterministic grading requires both skills, read-only execution, complete
baseline source consumption, valid JSON gates, actionable findings, exact
source-line citations actually read, and complete real token/tool/provider-cost
metrics. Both arms use [review.schema.json](review.schema.json), preserving
`🔴 High`, `🟡 Medium`, and `🟢 Low` exactly. Every normative allegation needs a
canonical guideline URL with an actual, observed rule anchor; its severity must
match the source modal (DO/MUST including prohibitions → High, SHOULD → Medium,
MAY → Low). A demonstrated pure defect may use a null source and impact-based
severity. Optional guidance is not a requirement.

A separate Vally prompt grader assesses factual correctness,
the known generated-code regeneration blocker, severity, fixes, and material
false positives against a PR-specific rubric; every criterion must pass. It
receives verified frozen upstream excerpts as hidden context, plus direct
read-only PR/guideline snapshots rather than only repeated tool histories.
In particular, it preserves the upstream URI-construction definition of client
parameters and the explicit `Option<Vec<T>>` / `Option<HashMap<K,V>>` rule.
A representational mismatch can be valid without proving a service failure;
claims about wire harm or runtime 404 behavior need separate contract/shared-core
evidence. Source ambiguity is not permission to invent a consequence.
The judge has a 512,000-character evidence budget, with ranged reads and up to
80 tool calls; exhausted or missing evidence-usage metadata invalidates a
comparison instead of supporting a successful verdict. Rubric expectations are never
staged in the evaluated workspace. Judge usage is separate from the evaluated
agent trajectory metrics.

Vally saves `results.jsonl` and its normal per-trial traces under the run's
`results/` directory. Beside each result stream, the harness writes
`comparison.json` containing paired
input/output/cache/total tokens, tool calls, duration, provider cost in
`nano-aiu` (not dollars), quality outcomes, and deltas. It rejects missing,
inconsistent, simulated, partial, or cross-model usage and exits unsuccessfully
when either arm fails quality. No word-count estimate substitutes for usage.
Provider cost must be reported for every call; unsupported runtimes fail closed.

Recompute a saved comparison with the original number of pairs:

```sh
node harness.mjs compare --results .runs/RUN/results/TIMESTAMP/results.jsonl --trials 3
```

Inspect individual findings and traces before interpreting savings. A favorable
mean with poor correctness is not a win; three trials are not statistical proof,
and shared provider caches cannot be completely controlled. Results apply only
to this pinned PR and model. Keep raw results private if they contain sensitive
runtime details. Refresh the distilled skill through
[`update-review-sdk-skill`](../../../.github/skills/update-review-sdk-skill/SKILL.md);
maintain source URLs and the PR-specific rubric together when changing inputs.
