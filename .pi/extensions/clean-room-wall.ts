/**
 * ledge-rs clean-room wall — pi adapter.
 *
 * Every rule lives in tools/clean-room/wall.py; this file only wires pi's
 * events to it, so pi, Claude Code, git hooks and CI enforce one rule set.
 *
 *   tool_call    block any tool call that would reach lakeFS source
 *   tool_result  redact any tool output that contains lakeFS source text
 *   input        refuse user messages that contain lakeFS source text or a link to it
 *
 * Fails closed: if the engine cannot run, the call is blocked.
 * Policy: CLEAN_ROOM.md.
 */

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const ENGINE_REL = join("tools", "clean-room", "wall.py");
const TIMEOUT_MS = 10_000;

function findEngine(cwd: string): string | undefined {
	const candidates: string[] = [];
	try {
		candidates.push(resolve(dirname(fileURLToPath(import.meta.url)), "..", "..", ENGINE_REL));
	} catch {
		// import.meta.url unavailable; fall back to walking up from cwd
	}
	for (let dir = resolve(cwd); ; dir = dirname(dir)) {
		candidates.push(join(dir, ENGINE_REL));
		if (dirname(dir) === dir) break;
	}
	return candidates.find((p) => existsSync(p));
}

type Verdict = { allowed: true } | { allowed: false; reason: string };

/** The session this call belongs to, for the engine's verdict log (CLEAN_ROOM.md, "Evidence"). */
function sessionOf(ctx: { sessionManager?: { getSessionId(): string | undefined } }): string {
	try {
		return ctx.sessionManager?.getSessionId() ?? "";
	} catch {
		return "";
	}
}

function runEngine(engine: string | undefined, command: string, stdin: string, session: string): Promise<Verdict> {
	if (!engine) {
		return Promise.resolve({ allowed: false, reason: `clean-room wall: engine ${ENGINE_REL} not found (failing closed)` });
	}
	return new Promise((done) => {
		const env = { ...process.env, LEDGE_WALL_ADAPTER: "pi", PI_SESSION_ID: session || process.env.PI_SESSION_ID || "" };
		const child = spawn("python3", [engine, command], { stdio: ["pipe", "ignore", "pipe"], timeout: TIMEOUT_MS, env });
		let stderr = "";
		child.stderr.on("data", (d) => (stderr += d));
		child.on("error", (e) => done({ allowed: false, reason: `clean-room wall: engine failed to start: ${e.message} (failing closed)` }));
		child.on("close", (code) =>
			done(code === 0 ? { allowed: true } : { allowed: false, reason: stderr.trim() || `clean-room wall: engine exit ${code} (failing closed)` }),
		);
		child.stdin.end(stdin);
	});
}

function textOf(content: unknown): string {
	if (!Array.isArray(content)) return typeof content === "string" ? content : "";
	return content
		.map((part) => (part && typeof part === "object" && "text" in part && typeof part.text === "string" ? part.text : ""))
		.join("\n");
}

export default function (pi: ExtensionAPI) {
	let engine: string | undefined;

	pi.on("session_start", (_event, ctx) => {
		engine = findEngine(ctx.cwd);
		if (ctx.hasUI) ctx.ui.setStatus("clean-room-wall", engine ? "🧱 clean-room wall" : "🧱 wall: ENGINE MISSING (blocking all tools)");
	});

	pi.on("tool_call", async (event, ctx) => {
		engine ??= findEngine(ctx.cwd);
		const v = await runEngine(engine, "check-tool", JSON.stringify({ tool: event.toolName, input: event.input }), sessionOf(ctx));
		if (v.allowed) return undefined;
		if (ctx.hasUI) ctx.ui.notify(`🧱 Blocked ${event.toolName} call (clean-room wall)`, "warning");
		return { block: true, reason: v.reason };
	});

	pi.on("tool_result", async (event, ctx) => {
		engine ??= findEngine(ctx.cwd);
		const text = textOf(event.content);
		if (!text) return undefined;
		const v = await runEngine(engine, "check-text", text, sessionOf(ctx));
		if (v.allowed) return undefined;
		if (ctx.hasUI) ctx.ui.notify(`🧱 Redacted ${event.toolName} output (clean-room wall)`, "warning");
		return {
			content: [{ type: "text", text: `[REDACTED by the clean-room wall]\n${v.reason}\nDisregard this tool call entirely.` }],
			details: undefined,
			isError: true,
		};
	});

	pi.on("input", async (event, ctx) => {
		engine ??= findEngine(ctx.cwd);
		const v = await runEngine(engine, "check-prompt", event.text, sessionOf(ctx));
		if (v.allowed) return { action: "continue" };
		if (ctx.hasUI) ctx.ui.notify(`🧱 Message not sent: it appears to contain lakeFS source.\n${v.reason}`, "error");
		return { action: "handled" };
	});
}
