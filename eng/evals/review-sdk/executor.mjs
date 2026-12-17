// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

import { CopilotClient, RuntimeConnection } from "@microsoft/copilot-sdk";
import { CopilotSdkExecutor } from "@microsoft/vally/executor";
import { readFile, readdir, realpath } from "node:fs/promises";
import { isAbsolute, relative, resolve, sep } from "node:path";

export async function confined(root, path) {
  const actualRoot = await realpath(root);
  const actual = await realpath(resolve(root, path));
  const rel = relative(actualRoot, actual);
  if (rel === ".." || rel.startsWith(`..${sep}`) || isAbsolute(rel)) {
    throw new Error("Read outside evaluated workspace denied");
  }
  return actual;
}

const parameters = (properties, required) => ({
  type: "object", properties, required, additionalProperties: false,
});

export function readOnlyOptions(options) {
  const root = options.workingDirectory;
  const definitions = [
    {
      name: "eval_list_files",
      description: "List files in a relative workspace directory.",
      parameters: parameters({ path: { type: "string" } }, ["path"]),
      handler: async ({ path }) => (await readdir(await confined(root, path), { withFileTypes: true }))
        .map((entry) => `${entry.name}${entry.isDirectory() ? "/" : ""}`).join("\n"),
    },
    {
      name: "eval_read_file",
      description: "Read a workspace text file with 1-based line numbers. Use start/count for chunks; default count 200, maximum 1000.",
      parameters: parameters({
        path: { type: "string" }, start: { type: "integer", minimum: 1 },
        count: { type: "integer", minimum: 1, maximum: 1000 },
      }, ["path"]),
      handler: async ({ path, start = 1, count = 200 }) => {
        if (!Number.isInteger(start) || start < 1 || !Number.isInteger(count) || count < 1 || count > 1000) {
          throw new Error("Invalid line range");
        }
        const lines = (await readFile(await confined(root, path), "utf8")).split("\n");
        return { totalLines: lines.length, text: lines.slice(start - 1, start - 1 + count)
          .map((line, i) => `${start + i}: ${line}`).join("\n") };
      },
    },
    {
      name: "eval_fetch_guideline",
      description: "Fetch the complete, frozen guideline body for a source ID in sources.json. Returns every line, without summarization or truncation.",
      parameters: parameters({ id: { type: "string" } }, ["id"]),
      handler: async ({ id }) => {
        const sources = JSON.parse(await readFile(await confined(root, "sources.json"), "utf8"));
        if (!sources.sources.some((source) => source.id === id)) throw new Error("Unknown guideline");
        return readFile(await confined(root, `guidelines/${id}.md`), "utf8");
      },
    },
  ].map((tool) => ({ ...tool, skipPermission: true, defer: "never" }));
  return {
    ...options,
    enableConfigDiscovery: false,
    skills: { directories: [
      resolve(root, ".github/skills/review-sdk"),
      resolve(root, ".github/skills/review-doc-comments"),
    ] },
    tools: {
      definitions,
      availableTools: ["skill", ...definitions.map(({ name }) => name)],
      largeOutput: { enabled: false },
    },
    permissions: { onRequest: () => ({ kind: "denied-interactively-by-user" }) },
    hooks: undefined,
    mcp: { disabledServers: ["github-mcp-server"] },
    extensions: { enabled: false },
  };
}

class ReadOnlyClient extends CopilotClient {
  createSession(options) {
    return super.createSession(readOnlyOptions(options));
  }
  resumeSession() {
    throw new Error("Review eval sessions must start fresh");
  }
}

export function registerExecutors(registry) {
  const executor = new CopilotSdkExecutor({
    createEnvClient: (env, telemetry, onGetTraceContext) =>
      new ReadOnlyClient({
        mode: "coding-agent",
        runtime: RuntimeConnection.forSpawnedStdio({ env }),
        observability: { telemetry, onGetTraceContext },
      }),
  });
  const execute = executor.execute.bind(executor);
  executor.execute = (stimulus, options) => execute(stimulus, {
    ...options, env: { ...options.env, AZURE_SDK_REVIEW_EVAL: "1" },
  });
  executor.name = "review-readonly";
  registry.register(executor);
}
