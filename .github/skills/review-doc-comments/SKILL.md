---
name: review-doc-comments
description: Write and review Rust public API documentation for clarity, accuracy, Microsoft style, useful links and sections, and buildable examples. Use for public API reviews even when doc comments did not change.
---

# Review public API doc comments

Write precise, standalone reference docs for public API users, readable by humans and LLMs. Explain what the API does, when to use it, and what callers must know. No marketing, conversation, keyword stuffing, or unnecessary detail.

Use when writing or revising public API docs, or reviewing changes to public signatures, types, fields, variants, behavior, errors, panics, or feature availability, even if no doc comments changed.

## Workflow

1. Identify the affected public surface, including re-exports and observable behavior changed by private code. Stay in scope.
2. Read each affected API's full docs (`///`, `//!`, doc attributes) plus relevant implementation, tests, and type or module docs.
3. Apply every criterion below. Verify claims against code; never invent guarantees, errors, panics, or safety requirements.
4. Reviews report findings without editing. Fixes preserve meaning with focused edits. Never edit `generated/`; route issues to the TypeSpec spec or generator.
5. Validate links and examples when possible. State what was checked and limitations; never assume code compiles.

## Criteria

### 1. Microsoft style

1. Express ideas simply; cut needless words without losing constraints or qualifications.
2. Use familiar words and direct sentences; explain necessary domain terms.
3. Be approachable: natural, unambiguous contractions; no banter or forced familiarity.
4. Lead with purpose or behavior; surface requirements and caller actions early.
5. Include what's needed to choose and use the API; cut repetition, filler, and cryptic compression.
6. Use sentence case; preserve proper names and exact Rust identifier casing.
7. Punctuate sentences, not headings; keep list punctuation consistent.
8. Use serial commas.
9. One space after sentences and colons, no spaces around em dashes; preserve meaningful Markdown.
10. Prefer active voice and meaningful verbs. Drop openings like "You can" and "There is". Use summaries like "Returns", "Creates", or "Deletes".

Favor accuracy and readability over mechanical compliance.

### 2. Caller focus

- Document observable behavior, inputs, outputs, defaults, units, limits, ownership effects, and usage requirements when relevant.
- Remove internal names, mechanics, and maintainer jargon callers don't need. Docs must make sense without private code.

### 3. No irrelevant background

- Remove internal specs, meeting history, issue discussions, implementation phases, and historical rationale. Move useful maintainer rationale to implementation comments or design docs.
- Keep relevant public protocol, service, compatibility, and deprecation guidance; explain why linked material matters.

### 4. No LLM-like prose

- Remove empty praise ("seamlessly", "powerful", "robust") and lead-ins ("Let's dive in", "Great question", "As mentioned earlier", "It's worth noting that").
- Avoid rhetorical questions, slogans, excess emphasis, repetitive summaries, elaborate headings, and "Not X, not Y, Z." patterns.
- Be standalone; don't rely on chat history, patch descriptions, or unstated antecedents.
- Keep clear prose. Don't report subjective rewrites as bugs or speculate about authorship.

Replace internal, promotional wording with caller-visible behavior, verifying behavior and symbol resolution first:

```text
/// Downloads the blob's contents.
///
/// Create a [`StorageClient`] to access blobs in a storage account.
```

### 5. Link Rust symbols

- Use intra-doc links for linkable public items: `` [`StorageClient`] ``, not plain text or code.
- Qualify or disambiguate as needed. Include `()` in function link text: `` [`StorageClient::new()`] `` or `` [`new()`](StorageClient::new) ``.
- Verify links resolve from the item's scope to public docs.
- Format parameters, variables, and literals as code, not links. No Markdown links in code fences.

### 6. Conventional sections

Start with a concise summary, a blank line, then useful details. Add only applicable sections:

- `# Errors`: meaningful failure conditions and relevant propagated errors, not generic statements.
- `# Panics`: verified direct or propagated panics.
- `# Safety`: caller obligations for `unsafe` APIs; implementor obligations for unsafe traits.
- `# Examples`: self-contained usage when helpful.

Keep errors, panics, and safety distinct. Document other key contract details (cancellation, feature requirements) without boilerplate. Follow surrounding conventions.

### 7. Buildable examples

- Prefer runnable doctests with useful assertions when no external resources are needed.
- Use `rust,no_run` for examples needing Azure services, credentials, networking, or setup; they must still compile. Explain prerequisites without exposing secrets.
- Verify imports, features, signatures, async runtime setup, and error handling. Use hidden `#` lines only for scaffolding.
- Don't present placeholders or pseudocode as buildable Rust, or use `ignore`, `text`, or `compile_fail` to hide broken examples. Reserve `compile_fail` for intentional rejected-code demos.
- Validate each affected package from the repo root, then inspect warnings, rendered headings, and examples:

  ```bash
  cargo test -p <package-name> --doc --all-features
  cargo doc -p <package-name> --no-deps --all-features
  ```

- Test promised feature combinations separately; `--all-features` doesn't verify them. Don't run live Azure operations for doc review.

### 8. Markdown formatting

- Blank lines around headings, lists, and code fences; no extra blank lines or trailing spaces.
- No skipped heading levels. Consistent list markers, indentation, and fence style; sequential ordered-list numbers and language-labeled fences.

## Output

For each finding, give the API and location, unmet criterion, caller impact, and concrete correction. Distinguish incorrect contracts, broken links, and non-compiling examples from lower-priority style issues. Follow the review's severity threshold.

Summarize reviewed scope (including unchanged comments) and validation results or limitations. If nothing is actionable, say so without inventing nits.
