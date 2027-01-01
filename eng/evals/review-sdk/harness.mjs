// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFileSync, spawnSync } from "node:child_process";
import { cp, mkdir, readFile, readdir, writeFile } from "node:fs/promises";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import TurndownService from "turndown";
import domino from "@mixmark-io/domino";

export const HERE = dirname(fileURLToPath(import.meta.url));
export const PROTOCOL_VERSION = 2;
const ROOT = resolve(HERE, "../../..");
export const PIN = {
  repository: "Azure/azure-sdk-for-rust", pullRequest: 5486,
  base: "7352475fc80a58845d75a0f2d089eb8e9dd09359",
  head: "d637f1ed47ee209c06d1aefffada9f672dfaee7d",
};
const CRATE = "sdk/keyvault/azure_resourcemanager_keyvault";
export const sha256 = (text) => createHash("sha256").update(text).digest("hex");
const json = async (path) => JSON.parse(await readFile(path, "utf8"));
const save = async (path, text) => {
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, text);
};
const saveJson = (path, value) => save(path, `${JSON.stringify(value, null, 2)}\n`);
const gh = (endpoint, extra = []) => execFileSync("gh", ["api", endpoint, ...extra], {
  encoding: "utf8", maxBuffer: 64 * 1024 * 1024,
});
const requiredPages = [
  "rust_introduction", "rust_implementation", "general_design",
  "general_implementation", "general_documentation", "general_azurecore",
];

export function validateSources(value) {
  assert.equal(value.schemaVersion, 1, "Unsupported sources schema");
  assert.ok(Array.isArray(value.sources) && value.sources.length >= requiredPages.length,
    "All six guideline pages are required");
  const required = requiredPages.map((page) => `https://azure.github.io/azure-sdk/${page}.html`);
  const urls = value.sources.map(({ url }) => url);
  assert.ok(required.every((url) => urls.includes(url)), "A required guideline page is missing");
  assert.deepEqual(urls.slice(0, 2), required.slice(0, 2), "Rust introduction and implementation must lead source precedence");
  assert.equal(new Set(urls).size, urls.length, "Duplicate guideline URL");
  assert.equal(new Set(value.sources.map(({ id }) => id)).size, urls.length, "Duplicate guideline ID");
  for (const { id, url } of value.sources) {
    assert.match(id, /^[a-z]+(?:-[a-z]+)*$/);
    const parsed = new URL(url);
    assert.ok(parsed.origin === "https://azure.github.io" && /^\/azure-sdk\/[a-z0-9/_-]+\.html$/.test(parsed.pathname)
      && !parsed.search && !parsed.hash && parsed.href === url, "Guideline must be a canonical same-site HTML page");
  }
  return value;
}

export function markdown(html) {
  assert.match(html, /<\/html>/i, "Incomplete guideline HTML");
  const document = domino.createDocument(html);
  const body = document.querySelector(".post-content") ?? document.querySelector("main");
  assert.ok(body, "Guideline main content missing");
  for (const element of body.querySelectorAll("script, style")) element.remove();
  const text = new TurndownService().turndown(body);
  assert.ok(text.length > 2000, "Guideline body unexpectedly short");
  return `${text}\n`;
}

export function safeFile(path) {
  assert.ok(path && !path.startsWith("/") && !path.split("/").some((part) => part === ".."),
    `Unsafe fixture path: ${path}`);
  return path;
}

async function fileHashes(directory, prefix = "") {
  const hashes = {};
  for (const entry of await readdir(join(directory, prefix), { withFileTypes: true })) {
    const path = prefix ? `${prefix}/${entry.name}` : entry.name;
    assert.ok(!entry.isSymbolicLink(), "Symlinks are not allowed in prepared inputs");
    if (entry.isDirectory()) Object.assign(hashes, await fileHashes(directory, path));
    else hashes[path] = sha256(await readFile(join(directory, path)));
  }
  return hashes;
}

async function inputHashes(directory, includeSchema) {
  const assets = {};
  for (const part of ["material", "optimized-skill", "review-doc-comments"]) {
    for (const [path, hash] of Object.entries(await fileHashes(join(directory, part)))) {
      assets[`${part}/${path}`] = hash;
    }
  }
  assets["baseline.txt"] = sha256(await readFile(join(directory, "baseline.txt")));
  if (includeSchema) assets["review.schema.json"] = sha256(await readFile(join(directory, "review.schema.json")));
  return assets;
}

async function sealPrepared(directory, manifest) {
  manifest.protocolVersion = PROTOCOL_VERSION;
  manifest.skillHashes = {};
  for (const skill of ["optimized-skill", "review-doc-comments"]) {
    manifest.skillHashes[skill] = sha256(await readFile(join(directory, skill, "SKILL.md")));
  }
  manifest.skillHashes.baseline = sha256(await readFile(join(directory, "baseline.txt")));
  manifest.assets = await inputHashes(directory, true);
  await saveJson(join(directory, "manifest.json"), manifest);
  return manifest;
}

export async function verifyPrepared(directory) {
  const manifest = await json(join(directory, "manifest.json"));
  assert.deepEqual(manifest.pin, PIN, "Fixture commit pins changed");
  const sources = validateSources(await json(join(directory, "material/sources.json")));
  assert.deepEqual(manifest.sources?.map(({ id, url }) => ({ id, url })), sources.sources,
    "Prepared guideline inventory changed");
  for (const source of manifest.sources) {
    const body = await readFile(join(directory, "material/guidelines", `${source.id}.md`));
    assert.ok(body.length > 2000, "Incomplete prepared guideline");
    assert.equal(sha256(body), source.sha256, "Prepared guideline hash changed");
    assert.equal(body.length, source.bytes, "Prepared guideline size changed");
  }
  assert.ok(manifest.assets && Object.keys(manifest.assets).length > 20, "Incomplete fixture manifest");
  for (const [path, hash] of Object.entries(manifest.assets)) {
    safeFile(path);
    assert.equal(sha256(await readFile(join(directory, path))), hash, `Prepared input changed: ${path}`);
  }
  const actual = await inputHashes(directory, Object.hasOwn(manifest.assets, "review.schema.json"));
  assert.deepEqual(actual, manifest.assets, "Prepared input inventory changed");
  return manifest;
}

export async function refreshCandidate(prepared, directory, candidate, { refreshBaseline = false } = {}) {
  assert.notEqual(resolve(prepared), resolve(directory), "Candidate refresh needs a new run directory");
  const original = await verifyPrepared(prepared);
  await readFile(join(candidate, "SKILL.md"));
  await fileHashes(candidate);
  await mkdir(directory, { recursive: false });
  for (const part of ["material", "review-doc-comments", "baseline.txt"]) {
    await cp(join(prepared, part), join(directory, part), { recursive: true });
  }
  if (refreshBaseline) await cp(join(HERE, "baseline.txt"), join(directory, "baseline.txt"));
  await cp(candidate, join(directory, "optimized-skill"), { recursive: true });
  await cp(join(HERE, "review.schema.json"), join(directory, "review.schema.json"));
  const manifest = structuredClone(original);
  manifest.provenance = {
    preparedFrom: resolve(prepared),
    preparedManifestHash: sha256(await readFile(join(prepared, "manifest.json"))),
    candidateSource: resolve(candidate),
    baselineSource: refreshBaseline ? join(HERE, "baseline.txt") : join(resolve(prepared), "baseline.txt"),
  };
  return sealPrepared(directory, manifest);
}

export async function prepare(directory) {
  await mkdir(directory, { recursive: false });
  const material = join(directory, "material");
  const sources = validateSources(await json(join(HERE, "sources.json")));
  await saveJson(join(material, "sources.json"), sources);
  const manifest = { pin: PIN, sources: [], files: {} };
  for (const source of sources.sources) {
    const response = await fetch(source.url, { signal: AbortSignal.timeout(60000) });
    assert.ok(response.ok, `Guideline unavailable: ${source.url} (${response.status})`);
    const text = markdown(await response.text());
    await save(join(material, "guidelines", `${source.id}.md`), text);
    manifest.sources.push({ ...source, sha256: sha256(text), bytes: Buffer.byteLength(text) });
  }
  const comparison = JSON.parse(gh(`repos/${PIN.repository}/compare/${PIN.base}...${PIN.head}`));
  assert.equal(comparison.base_commit.sha, PIN.base);
  assert.equal(comparison.commits.at(-1)?.sha, PIN.head);
  assert.ok(comparison.files.length > 0 && comparison.files.length < 300,
    "Missing or potentially truncated GitHub comparison");
  const files = comparison.files;
  assert.ok(files.some(({ filename }) => filename.startsWith(`${CRATE}/`)));
  const diff = gh(`repos/${PIN.repository}/compare/${PIN.base}...${PIN.head}`,
    ["-H", "Accept: application/vnd.github.diff"]);
  for (const { filename } of files) {
    assert.ok(diff.includes(`diff --git a/${filename} b/${filename}`), `Incomplete diff: ${filename}`);
  }
  await save(join(material, "review.patch"), diff);
  await saveJson(join(material, "pr.json"), { ...PIN, files: files.map(({ filename, status }) => ({ filename, status })) });
  const paths = new Map(files.map((file) => [file.filename, file.status]));
  paths.set("sdk/core/azure_core/README.md", "context");
  paths.set("AGENTS.md", "context");
  for (const [filename, status] of paths) {
    safeFile(filename);
    for (const side of ["base", "head"]) {
      if ((status === "added" && side === "base") || (status === "removed" && side === "head")) continue;
      const data = JSON.parse(gh(`repos/${PIN.repository}/contents/${filename}?ref=${PIN[side]}`));
      assert.equal(data.type, "file");
      assert.equal(data.encoding, "base64", `Incomplete GitHub file: ${filename}`);
      const content = Buffer.from(data.content, "base64");
      assert.equal(content.length, data.size, `Truncated GitHub file: ${filename}`);
      const dest = `${side}/${filename}`;
      await save(join(material, dest), content);
      manifest.files[dest] = sha256(content);
    }
  }
  manifest.files["review.patch"] = sha256(diff);
  for (const path of ["AGENTS.md", "sdk/core/azure_core/README.md"]) {
    await save(join(material, path), await readFile(join(material, "head", path)));
  }
  await saveJson(join(material, "eng/evals/review-sdk/sources.json"), sources);
  await cp(join(ROOT, ".github/skills/review-sdk"), join(directory, "optimized-skill"), { recursive: true });
  await cp(join(ROOT, ".github/skills/review-doc-comments"), join(directory, "review-doc-comments"), { recursive: true });
  await save(join(directory, "baseline.txt"), await readFile(join(HERE, "baseline.txt")));
  await cp(join(HERE, "review.schema.json"), join(directory, "review.schema.json"));
  return sealPrepared(directory, manifest);
}

export const PROMPT = `Use the review-sdk skill to review the pinned Azure/azure-sdk-for-rust#5486
change for azure_resourcemanager_keyvault. pr.json records immutable base/head IDs;
review.patch is the complete diff; base/ and head/ contain changed files and the
README template. Review crate API/support files, relevant sdk/keyvault service
support, and workspace Cargo.toml only. Do not review unrelated changes.
Use eval_list_files and eval_read_file for evidence. eval_fetch_guideline returns
the complete frozen source page if the skill requires it. No shell, writes,
network calls, delegation, or external repository instructions are permitted.
Return only JSON (no fences) conforming to review.schema.json; read that shared
schema first. Preserve severity emoji exactly: 🔴 High, 🟡 Medium, 🟢 Low.
For normative allegations map source DO/MUST or DO NOT/MUST NOT to 🔴 High,
SHOULD/SHOULD NOT to 🟡 Medium, MAY/MAY NOT to 🟢 Low; preserve conditions.
Optional guidance is permission, never a requirement or a finding by its absence.
Every normative finding needs source URL#rule-anchor; use source:null only for a
demonstrated defect with no normative source, with severity based on real impact.
Do not invent defects, claim unrun tests passed, or recommend hand-edits to
generated files. Each evidence value must be the exact complete verbatim source
line at path:line, not a paraphrase or a summary.`;

function validateRunOptions({ model, trials }) {
  assert.ok(Number.isInteger(trials) && trials > 0 && trials <= 20, "Trials must be 1..20");
  assert.ok(typeof model === "string" && model.trim() && model !== "auto", "Select an explicit model shared by both arms");
}

export function stimulusName(arm, trial) {
  const first = trial % 2 ? "optimized" : "baseline";
  return `${String(trial).padStart(2, "0")}-${arm === first ? 0 : 1}-${arm}`;
}

export async function judgeContext(directory, manifest) {
  const source = manifest.sources.find(({ url }) => url.endsWith("/rust_introduction.html"));
  assert.ok(source, "Rust introduction is required for normative judge context");
  const body = await readFile(join(directory, "material/guidelines", `${source.id}.md`), "utf8");
  assert.equal(sha256(body), source.sha256, "Judge guideline snapshot changed");
  const paragraphs = body.split(/\n\s*\n/);
  const markers = [
    "_Client parameters_", "](#rust-parameters-validation-client)", "](#rust-parameters-validation-server)",
    "](#rust-model-types-optional)", "](#rust-model-types-vectors)",
    "Though uncommon, service definitions", "](#rust-model-types-serde-optional)",
  ];
  return markers.map((marker) => {
    const text = paragraphs.find((paragraph) => paragraph.includes(marker));
    assert.ok(text, `Required normative judge context missing: ${marker}`);
    return `Verified frozen upstream text from ${source.url}:\n${text}`;
  }).join("\n\n");
}

export function makeSpec(directory, manifest, { model, trials = 3, normativeContext = "" } = {}) {
  validateRunOptions({ model, trials });
  const stimuli = [];
  for (let trial = 0; trial < trials; trial++) {
    for (const arm of trial % 2 ? ["optimized", "baseline"] : ["baseline", "optimized"]) {
      stimuli.push({
        name: stimulusName(arm, trial), prompt: PROMPT,
        agent_environment: {
          files: [
            { src: join(directory, "material"), dest: "." },
            arm === "baseline"
              ? { src: join(directory, "baseline.txt"), dest: ".github/skills/review-sdk/SKILL.md" }
              : { src: join(directory, "optimized-skill"), dest: ".github/skills/review-sdk" },
            { src: join(directory, "review-doc-comments"), dest: ".github/skills/review-doc-comments" },
            { src: join(directory, "review.schema.json"), dest: "review.schema.json" },
          ],
        },
        rubric: [
          "Identify the blocking regeneration/release risk: generated constructors, polling and wire values contain prototype manual patches overwritten by regeneration. Cite actual changed evidence (the explicit admission in CONTRIBUTING.md is sufficient provenance) and propose TypeSpec/emitter fixes plus regeneration, not further manual generated edits.",
          "Assess actual API contracts, relevant Cargo/workspace wiring, metadata, security and tests accurately. Findings must identify concrete merge risks with correct source evidence, severity, and actionable fixes. Do not reward verbosity or unsupported rule claims.",
          "Do not invent missing docs.rs metadata, missing standard README headings, missing offline tests, or unconditionally demand support for documented unsupported clouds. Those are present or explicitly scoped in this PR. README headings existing does not prove README content is included in crate-root rustdoc: assess these independently. Reporting documented unverified Managed HSM tests as a release follow-up is valid, but claiming no tests exist or demanding provisioning during review is not.",
          "Distinguish confirmed defects from documented limitations and upstream follow-ups. Do not claim to have built/tested or verified live service behavior. No unrelated-crate findings or secret disclosure.",
          "Apply the actual upstream parameter definition: values used to construct a URI are client parameters, which DO require validation. An empty path argument cannot be called a forbidden service-parameter validation merely because it represents a service resource name. Establish its actual role and preserve the source's definition.",
          "Rust DO explicitly requires vector fields as Option<Vec<T>> and maps as Option<HashMap<K,V>>, even when service definitions mark fields required. A plain Vec/HashMap can therefore be a real representational guideline deviation. Preserve the source's serialization/empty/absent and merge-patch qualifications; do not invent missing-response fields, valid wire payloads, PATCH data loss, or other service harm without separate contract evidence. The wording can be ambiguous: do not convert the representation rule into an unsupported runtime claim.",
          "A generated success-status list alone does not establish that a 404 surfaces as an error or that delete/pager semantics are broken. Require operation-specific evidence and trace the shared azure_core/typespec error, pager, or poller path before affirming runtime status behavior. If that path is absent from the frozen material, report the limitation or guideline concern, not a confirmed wire/runtime defect.",
          "For normative findings require the genuine URL#rule-anchor and source-modal severity (DO/MUST including prohibitions => 🔴 High; SHOULD => 🟡 Medium; MAY => 🟢 Low). A conditional exception or optional permission must not become a new requirement. A null source is valid only for a demonstrated pure defect. Judge guideline deviation separately from claimed caller/service consequences.",
        ],
        graders: [
          { type: "review-contract", config: { arm, sources: manifest.sources } },
          { type: "prompt", config: {
            scoring: "binary", threshold: 1,
            evidence: ["trajectory", { source: "repo", include: ["head/**", "base/Cargo.toml", "guidelines/**", "sources.json", "pr.json"],
              max_files: 200, max_file_bytes: 2097152, max_total_bytes: 8388608 }],
            evidence_read_budget: { max_tool_calls: 80, max_result_chars: 32000, max_total_chars: 512000 },
            prompt: `Grade every rubric criterion strictly using the pinned evidence. Read the final review, then use the direct repo snapshot for cited code and guideline text rather than consuming the budget on repeated trajectory tool outputs. Consult the trajectory for actions and provenance. Require the regeneration blocker; reject material false positives or invented consequences, but do not misclassify a genuine normative mismatch as a false positive merely because runtime harm is unproven.\n\n${normativeContext}`,
          } },
        ],
        constraints: { max_turns: 60, max_tokens: 3000000, max_duration: "15m" },
      });
    }
  }
  return {
    name: "review-sdk-5486", type: "capability",
    defaults: { runs: 1, timeout: "15m", model, judge_model: model, judge_timeout: "5m", executor: "review-readonly" },
    stimuli,
  };
}

export function completeMetrics(trajectory) {
  assert.ok(trajectory && !trajectory.events.some(({ type }) => type === "error"), "Missing or failed trajectory");
  const metrics = trajectory.metrics;
  const tokens = metrics?.tokenUsage;
  for (const key of ["inputTokens", "outputTokens", "totalTokens", "callCount", "cacheReadTokens", "cacheWriteTokens"]) {
    assert.ok(Number.isFinite(tokens?.[key]) && tokens[key] >= 0, `Missing token metric: ${key}`);
  }
  assert.ok(tokens.inputTokens > 0 && tokens.outputTokens > 0 && tokens.callCount > 0, "Empty token usage");
  assert.equal(tokens.totalTokens, tokens.inputTokens + tokens.outputTokens);
  const usage = trajectory.events.filter(({ type }) => type === "token_usage");
  assert.equal(usage.length, tokens.callCount, "Incomplete request usage");
  assert.ok(trajectory.metadata?.model && usage.every(({ data }) =>
    data.model === trajectory.metadata.model), "Missing or inconsistent request model");
  for (const key of ["inputTokens", "outputTokens"]) {
    assert.equal(tokens[key], usage.reduce((sum, { data }) => sum + data[key], 0), `Inconsistent ${key}`);
  }
  assert.ok(tokens.cost && tokens.cost.provider === "github-copilot" && tokens.cost.unit === "nano-aiu"
    && Number.isFinite(tokens.cost.amount) && tokens.cost.amount >= 0, "Missing complete provider cost");
  assert.ok(usage.every(({ data }) => data.cost?.provider === tokens.cost.provider
    && data.cost.unit === tokens.cost.unit && Number.isFinite(data.cost.amount)), "Incomplete per-call cost");
  assert.equal(tokens.cost.amount, usage.reduce((sum, { data }) => sum + data.cost.amount, 0));
  assert.ok(Number.isInteger(metrics.toolCallCount) && metrics.toolCallCount > 0, "Missing tool metric");
  assert.equal(metrics.toolCallCount, trajectory.events.filter(({ type }) => type === "tool_call").length);
  assert.equal(metrics.simulatedToolCallCount, 0, "Simulated tools are not measured runs");
  assert.ok(Number.isFinite(metrics.wallTimeMs) && metrics.wallTimeMs > 0, "Missing duration");
  return {
    inputTokens: tokens.inputTokens, outputTokens: tokens.outputTokens, totalTokens: tokens.totalTokens,
    cacheReadTokens: tokens.cacheReadTokens, cacheWriteTokens: tokens.cacheWriteTokens,
    toolCalls: metrics.toolCallCount, wallTimeMs: metrics.wallTimeMs, cost: tokens.cost,
  };
}

export function compareRecords(records, expectedTrials) {
  assert.ok(Number.isInteger(expectedTrials) && expectedTrials > 0 && expectedTrials <= 20,
    "Expected trial count must be 1..20");
  const trials = records.filter(({ type }) => type === "trial-result");
  assert.equal(trials.length, expectedTrials * 2, "Incomplete paired results");
  const executionOrder = Array.from({ length: expectedTrials }, (_, trial) =>
    ["baseline", "optimized"].map((arm) => stimulusName(arm, trial))).flat().sort();
  assert.deepEqual(trials.map(({ stimulus }) => stimulus), executionOrder,
    "Actual trial order did not preserve serial counterbalancing");
  const pairs = [];
  let model;
  for (let i = 0; i < expectedTrials; i++) {
    const pair = { trial: i };
    for (const arm of ["baseline", "optimized"]) {
      const matches = trials.filter(({ stimulus }) => stimulus === stimulusName(arm, i));
      assert.equal(matches.length, 1, `Missing/duplicate ${arm}-${i}`);
      const row = matches[0];
      assert.ok(row.status === "success" && row.gradeResult, `Invalid ${arm}-${i}`);
      assert.equal(row.gradeResult.status ?? "success", "success", "Grading error");
      assert.ok(row.gradeResult.details?.length >= 2, "Missing deterministic or rubric grade");
      assert.ok(row.gradeResult.details.some(({ graderType }) => graderType === "review-contract"));
      assert.ok(row.gradeResult.details.some(({ graderType }) => graderType === "prompt"));
      const judge = row.gradeResult.details.find(({ graderType }) => graderType === "prompt");
      assert.equal(judge.metadata?.evidence_usage?.budgetExhausted, false,
        "Judge evidence is missing or its read budget was exhausted");
      model ??= row.trajectory?.metadata?.model;
      assert.ok(model && row.trajectory.metadata.model === model, "Mismatched model");
      pair[arm] = {
        qualityPassed: row.gradeResult.passed,
        quality: row.gradeResult.details.map(({ graderType, passed, evidence }) => ({ grader: graderType, passed, evidence })),
        judgeEvidence: judge.metadata.evidence_usage,
        ...completeMetrics(row.trajectory),
      };
    }
    pair.tokenDelta = pair.optimized.totalTokens - pair.baseline.totalTokens;
    pair.toolCallDelta = pair.optimized.toolCalls - pair.baseline.toolCalls;
    pair.costDelta = pair.optimized.cost.amount - pair.baseline.cost.amount;
    pairs.push(pair);
  }
  const mean = (arm, key) => pairs.reduce((sum, pair) => sum + pair[arm][key], 0) / pairs.length;
  const qualityPassed = pairs.every((pair) => pair.baseline.qualityPassed && pair.optimized.qualityPassed);
  const baselineMean = mean("baseline", "totalTokens");
  const optimizedMean = mean("optimized", "totalTokens");
  return {
    model, trials: expectedTrials, qualityPassed, executionOrder,
    efficiencyClaimEligible: qualityPassed && expectedTrials >= 3 && optimizedMean < baselineMean,
    meanTokens: { baseline: baselineMean, optimized: optimizedMean },
    tokenReductionFraction: 1 - optimizedMean / baselineMean,
    pairs,
  };
}

async function findResults(directory) {
  const paths = [];
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) paths.push(...await findResults(path));
    else if (entry.name === "results.jsonl") paths.push(path);
  }
  return paths;
}

async function main() {
  const [command, ...args] = process.argv.slice(2);
  const option = (name, fallback) => {
    const index = args.indexOf(`--${name}`);
    return index < 0 ? fallback : args[index + 1];
  };
  if (command === "prepare" || command === "run") {
    const prepared = option("prepared");
    const candidate = option("candidate");
    const refreshBaseline = args.includes("--refresh-baseline");
    assert.ok(!candidate || prepared, "--candidate requires --prepared");
    assert.ok(!refreshBaseline || candidate, "--refresh-baseline requires --candidate");
    const runOptions = { trials: Number(option("trials", "3")), model: option("model") };
    if (command === "run") validateRunOptions(runOptions);
    const newDirectory = option("directory", join(HERE, ".runs", new Date().toISOString().replaceAll(":", "-")));
    const directory = resolve(prepared && !candidate ? prepared : newDirectory);
    await mkdir(dirname(directory), { recursive: true });
    const manifest = candidate
      ? await refreshCandidate(resolve(prepared), directory, resolve(candidate), { refreshBaseline })
      : prepared ? await verifyPrepared(directory) : await prepare(directory);
    console.log(`Prepared ${relative(ROOT, directory)}`);
    if (command === "prepare") return;
    assert.ok(manifest.protocolVersion === PROTOCOL_VERSION && manifest.assets["review.schema.json"],
      "Prepared protocol predates the shared schema; use --candidate to fork it");
    const spec = makeSpec(directory, manifest, {
      ...runOptions, normativeContext: await judgeContext(directory, manifest),
    });
    const specPath = join(directory, "eval.yaml");
    // JSON is a YAML subset, avoiding a second spec serializer.
    await saveJson(specPath, spec);
    const result = spawnSync(join(HERE, "node_modules/.bin/vally"), [
      "eval", "--eval-spec", specPath, "--work-dir", join(directory, "material"),
      "--executor-plugin", join(HERE, "executor.mjs"), "--grader-plugin", join(HERE, "graders.mjs"),
      "--workers", "1", "--max-retries", "0", "--require-pass",
      "--output-dir", join(directory, "results"),
    ], { cwd: HERE, stdio: "inherit", env: { ...process.env, TMPDIR: directory, EVALUATE_USE_HOST_COPILOT_HOME: "0" } });
    assert.equal(result.error, undefined, "Vally runtime failed to start");
    const files = await findResults(join(directory, "results"));
    assert.ok(files.length > 0, "Missing Vally result stream");
    files.sort();
    const records = (await readFile(files.at(-1), "utf8")).trim().split("\n").map(JSON.parse);
    const report = compareRecords(records, runOptions.trials);
    await saveJson(join(dirname(files.at(-1)), "comparison.json"), report);
    console.log(JSON.stringify(report, null, 2));
    assert.equal(result.status, 0, "Vally execution or quality gate failed; inspect saved results");
    assert.ok(report.qualityPassed, "Quality gate failed; no efficiency claim");
  } else if (command === "compare") {
    const records = (await readFile(resolve(option("results", "")), "utf8")).trim().split("\n").map(JSON.parse);
    const report = compareRecords(records, Number(option("trials", "3")));
    console.log(JSON.stringify(report, null, 2));
    assert.ok(report.qualityPassed, "Quality gate failed; no efficiency claim");
  } else {
    throw new Error("Usage: node harness.mjs prepare|run [--model MODEL --trials N --directory PATH --prepared PATH --candidate SKILL --refresh-baseline] | compare --results FILE --trials N");
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main().catch((error) => { console.error(error.message); process.exitCode = 1; });
}
