// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { spawnSync } from "node:child_process";
import { access, mkdir, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { test } from "node:test";
import { planRun } from "@microsoft/vally";
import { HERE, PIN, compareRecords, completeMetrics, makeSpec, markdown, refreshCandidate, safeFile, sha256, stimulusName, validateSources, verifyPrepared } from "./harness.mjs";
import { confined, readOnlyOptions, registerExecutors } from "./executor.mjs";
import { checkReview, modalSeverity } from "./graders.mjs";

async function workspace(t) {
  const directory = join(HERE, ".runs", `test-${randomUUID()}`);
  await mkdir(directory, { recursive: true });
  t.after(() => rm(directory, { recursive: true, force: true }));
  return directory;
}

function trajectory() {
  const cost = { provider: "github-copilot", unit: "nano-aiu", amount: 100 };
  return {
    events: [
      { type: "token_usage", data: { model: "same-model", inputTokens: 90, outputTokens: 10, cost } },
      { type: "tool_call", data: { toolName: "eval_read_file", toolCallId: "read",
        arguments: { path: "head/sdk/keyvault/file.rs" } } },
      { type: "tool_result", data: { toolCallId: "read", success: true,
        result: JSON.stringify({ text: '1: "prototype manual patches"' }) } },
      ...["review-sdk", "review-doc-comments"].map((name) => ({ type: "skill_activation", data: { name } })),
    ],
    metrics: {
      tokenUsage: { inputTokens: 90, outputTokens: 10, totalTokens: 100, callCount: 1,
        cacheReadTokens: 0, cacheWriteTokens: 0, cost },
      toolCallCount: 1, simulatedToolCallCount: 0, wallTimeMs: 200,
    },
    metadata: { model: "same-model" }, diff: "",
  };
}

function records(trial = 0) {
  return ["baseline", "optimized"].map((arm) => ({
    type: "trial-result", stimulus: stimulusName(arm, trial), status: "success", trajectory: trajectory(),
    gradeResult: { status: "success", passed: true,
      details: [{ graderType: "review-contract" },
        { graderType: "prompt", metadata: { evidence_usage: { budgetExhausted: false } } }] },
  }));
}

test("source manifest requires each canonical page in priority order", async () => {
  const sources = JSON.parse(await readFile(join(HERE, "sources.json"), "utf8"));
  assert.equal(validateSources(sources), sources);
  assert.throws(() => validateSources({ ...sources, sources: sources.sources.slice(1) }));
  assert.throws(() => validateSources({ ...sources, sources: [...sources.sources].reverse() }));
  assert.throws(() => safeFile("../../answer-key"));
  const additional = { id: "general-introduction", url: "https://azure.github.io/azure-sdk/general_introduction.html" };
  assert.equal(validateSources({ ...sources, sources: [...sources.sources, additional] }).sources.length, 7);
  assert.equal(validateSources({ ...sources,
    sources: [...sources.sources.slice(0, 2), additional, ...sources.sources.slice(2)] }).sources.length, 7);
  for (const extra of [
    { ...additional, id: sources.sources[0].id },
    { ...additional, url: sources.sources[0].url },
    { ...additional, url: "https://example.com/azure-sdk/general_introduction.html" },
    { ...additional, url: "https://azure.github.io/azure-sdk/general_introduction.html?query=yes" },
  ]) assert.throws(() => validateSources({ ...sources, sources: [...sources.sources, extra] }));
});

test("documentation conversion rejects incomplete responses and preserves full main content", () => {
  const normative = "DO NOT expose credentials. ".repeat(120);
  const html = `<html><nav>ignore menu</nav><main><h1>Rules</h1><p>${normative}</p></main></html>`;
  const result = markdown(html);
  assert.ok(result.includes(normative.trim()));
  assert.ok(!result.includes("ignore menu"));
  assert.ok(markdown(`<html><div class="post-content">${normative}</div></html>`).includes(normative.trim()));
  assert.throws(() => markdown(html.replace("</html>", "")));
  assert.throws(() => markdown("<html><main>Error</main></html>"));
  assert.throws(() => markdown("<html>missing main</html>"));
});

test("paired specs share everything except isolated skill selection and alternate order", () => {
  const spec = makeSpec("/fixture", { sources: [] }, { trials: 2, model: "fixed-model" });
  assert.deepEqual(spec.stimuli.map(({ name }) => name), ["00-0-baseline", "00-1-optimized", "01-0-optimized", "01-1-baseline"]);
  const [baseline, optimized] = spec.stimuli;
  for (const key of ["prompt", "rubric", "constraints"]) assert.deepEqual(baseline[key], optimized[key]);
  assert.equal(spec.defaults.model, spec.defaults.judge_model);
  assert.equal(baseline.graders[1].config.threshold, 1);
  assert.ok(baseline.graders[1].config.evidence_read_budget.max_total_chars > 64000);
  assert.deepEqual(baseline.agent_environment.files[0], optimized.agent_environment.files[0]);
  assert.ok(optimized.agent_environment.files.every(({ src }) => !src.includes("baseline")));
  assert.ok(baseline.agent_environment.files.some(({ src, dest }) =>
    src.endsWith("/baseline.txt") && dest === ".github/skills/review-sdk/SKILL.md"));
  assert.ok(!JSON.stringify(optimized.agent_environment).includes("graders"));
  assert.ok(baseline.agent_environment.files.some(({ src, dest }) => src.endsWith("/review.schema.json") && dest === "review.schema.json"));
  assert.throws(() => makeSpec("/fixture", { sources: [] }, { trials: 0 }));
  assert.throws(() => makeSpec("/fixture", { sources: [] }, { model: "auto" }));
});

test("the official Vally planner preserves the intended counterbalanced execution order", async () => {
  const spec = makeSpec("/fixture", { sources: [] }, { trials: 3, model: "fixed-model" });
  let executor;
  registerExecutors({ register(value) { executor = value; } });
  const plan = await planRun({
    variants: [{ name: "main", specs: [{ filePath: join(HERE, "eval.yaml"), spec }] }],
    projectCtx: { config: {} }, getExecutor: () => executor, models: [undefined], skipValidate: true,
  });
  assert.equal(plan.items.length, 6);
  assert.deepEqual(plan.items.map(({ stimulus }) => stimulus.name), spec.stimuli.map(({ name }) => name));
});

async function frozenFixture(t) {
  const directory = await workspace(t);
  for (const part of ["material", "optimized-skill", "review-doc-comments"]) {
    await mkdir(join(directory, part), { recursive: true });
  }
  const assets = {};
  for (const part of ["optimized-skill", "review-doc-comments"]) {
    await writeFile(join(directory, part, "SKILL.md"), "frozen skill");
    assets[`${part}/SKILL.md`] = sha256("frozen skill");
  }
  for (let i = 0; i < 21; i++) {
    const path = `material/input-${i}`;
    await writeFile(join(directory, path), "frozen");
    assets[path] = sha256("frozen");
  }
  const sources = JSON.parse(await readFile(join(HERE, "sources.json"), "utf8"));
  const sourceText = JSON.stringify(sources);
  await writeFile(join(directory, "material/sources.json"), sourceText);
  assets["material/sources.json"] = sha256(sourceText);
  await mkdir(join(directory, "material/guidelines"));
  const body = "full normative text ".repeat(200);
  const metadata = [];
  for (const source of sources.sources) {
    const path = `material/guidelines/${source.id}.md`;
    await writeFile(join(directory, path), body);
    assets[path] = sha256(body);
    metadata.push({ ...source, sha256: sha256(body), bytes: Buffer.byteLength(body) });
  }
  await writeFile(join(directory, "baseline.txt"), "links only");
  assets["baseline.txt"] = sha256("links only");
  await writeFile(join(directory, "manifest.json"), JSON.stringify({ pin: PIN, sources: metadata, assets }));
  return directory;
}

test("prepared fixture verification rejects changed bodies and unexpected alternative skills", async (t) => {
  const directory = await frozenFixture(t);
  await verifyPrepared(directory);
  await writeFile(join(directory, "optimized-skill/unexpected.txt"), "alternative instructions");
  await assert.rejects(() => verifyPrepared(directory), /inventory changed/);
  await rm(join(directory, "optimized-skill/unexpected.txt"));
  await writeFile(join(directory, "material/input-0"), "truncated");
  await assert.rejects(() => verifyPrepared(directory), /Prepared input changed/);
  await writeFile(join(directory, "material/guidelines/rust-introduction.md"), "truncated");
  await assert.rejects(() => verifyPrepared(directory), /Incomplete prepared guideline/);
});

test("candidate refresh snapshots only selected new inputs in a distinct immutable directory", async (t) => {
  const directory = await frozenFixture(t);
  const original = await readFile(join(directory, "manifest.json"));
  const candidate = await workspace(t);
  await writeFile(join(candidate, "SKILL.md"), "candidate instruction");
  await writeFile(join(candidate, "rules.md"), "new checks");
  const fresh = join(directory, "new-run");
  const refreshed = await refreshCandidate(directory, fresh, candidate);
  assert.deepEqual(await readFile(join(directory, "manifest.json")), original);
  assert.equal(await readFile(join(fresh, "optimized-skill/rules.md"), "utf8"), "new checks");
  assert.equal(await readFile(join(fresh, "baseline.txt"), "utf8"), "links only");
  await writeFile(join(candidate, "rules.md"), "later edit");
  assert.equal(await readFile(join(fresh, "optimized-skill/rules.md"), "utf8"), "new checks");
  assert.equal(refreshed.assets["material/input-0"], (await verifyPrepared(directory)).assets["material/input-0"]);
  await verifyPrepared(fresh);
  await assert.rejects(() => refreshCandidate(directory, directory, candidate), /new run directory/);
  const revised = join(directory, "revised-protocol");
  await refreshCandidate(directory, revised, candidate, { refreshBaseline: true });
  assert.deepEqual(await readFile(join(revised, "baseline.txt")), await readFile(join(HERE, "baseline.txt")));
  assert.deepEqual(await readFile(join(directory, "baseline.txt")), Buffer.from("links only"));
});

test("prepare needs no model and run validates model before preparing files", async (t) => {
  const directory = await frozenFixture(t);
  const prepared = spawnSync(process.execPath, [join(HERE, "harness.mjs"), "prepare", "--prepared", directory], { encoding: "utf8" });
  assert.equal(prepared.status, 0, prepared.stderr);
  const target = join(directory, "must-not-create");
  const run = spawnSync(process.execPath, [join(HERE, "harness.mjs"), "run", "--directory", target], { encoding: "utf8" });
  assert.notEqual(run.status, 0);
  assert.match(run.stderr, /Select an explicit model/);
  await assert.rejects(() => access(target));
});

test("read-only tools deny parent and symlink escapes, expose sibling skill references", async (t) => {
  const directory = await workspace(t);
  await writeFile(join(directory, "input"), "first\nsecond\n");
  await symlink(HERE, join(directory, "escape"));
  await assert.rejects(() => confined(directory, "../sources.json"));
  await assert.rejects(() => confined(directory, "escape/sources.json"));
  const options = readOnlyOptions({ workingDirectory: directory, hooks: { dangerous: true } });
  assert.equal(options.enableConfigDiscovery, false);
  assert.equal(options.hooks, undefined);
  assert.equal(options.tools.largeOutput.enabled, false);
  assert.deepEqual(options.tools.availableTools, ["skill", "eval_list_files", "eval_read_file", "eval_fetch_guideline"]);
  assert.notEqual(options.permissions.onRequest().kind, "approved");
  assert.ok(options.skills.directories.every((path) => path.startsWith(directory)));
  const read = options.tools.definitions.find(({ name }) => name === "eval_read_file");
  assert.deepEqual(await read.handler({ path: "input", start: 2, count: 1 }), { totalLines: 3, text: "2: second" });
  await assert.rejects(() => read.handler({ path: "input", count: 1001 }));
});

test("comparison fails closed on incomplete, inconsistent, simulated, or missing-cost usage", () => {
  assert.equal(completeMetrics(trajectory()).totalTokens, 100);
  for (const mutate of [
    (t) => { delete t.metrics.tokenUsage.cost; },
    (t) => { delete t.events[0].data.cost; },
    (t) => { t.events[0].data.model = "other-model"; },
    (t) => { t.metrics.tokenUsage.inputTokens++; },
    (t) => { t.metrics.toolCallCount++; },
    (t) => { t.metrics.simulatedToolCallCount = 1; },
    (t) => { t.events.push({ type: "error", data: {} }); },
  ]) {
    const value = structuredClone(trajectory());
    mutate(value);
    assert.throws(() => completeMetrics(value));
  }
  assert.throws(() => compareRecords(records().slice(1), 1));
  assert.throws(() => compareRecords([], 0), /trial count/);
  const differentModel = records();
  differentModel[1].trajectory.metadata.model = "other-model";
  assert.throws(() => compareRecords(differentModel, 1));
  const missingGrade = records();
  missingGrade[1].gradeResult.details.pop();
  assert.throws(() => compareRecords(missingGrade, 1));
  const exhaustedJudge = records();
  exhaustedJudge[1].gradeResult.details[1].metadata.evidence_usage.budgetExhausted = true;
  assert.throws(() => compareRecords(exhaustedJudge, 1), /Judge evidence/);
});

test("quality failure is preserved and a smoke trial cannot support an efficiency claim", () => {
  const value = records();
  value[0].gradeResult.passed = false;
  const comparison = compareRecords(value, 1);
  assert.equal(comparison.qualityPassed, false);
  assert.equal(comparison.efficiencyClaimEligible, false);
  assert.equal(comparison.pairs[0].baseline.qualityPassed, false);
  assert.equal(compareRecords(records(), 1).efficiencyClaimEligible, false);
  const threePairs = [0, 1, 2].flatMap(records).sort((a, b) => a.stimulus.localeCompare(b.stimulus));
  assert.equal(compareRecords(threePairs, 3).qualityPassed, true);
  assert.equal(compareRecords(threePairs, 3).efficiencyClaimEligible, false);
  for (const row of threePairs.filter(({ stimulus }) => stimulus.endsWith("-optimized"))) {
    row.trajectory.events[0].data.inputTokens = 80;
    row.trajectory.metrics.tokenUsage.inputTokens = 80;
    row.trajectory.metrics.tokenUsage.totalTokens = 90;
  }
  assert.equal(compareRecords(threePairs, 3).efficiencyClaimEligible, true);
  assert.throws(() => compareRecords([...threePairs].reverse(), 3), /counterbalancing/);
});

test("review grading requires exact observed citations and complete baseline guideline bodies", async (t) => {
  const directory = await workspace(t);
  await mkdir(join(directory, "head/sdk/keyvault"), { recursive: true });
  await writeFile(join(directory, "head/sdk/keyvault/file.rs"), '"prototype manual patches"\n');
  const value = trajectory();
  value.workDir = directory;
  value.output = JSON.stringify({
    overall: "Needs changes",
    findings: [{ severity: "🔴 High", source: null, path: "head/sdk/keyvault/file.rs", line: 1,
      evidence: '"prototype manual patches"',
      problem: "Regeneration overwrites these prototype changes and breaks the release contract.",
      fix: "Fix the TypeSpec or emitter and regenerate the client." }],
    gates: Object.fromEntries(["api", "cargo", "metadata", "security"].map((gate) =>
      [gate, { status: "Pass", rationale: "No further evidenced issue in reviewed scope." }])),
    followUps: ["Regenerate after fixing upstream."],
  });
  const body = "entire guideline body";
  const config = { arm: "baseline", sources: [{ id: "rust-introduction", sha256: sha256(body) }] };
  await assert.rejects(() => checkReview(value, config), /Full guideline/);
  value.events.push(
    { type: "tool_call", data: { toolName: "eval_fetch_guideline", toolCallId: "docs",
      arguments: { id: "rust-introduction" } } },
    { type: "tool_result", data: { toolCallId: "docs", success: true,
      result: { content: [{ text: body }] } } },
  );
  value.metrics.toolCallCount++;
  await checkReview(value, config);
  value.events.at(-1).data.result.content[0].text = "truncated";
  await assert.rejects(() => checkReview(value, config), /Full guideline/);
  const output = JSON.parse(value.output);
  output.findings[0].line = 2;
  value.output = JSON.stringify(output);
  await assert.rejects(() => checkReview(value, { arm: "optimized" }), /Invalid source citation/);
  const normativeBody = "[✅](#required-rule) **DO** preserve this contract.\n";
  await mkdir(join(directory, "guidelines"));
  await writeFile(join(directory, "guidelines/rust-introduction.md"), normativeBody);
  value.events.at(-1).data.result.content[0].text = normativeBody;
  const normative = { id: "rust-introduction", url: "https://azure.github.io/azure-sdk/rust_introduction.html",
    sha256: sha256(normativeBody) };
  output.findings[0].line = 1;
  output.findings[0].source = `${normative.url}#required-rule`;
  output.findings[0].severity = "🟡 Medium";
  value.output = JSON.stringify(output);
  await assert.rejects(() => checkReview(value, { arm: "optimized", sources: [normative] }), /upstream normative verb/);
  output.findings[0].severity = "🔴 High";
  value.output = JSON.stringify(output);
  await checkReview(value, { arm: "optimized", sources: [normative] });
  value.events.at(-1).data.result.content[0].text = "anchor was never observed";
  await assert.rejects(() => checkReview(value, { arm: "optimized", sources: [normative] }), /not observed/);
  output.findings[0].source = "https://example.com/rules.html#required-rule";
  value.output = JSON.stringify(output);
  await assert.rejects(() => checkReview(value, { arm: "optimized", sources: [normative] }), /canonical guideline/);
  output.findings[0].source = null;
  output.findings[0].severity = "High";
  value.output = JSON.stringify(output);
  await assert.rejects(() => checkReview(value, { arm: "optimized" }), /emoji/);
  output.findings[0].severity = "🔴 High";
  output.findings[0].path = "sdk/keyvault/file.rs";
  value.output = JSON.stringify(output);
  await checkReview(value, { arm: "optimized" });
  output.findings[0].evidence = null;
  value.output = JSON.stringify(output);
  await assert.rejects(() => checkReview(value, { arm: "optimized" }), /verbatim source line/);
});

test("normative modality is not replaced by impact-only severity", () => {
  for (const modal of ["DO", "DO NOT", "MUST", "MUST NOT"]) assert.equal(modalSeverity(modal), "🔴 High");
  for (const modal of ["SHOULD", "SHOULD NOT", "YOU SHOULD", "YOU SHOULD NOT"]) assert.equal(modalSeverity(modal), "🟡 Medium");
  for (const modal of ["MAY", "MAY NOT", "YOU MAY"]) assert.equal(modalSeverity(modal), "🟢 Low");
});
