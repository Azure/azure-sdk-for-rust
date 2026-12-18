// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { completeMetrics, safeFile, sha256 } from "./harness.mjs";
import { confined } from "./executor.mjs";
import schema from "./review.schema.json" with { type: "json" };

export function modalSeverity(modal) {
  const verb = modal.replace(/^YOU /, "").replace(/ NOT$/, "");
  if (verb === "DO" || verb === "MUST") return "🔴 High";
  if (verb === "SHOULD") return "🟡 Medium";
  if (verb === "MAY") return "🟢 Low";
  throw new Error(`Unknown source modal: ${modal}`);
}

function keys(value, definition) {
  assert.ok(value && typeof value === "object" && !Array.isArray(value), "Expected schema object");
  assert.ok(definition.required.every((name) => Object.hasOwn(value, name)), "Missing required review schema field");
  assert.ok(Object.keys(value).every((name) => Object.hasOwn(definition.properties, name)), "Unexpected review schema field");
}

function strings(value) {
  if (typeof value === "string") {
    try { return [value, ...strings(JSON.parse(value))]; } catch { return [value]; }
  }
  if (Array.isArray(value)) return value.flatMap(strings);
  if (value && typeof value === "object") return Object.values(value).flatMap(strings);
  return [];
}

export async function checkReview(trajectory, config) {
  completeMetrics(trajectory);
  const activations = trajectory.events.filter(({ type }) => type === "skill_activation");
  assert.ok(activations.some(({ data }) => data.name === "review-sdk"), "review-sdk skill was not activated");
  assert.ok(activations.some(({ data }) => data.name === "review-doc-comments"), "Public API doc review skill not activated");
  const allowed = new Set(["skill", "eval_read_file", "eval_list_files", "eval_fetch_guideline"]);
  const calls = trajectory.events.filter(({ type }) => type === "tool_call");
  assert.ok(calls.every(({ data }) => allowed.has(data.toolName)), "Non-read-only or unexpected tool invoked");
  if (config.arm === "baseline") {
    for (const source of config.sources) {
      const readCalls = calls.filter(({ data }) => data.toolName === "eval_fetch_guideline"
        && data.arguments?.id === source.id);
      assert.ok(readCalls.some(({ data: call }) => trajectory.events.some(({ type, data }) =>
        type === "tool_result" && data.toolCallId === call.toolCallId && data.success === true
        && strings(data.result).some((text) => sha256(text) === source.sha256))),
      `Full guideline not observed: ${source.id}`);
    }
  }
  assert.ok(!trajectory.diff?.trim(), "Review modified the evaluated workspace");
  const output = JSON.parse(trajectory.output);
  keys(output, schema);
  assert.ok(schema.properties.overall.enum.includes(output.overall));
  assert.ok(Array.isArray(output.findings) && Array.isArray(output.followUps));
  assert.ok(output.followUps.every((followUp) => typeof followUp === "string"));
  // This PR documents a concrete release blocker. The separate rubric judges
  // whether the finding actually identifies it, rather than rewarding a keyword.
  assert.ok(output.findings.length > 0, "Pinned prototype review needs an evidenced finding");
  const sourceResults = trajectory.events.filter(({ type, data }) =>
    type === "tool_result" && data.success === true).flatMap(({ data }) => strings(data.result));
  for (const finding of output.findings) {
    keys(finding, schema.properties.findings.items);
    assert.ok(schema.properties.findings.items.properties.severity.enum.includes(finding.severity),
      "Severity must preserve its source-modal emoji");
    assert.ok(finding.source === null || typeof finding.source === "string", "Source must be URL#anchor or null");
    if (finding.source !== null) {
      const url = new URL(finding.source);
      const anchor = url.hash.slice(1);
      assert.match(anchor, /^[a-z0-9][a-z0-9_-]*$/i, "A normative source needs a rule anchor");
      url.hash = "";
      const source = config.sources?.find((entry) => entry.url === url.href);
      assert.ok(source, "Normative source is not in the canonical guideline list");
      const body = await readFile(await confined(trajectory.workDir, `guidelines/${source.id}.md`), "utf8");
      assert.equal(sha256(body), source.sha256, "Normative source body changed");
      const paragraph = body.split(/\n\s*\n/).find((text) => text.includes(`](#${anchor})`));
      assert.ok(paragraph, "Normative source anchor was not found in the frozen upstream text");
      const observedRules = [...sourceResults, ...activations.flatMap(({ data }) => strings(data.content))];
      assert.ok(observedRules.some((result) => result.includes(finding.source) || result.includes(`](#${anchor})`)),
        "Normative source anchor was not observed in the skill, rules, or source evidence");
      const modal = paragraph.match(/\*\*((?:YOU )?(?:DO NOT|DO|MUST NOT|MUST|SHOULD NOT|SHOULD|MAY NOT|MAY))\*\*/)?.[1];
      if (modal) assert.equal(finding.severity, modalSeverity(modal), "Severity does not match the upstream normative verb");
    }
    safeFile(finding.path);
    const path = finding.path.startsWith("head/") ? finding.path : `head/${finding.path}`;
    assert.ok(path.startsWith("head/sdk/keyvault/") || path === "head/Cargo.toml",
      "Finding outside requested review scope");
    const text = await readFile(await confined(trajectory.workDir, path), "utf8");
    assert.ok(Number.isInteger(finding.line) && finding.line > 0);
    assert.ok(typeof finding.evidence === "string" && finding.evidence.trim().length > 0,
      "Evidence must be a nonempty verbatim source line");
    assert.equal(text.split("\n")[finding.line - 1]?.trim(), finding.evidence?.trim(), "Invalid source citation");
    assert.ok(sourceResults.some((result) => result.includes(finding.evidence)), "Cited evidence was not read");
    assert.ok(typeof finding.problem === "string" && finding.problem.length >= 30, "Missing concrete impact");
    assert.ok(typeof finding.fix === "string" && finding.fix.length >= 20, "Missing actionable fix");
  }
  keys(output.gates, schema.properties.gates);
  for (const gate of schema.properties.gates.required) {
    keys(output.gates[gate], schema.$defs.gate);
    assert.ok(schema.$defs.gate.properties.status.enum.includes(output.gates[gate].status), `Missing ${gate} gate`);
    assert.ok(typeof output.gates[gate].rationale === "string"
      && output.gates[gate].rationale.length >= schema.$defs.gate.properties.rationale.minLength, `Missing ${gate} rationale`);
  }
  assert.equal(output.overall, "Needs changes");
  assert.ok(output.followUps.length > 0);
  return output;
}

export function registerGraders(registry) {
  registry.register({
    metadata: {
      name: "review-contract", description: "Validate review evidence, isolation, source loading, and complete measured usage",
      behavior: { requiresWorkspace: true }, determinism: "complex-static",
      reference: "reference-based", temporalScope: "trajectory-level", costProfile: "free",
    },
    async grade({ trajectory, config }) {
      try {
        await checkReview(trajectory, config);
        return { name: "review-contract", kind: "code", passed: true, score: 1,
          evidence: "Read-only skills, required full baseline sources, measured usage, and source-backed review validated" };
      } catch (error) {
        return { name: "review-contract", kind: "code", passed: false, score: 0, evidence: error.message };
      }
    },
  });
}
