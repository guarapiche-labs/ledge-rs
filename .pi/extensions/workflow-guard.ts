/**
 * Workflow guardrails — pi adapter.
 *
 * Delegates tool_call checks to tools/guardrails/workflow.py so pi, Claude Code,
 * and Antigravity enforce one shared rule set from AGENTS.md alongside clean-room-wall.ts.
 */

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const ENGINE_REL = join("tools", "guardrails", "workflow.py");
const TIMEOUT_MS = 10_000;

function findEngine(cwd: string): string | undefined {
	const candidates: string[] = [];
	try {
		candidates.push(resolve(dirname(fileURLToPath(import.meta.url)), "..", "..", ENGINE_REL));
	} catch {
		// fall back to walking up from cwd
	}
	for (let dir = resolve(cwd); ; dir = dirname(dir)) {
		candidates.push(join(dir, ENGINE_REL));
		if (dirname(dir) === dir) break;
	}
	return candidates.find((p) => existsSync(p));
}

type Verdict = { allowed: true } | { allowed: false; reason: string };

function checkTool(engine: string | undefined, payload: string): Promise<Verdict> {
	if (!engine) {
		return Promise.resolve({
			allowed: false,
			reason: `workflow guardrails: engine ${ENGINE_REL} not found (failing closed)`,
		});
	}
	return new Promise((done) => {
		const child = spawn("python3", [engine, "check-tool"], {
			stdio: ["pipe", "ignore", "pipe"],
			timeout: TIMEOUT_MS,
		});
		let stderr = "";
		child.stderr.on("data", (d) => (stderr += d));
		child.on("error", (e) =>
			done({ allowed: false, reason: `workflow guardrails failed to start: ${e.message}` }),
		);
		child.on("close", (code) =>
			done(
				code === 0
					? { allowed: true }
					: { allowed: false, reason: stderr.trim() || `workflow guardrails exit ${code}` },
			),
		);
		child.stdin.end(payload);
	});
}

export default function (pi: ExtensionAPI) {
	let engine: string | undefined;

	pi.on("session_start", (_event, ctx) => {
		engine = findEngine(ctx.cwd);
		if (ctx.hasUI) {
			ctx.ui.setStatus(
				"workflow-guard",
				engine ? "🛡️ workflow guard" : "🛡️ workflow guard: ENGINE MISSING",
			);
		}
	});

	pi.on("tool_call", async (event, ctx) => {
		engine ??= findEngine(ctx.cwd);
		const v = await checkTool(
			engine,
			JSON.stringify({ tool: event.toolName, input: event.input }),
		);
		if (v.allowed) return undefined;
		if (ctx.hasUI) ctx.ui.notify(`🛡️ Blocked ${event.toolName} (workflow guard)`, "warning");
		return { block: true, reason: v.reason };
	});
}
