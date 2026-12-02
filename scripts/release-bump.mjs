#!/usr/bin/env node
/**
 * Release version bump — updates `package.json` (the single source of truth)
 * and mirrors the change in `package-lock.json`.
 *
 * Usage: node scripts/release-bump.mjs --version x.y.z
 *        (without --version the script prompts for one)
 *
 * Every other consumer resolves the version from `package.json` automatically:
 *   - `src-tauri/tauri.conf.json` (`"version": "../package.json"`, watched by `src-tauri/build.rs`)
 *   - `src/lib/version.ts` (used by `AboutDialog` and `SettingsDialog`)
 *   - `e2e/tauri-mock.ts`
 *   - `src-tauri/Cargo.toml` stays pinned at `0.0.0` so releases do not churn `Cargo.lock`
 *
 * Node-only (no dependencies), like generate-icon-sets.mjs. Prints a
 * per-file summary and hints at the diff review; never commits.
 */
import { readFileSync, writeFileSync } from "node:fs";
import { createInterface } from "node:readline/promises";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const SEMVER = /^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/;
const EXPECTED_TAURI_VERSION_REF = "../package.json";

/** Reads `--version x.y.z` from argv (also accepts `--version=x.y.z`). */
function versionFromArgv(argv) {
	for (let i = 0; i < argv.length; i++) {
		const arg = argv[i];
		if (arg === "--version" || arg === "-v") return argv[i + 1];
		if (arg.startsWith("--version=")) return arg.slice("--version=".length);
	}
	return undefined;
}

async function promptVersion() {
	const rl = createInterface({ input: process.stdin, output: process.stdout });
	try {
		return await rl.question("New version (x.y.z): ");
	} finally {
		rl.close();
	}
}

/** Rewrites `file` when `transform` changed it; returns the previous contents. */
function patchFile(relative, transform, changed) {
	const path = resolve(repoRoot, relative);
	const before = readFileSync(path, "utf8");
	const after = transform(before);
	if (after === null || after === before) {
		changed.push({ relative, status: "unchanged" });
		return null;
	}
	writeFileSync(path, after, "utf8");
	changed.push({ relative, status: "updated" });
	return before;
}

function oldVersionOf(source) {
	const match = source.match(/"version"\s*:\s*"([^"]+)"/);
	return match ? match[1] : null;
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

const requested = versionFromArgv(process.argv.slice(2)) ?? (await promptVersion());
const version = (requested ?? "").trim();
if (!SEMVER.test(version)) {
	console.error(`error: "${version}" is not a semver version (expected x.y.z).`);
	process.exit(1);
}

// Guard against accidental drift: `tauri.conf.json` must stay pointed at
// `../package.json` so native bundles, updater manifests, and `getVersion()`
// pick up the bump automatically.
const tauriConf = JSON.parse(
	readFileSync(resolve(repoRoot, "src-tauri/tauri.conf.json"), "utf8"),
);
if (tauriConf.version !== EXPECTED_TAURI_VERSION_REF) {
	console.error(
		`error: src-tauri/tauri.conf.json "version" is ${JSON.stringify(tauriConf.version)}, expected ${JSON.stringify(EXPECTED_TAURI_VERSION_REF)}.`,
	);
	process.exit(1);
}

const changed = [];

// package.json — the single source of truth.
const pkgOld = patchFile(
	"package.json",
	(content) => {
		const parsed = JSON.parse(content);
		if (parsed.version === version) return null;
		parsed.version = version;
		return JSON.stringify(parsed, null, 2) + (content.endsWith("\n") ? "\n" : "");
	},
	changed,
);

// package-lock.json — root "version" AND packages."".version.
patchFile(
	"package-lock.json",
	(content) => {
		const parsed = JSON.parse(content);
		let touched = false;
		if (parsed.version !== undefined && parsed.version !== version) {
			parsed.version = version;
			touched = true;
		}
		if (
			parsed.packages &&
			parsed.packages[""] &&
			parsed.packages[""].version !== version
		) {
			parsed.packages[""].version = version;
			touched = true;
		}
		if (!touched) return null;
		return JSON.stringify(parsed, null, 2) + (content.endsWith("\n") ? "\n" : "");
	},
	changed,
);

// -- summary ------------------------------------------------------------------

const pkgBefore =
	pkgOld === null
		? JSON.parse(readFileSync(resolve(repoRoot, "package.json"), "utf8")).version
		: oldVersionOf(pkgOld);

console.log(`release-bump: ${pkgBefore ?? "?"} -> ${version}`);
let updated = 0;
for (const entry of changed) {
	console.log(`  ${entry.status.padEnd(10)} ${entry.relative}`);
	if (entry.status === "updated") updated++;
}
if (updated === 0) {
	console.log("no files changed — every version already matched.");
} else {
	console.log(
		`\n${updated} file(s) updated. Review with:\n  git diff --stat\n  git diff`,
	);
	console.log("next: run the test suite, commit, and tag.");
}
