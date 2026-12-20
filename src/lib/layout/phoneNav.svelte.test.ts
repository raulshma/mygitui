import { describe, expect, it } from "vitest";
import { PHONE_TABS, phoneNav, sameScreen } from "./phoneNav.svelte";

/** Leaves the navigation where the tests found it. */
function reset(): void {
  phoneNav.setTab("home");
}

describe("phone navigation", () => {
  it("starts on Home with nothing pushed", () => {
    expect(phoneNav.tab).toBe("home");
    expect(phoneNav.stack).toEqual([]);
    expect(phoneNav.top).toBeNull();
    expect(phoneNav.inDetail).toBe(false);
  });

  it("switching destinations discards the previous destination's stack", () => {
    phoneNav.push({ kind: "host-detail", hostId: "h1" });
    phoneNav.setTab("machines");
    expect(phoneNav.tab).toBe("machines");
    expect(phoneNav.stack).toEqual([]);
    reset();
  });

  it("pushes details in order and pops the top one", () => {
    phoneNav.push({ kind: "host-detail", hostId: "h1" });
    phoneNav.push({ kind: "open-folder" });
    expect(phoneNav.inDetail).toBe(true);
    expect(phoneNav.top).toEqual({ kind: "open-folder" });
    expect(phoneNav.pop()).toBe(true);
    expect(phoneNav.top).toEqual({ kind: "host-detail", hostId: "h1" });
    expect(phoneNav.pop()).toBe(true);
    expect(phoneNav.pop()).toBe(false);
    reset();
  });

  it("re-pushes nothing when the same detail is already on top", () => {
    phoneNav.push({ kind: "device-detail", deviceId: "d1" });
    phoneNav.push({ kind: "device-detail", deviceId: "d1" });
    expect(phoneNav.stack).toHaveLength(1);
    // The same kind with another target is another screen.
    phoneNav.push({ kind: "device-detail", deviceId: "d2" });
    expect(phoneNav.stack).toHaveLength(2);
    reset();
  });

  it("clear drops every detail but keeps the destination", () => {
    phoneNav.setTab("settings");
    phoneNav.push({ kind: "open-folder" });
    phoneNav.clear();
    expect(phoneNav.tab).toBe("settings");
    expect(phoneNav.inDetail).toBe(false);
    reset();
  });

  it("exposes the bottom bar in display order", () => {
    expect(PHONE_TABS.map((tab) => tab.id)).toEqual(["home", "machines", "settings"]);
  });
});

describe("sameScreen", () => {
  it("is keyed on kind and target", () => {
    expect(sameScreen({ kind: "open-folder" }, { kind: "open-folder" })).toBe(true);
    expect(
      sameScreen({ kind: "host-detail", hostId: "a" }, { kind: "host-detail", hostId: "a" }),
    ).toBe(true);
    expect(
      sameScreen({ kind: "host-detail", hostId: "a" }, { kind: "host-detail", hostId: "b" }),
    ).toBe(false);
    expect(sameScreen({ kind: "open-folder" }, { kind: "device-detail", deviceId: "a" })).toBe(
      false,
    );
  });
});
