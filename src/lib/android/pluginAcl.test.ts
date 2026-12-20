/**
 * In-app Android bridge plugins must be declared in both places Tauri's
 * ACL looks, or every call is rejected before it reaches Rust or Kotlin
 * — silently, because the bridge wrappers report "unavailable" on a
 * rejected call:
 *
 * 1. `src-tauri/build.rs` — an inlined plugin, which mints the plugin's
 *    permission manifest (listing its commands);
 * 2. `src-tauri/capabilities/default.json` — `<name>:default`, which
 *    allows those commands in the app's windows.
 *
 * Two plugins shipped missing both (device-verified for the first batch,
 * found by reading Tauri's IPC check for `lan`), so the wiring is pinned
 * here: every plugin with a Rust module in `src-tauri/src/plugins/` is
 * declared and allowed, and every `plugin:<name>|<command>` the frontend
 * invokes names a declared command. External plugins (`dialog`, `opener`,
 * …) ship their own manifests and are out of scope.
 */
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const HERE = dirname(fileURLToPath(import.meta.url));
const TAURI_DIR = resolve(HERE, "../../../src-tauri");
const SRC_DIR = resolve(HERE, "../../");

interface PluginCall {
  name: string;
  command: string;
  where: string;
}

/** `name → commands` from the inlined-plugin declarations in `build.rs`. */
function declaredPlugins(): Map<string, Set<string>> {
  const build = readFileSync(join(TAURI_DIR, "build.rs"), "utf8");
  const declared = new Map<string, Set<string>>();
  for (const [, name, list] of build.matchAll(
    /"(\w+)",\s*InlinedPlugin::new\(\)\s*\.commands\(&\[([^\]]*)\]\)/g,
  )) {
    declared.set(
      name,
      new Set(Array.from(list.matchAll(/"(\w+)"/g), ([, command]) => command)),
    );
  }
  return declared;
}

/** Plugins whose Rust bridge lives in this app (`src/plugins/<name>.rs`). */
function inAppPluginNames(): Set<string> {
  return new Set(
    readdirSync(join(TAURI_DIR, "src/plugins"))
      .filter((file) => file.endsWith(".rs") && file !== "mod.rs")
      .map((file) => file.slice(0, -".rs".length)),
  );
}

/** Every `plugin:<name>|<command>` literal in the frontend (tests aside). */
function invokedPluginCalls(): PluginCall[] {
  const calls: PluginCall[] = [];
  const walk = (dir: string): void => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        walk(full);
        continue;
      }
      if (!/\.(ts|svelte)$/.test(entry.name) || entry.name.endsWith(".test.ts")) continue;
      const source = readFileSync(full, "utf8");
      for (const match of source.matchAll(/["'`]plugin:([a-z-]+)\|([A-Za-z0-9_]+)["'`]/g)) {
        const line = source.slice(0, match.index).split("\n").length;
        calls.push({
          name: match[1],
          command: match[2],
          where: `${full.slice(SRC_DIR.length)}:${line}`,
        });
      }
    }
  };
  walk(SRC_DIR);
  return calls;
}

function capabilityPermissions(): string[] {
  const capability = JSON.parse(
    readFileSync(join(TAURI_DIR, "capabilities/default.json"), "utf8"),
  ) as { permissions: string[] };
  return capability.permissions;
}

describe("in-app Android bridge plugins", () => {
  const declared = declaredPlugins();
  const inApp = inAppPluginNames();
  const allowed = new Set(capabilityPermissions());

  it("each one is declared in build.rs and allowed in the capability", () => {
    for (const name of inApp) {
      expect(declared.has(name), `${name} is not an inlined plugin in build.rs`).toBe(true);
      expect(
        allowed.has(`${name}:default`),
        `${name}:default is missing from capabilities/default.json`,
      ).toBe(true);
    }
  });

  it("declares exactly the commands its Rust handler serves", () => {
    for (const [name, commands] of declared) {
      const source = readFileSync(join(TAURI_DIR, `src/plugins/${name}.rs`), "utf8");
      const served = source.match(/generate_handler!\[([^\]]*)\]/)?.[1];
      expect(served, `${name} has no generate_handler!`).toBeDefined();
      for (const command of commands) {
        expect(served!.includes(command), `${name}: "${command}" is not served`).toBe(true);
      }
      for (const [, command] of served!.matchAll(/\b(\w+)\b/g)) {
        expect(
          commands.has(command),
          `${name}: handler serves "${command}" but build.rs does not declare it`,
        ).toBe(true);
      }
    }
  });

  it("is only invoked through declared command names", () => {
    const calls = invokedPluginCalls();
    expect(calls.length).toBeGreaterThan(0);
    for (const { name, command, where } of calls) {
      if (!inApp.has(name)) continue;
      expect(
        declared.get(name)?.has(command),
        `${where} invokes plugin:${name}|${command}, which is not declared`,
      ).toBe(true);
    }
  });
});
