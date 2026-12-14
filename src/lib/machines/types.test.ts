/**
 * Machine path helpers: whole-filesystem navigation — roots (`/`,
 * drive, UNC) are first-class so a pane can browse above the home
 * directory, and breadcrumbs expose every prefix as a jump target.
 */

import { describe, expect, it } from "vitest";
import {
  machineBasename,
  machineDirname,
  machineJoin,
  machinePathSegments,
  machineRoot,
} from "./types";

describe("machineDirname (whole-filesystem parents)", () => {
  it("POSIX: top-level entries parent to the filesystem root, never \"\"", () => {
    expect(machineDirname("/home")).toBe("/");
    expect(machineDirname("/home/raul")).toBe("/home");
    expect(machineDirname("/home/raul/code")).toBe("/home/raul");
    expect(machineDirname("/etc")).toBe("/");
    expect(machineDirname("/")).toBe("/");
  });

  it("POSIX: trailing separators do not change the parent", () => {
    expect(machineDirname("/home/raul/")).toBe("/home");
    expect(machineDirname("//")).toBe("/");
  });

  it("Windows drives: parent of a drive-level folder is the drive root", () => {
    expect(machineDirname("C:\\Users")).toBe("C:\\");
    expect(machineDirname("C:\\Users\\raul")).toBe("C:\\Users");
    expect(machineDirname("C:\\")).toBe("C:\\");
    expect(machineDirname("C:\\Users\\raul\\")).toBe("C:\\Users");
    // Bare drive spelling persisted by older builds reads as its root.
    expect(machineDirname("C:")).toBe("C:\\");
  });

  it("UNC: server\\share is the root and its own parent", () => {
    expect(machineDirname("\\\\srv\\share\\dir")).toBe("\\\\srv\\share");
    expect(machineDirname("\\\\srv\\share\\a\\b")).toBe("\\\\srv\\share\\a");
    expect(machineDirname("\\\\srv\\share")).toBe("\\\\srv\\share");
  });

  it("relative paths keep the legacy parent contract", () => {
    expect(machineDirname("foo/bar")).toBe("foo");
    expect(machineDirname("foo")).toBe("");
    expect(machineDirname("")).toBe("");
  });
});

describe("machineRoot", () => {
  it("extracts POSIX, drive, and UNC roots", () => {
    expect(machineRoot("/home/raul")).toBe("/");
    expect(machineRoot("/")).toBe("/");
    expect(machineRoot("C:\\Users")).toBe("C:\\");
    expect(machineRoot("D:/data/x")).toBe("D:/");
    expect(machineRoot("\\\\srv\\share\\dir")).toBe("\\\\srv\\share");
    expect(machineRoot("relative/path")).toBe("");
    expect(machineRoot("")).toBe("");
  });
});

describe("machinePathSegments (breadcrumbs)", () => {
  it("POSIX: root segment first, then cumulative prefixes", () => {
    expect(machinePathSegments("/home/raul/code")).toEqual([
      { label: "/", path: "/" },
      { label: "home", path: "/home" },
      { label: "raul", path: "/home/raul" },
      { label: "code", path: "/home/raul/code" },
    ]);
    expect(machinePathSegments("/")).toEqual([{ label: "/", path: "/" }]);
  });

  it("Windows: drive root segment joins with backslashes", () => {
    expect(machinePathSegments("C:\\Users\\raul")).toEqual([
      { label: "C:\\", path: "C:\\" },
      { label: "Users", path: "C:\\Users" },
      { label: "raul", path: "C:\\Users\\raul" },
    ]);
  });

  it("UNC: share is the root segment", () => {
    const segs = machinePathSegments("\\\\srv\\share\\a\\b");
    expect(segs[0]).toEqual({ label: "\\\\srv\\share", path: "\\\\srv\\share" });
    expect(segs.at(-1)).toEqual({ label: "b", path: "\\\\srv\\share\\a\\b" });
  });

  it("home sentinel and relative paths have no root segment", () => {
    expect(machinePathSegments("")).toEqual([]);
    expect(machinePathSegments("foo/bar")).toEqual([
      { label: "foo", path: "foo" },
      { label: "bar", path: "foo/bar" },
    ]);
  });
});

describe("existing helpers still behave", () => {
  it("machineJoin and machineBasename across roots", () => {
    expect(machineJoin("/", "etc")).toBe("/etc");
    expect(machineJoin("C:\\", "Users")).toBe("C:\\Users");
    expect(machineBasename("/home/raul/code")).toBe("code");
    expect(machineBasename("C:\\Users\\raul")).toBe("raul");
  });
});
