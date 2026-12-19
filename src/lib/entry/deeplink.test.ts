import { describe, expect, it } from "vitest";
import { pathFromDeepLink, routeFromDeepLink } from "./deeplink";

describe("pathFromDeepLink (legacy open route)", () => {
  it("extracts and decodes the path param", () => {
    expect(pathFromDeepLink("mygitui://open?path=/tmp/repo")).toBe("/tmp/repo");
    expect(pathFromDeepLink("mygitui://open?path=C%3A%5Crepos%5Cx")).toBe("C:\\repos\\x");
  });

  it("rejects wrong scheme, missing/blank path, and junk", () => {
    expect(pathFromDeepLink("https://open?path=/tmp/repo")).toBeNull();
    expect(pathFromDeepLink("mygitui://open")).toBeNull();
    expect(pathFromDeepLink("mygitui://open?path=%20")).toBeNull();
    // Legacy quirk (kept): the old parser keys only on the path param,
    // not the host — routeFromDeepLink is the host-discriminating one.
    expect(pathFromDeepLink("mygitui://pair?path=/tmp/repo")).toBe("/tmp/repo");
    expect(pathFromDeepLink("not a url")).toBeNull();
  });
});

describe("routeFromDeepLink (M5 pair/shortcut/share)", () => {
  it("routes open links like the legacy parser", () => {
    expect(routeFromDeepLink("mygitui://open?path=/tmp/repo")).toEqual({
      kind: "open",
      path: "/tmp/repo",
    });
    expect(routeFromDeepLink("mygitui://open")).toBeNull();
  });

  it("passes pair payloads through verbatim for HostsPanel validation", () => {
    const url = "mygitui://pair?host=192.168.1.10%3A9410&fp=AB-CD&challenge=xyz";
    expect(routeFromDeepLink(url)).toEqual({ kind: "pair", url });
  });

  it("routes the three launcher shortcuts and rejects others", () => {
    expect(routeFromDeepLink("mygitui://shortcut/resume")).toEqual({
      kind: "shortcut",
      name: "resume",
    });
    expect(routeFromDeepLink("mygitui://shortcut/terminal")).toEqual({
      kind: "shortcut",
      name: "terminal",
    });
    expect(routeFromDeepLink("mygitui://shortcut/ai")).toEqual({
      kind: "shortcut",
      name: "ai",
    });
    expect(routeFromDeepLink("mygitui://shortcut/settings")).toBeNull();
    expect(routeFromDeepLink("mygitui://shortcut")).toBeNull();
  });

  it("routes share payloads (decoded text + repeated file cache paths)", () => {
    expect(
      routeFromDeepLink(
        "mygitui://share?text=hello%20world&file=%2Fdata%2Fcache%2Fshared-inbox%2Fa.png",
      ),
    ).toEqual({
      kind: "share",
      text: "hello world",
      files: ["/data/cache/shared-inbox/a.png"],
    });
    expect(routeFromDeepLink("mygitui://share?file=a&file=b&file=")).toEqual({
      kind: "share",
      text: "",
      files: ["a", "b"],
    });
    expect(routeFromDeepLink("mygitui://share")).toBeNull();
    expect(routeFromDeepLink("mygitui://share?text=")).toBeNull();
    // Raw content URIs are never routed as files (Kotlin copies first).
    expect(routeFromDeepLink("mygitui://share?stream=content%3A%2F%2Fx")).toBeNull();
  });

  it("rejects unknown hosts, wrong schemes, and malformed URLs", () => {
    expect(routeFromDeepLink("mygitui://unknown/resume")).toBeNull();
    expect(routeFromDeepLink("https://shortcut/ai")).toBeNull();
    expect(routeFromDeepLink("://broken")).toBeNull();
  });
});
