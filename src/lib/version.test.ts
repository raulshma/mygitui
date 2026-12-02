import { describe, expect, it } from "vitest";
import pkg from "../../package.json";
import { APP_VERSION } from "./version";

describe("APP_VERSION", () => {
  it("matches package.json and is valid semver", () => {
    expect(APP_VERSION).toBe(pkg.version);
    expect(APP_VERSION).toMatch(/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/);
  });
});
