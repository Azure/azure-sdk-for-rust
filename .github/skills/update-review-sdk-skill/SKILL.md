---
name: update-review-sdk-skill
description: Manually refresh the condensed review-sdk checks from authoritative Azure Rust and General SDK guidelines and maintain the paired comparative Vally evaluations.
disable-model-invocation: true
---

# Update SDK review guidance

Run only on explicit `/update-review-sdk-skill` invocation. Never invoke automatically during review, code changes, or a failing evaluation.

## Refresh

1. Read [review-sdk](../review-sdk/SKILL.md), its [checks](../review-sdk/rules.md), [AGENTS.md](../../../AGENTS.md), and the [comparative evaluation](../../../eng/evals/review-sdk/README.md). Preserve scope, evidence threshold, output contract, read-only/security boundaries, generated-code restrictions, and mandatory `review-doc-comments`.
2. Use [sources.json](../../../eng/evals/review-sdk/sources.json) as the **single canonical upstream URL list**, shared by baseline and optimized evaluations. Re-fetch every required source in full; retrieve relevant same-site linked guidance only when needed. If a required URL fails, **stop distillation and report the exact URL**; do not search for substitutes or publish a partial refresh.
3. Extract actual normative rules with their source anchors and exceptions. Rust introduction outranks Rust implementation; Rust outranks General. Do not treat old summaries or examples as authoritative; do not silently resolve contradictory upstream prose by inventing a rule.
4. Map leading labels DO/DO NOT to 🔴 High; YOU SHOULD/YOU SHOULD NOT to 🟡 Medium; YOU MAY to 🟢 Low, normalizing the optional `YOU` prefix. Recheck all leading labels each refresh; report unfamiliar forms rather than guessing. MUST appears within rule prose, not as a leading label: preserve the enclosing rule's conditions and force. Optional guidance stays optional. Keep safety allowances (safe `Debug`, proven-infallible unwraps, domain errors, convenience wrappers, approved dependency exceptions).
5. Deduplicate equivalent checks without strengthening wording; retain concise, one-rule-per-line, actionable checks with verified existing anchors. Keep the token-efficient workflow and loadable topic sections; omit narrative, low-signal style preferences, and unrelated core internals. Retain the README heading baseline from `sdk/core/azure_core/README.md`; use `document-crates` before editing a README, not merely inspecting its headings.
6. Update the condensed skill/checks and, when needed, the AGENTS skill reference and comparative Vally inputs, canonical source list, baseline source-loading contract, expected cases, and graders under `eng/evals/review-sdk`. Both variants must use the same source revision, cases, model/settings, and evidence budget; never weaken graders just to improve scores or turn the baseline fixture into a discoverable skill/agent.

## Verify and report

- Re-fetch and verify every cited fragment against HTML `id`/named anchors and confirm each rule's verb, qualifiers, and applicability against the text; a successful HTTP response alone is insufficient.
- Check all required pages were read completely, Rust/General conflicts, optional allowances, public API documentation routing, crate/service support-file scope, packaging metadata, and output fidelity. Explain deliberately omitted lower-signal guidance and any unresolved contradictions.
- Keep frontmatter free of model/tool configuration; leave review-sdk manually invocable and automatically discoverable, and this updater manual-only with `disable-model-invocation: true`. Verify the installed host supports that field (`copilot help skills`; [host reference](https://code.visualstudio.com/docs/agents/reference/agent-skills-reference#_header-required)); do not replace it with a natural-language-only guard.
- After all edits, run the repository Markdown/spelling checks and structural evaluation validation. Recommend running paired baseline/optimized comparison tests from the evaluation README; report measured token/latency/quality results only if actually run. Never change workflows or compile lock files as an incidental refresh.
- Report source coverage, semantic changes, anchor validation, omitted rules, evaluation changes, checks run, and limitations concisely.
