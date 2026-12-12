import { describe, expect, it } from "vitest";
import { setHost, type Host } from "./host.js";
import { query } from "./pluginAdmin.js";

/** A host whose query answers `answer`. */
function hostAnswering(answer: Awaited<ReturnType<Host["query"]>>): Host {
  return {
    devices: { subscribe: () => () => {} },
    query: async () => answer,
  } as unknown as Host;
}

describe("a query", () => {
  it("the plugin refused is a failure, not an empty answer", async () => {
    setHost(
      hostAnswering({
        ok: true,
        data: { status: "error", error: "10.0.0.9 isn't answering" },
      }),
    );
    expect(await query("nodes", { device_id: "wled.x" })).toEqual({
      ok: false,
      error: "10.0.0.9 isn't answering",
    });
  });

  it("homeCore couldn't pass on is a failure", async () => {
    setHost(hostAnswering({ ok: false, error: "homeCore is not answering." }));
    expect(await query("nodes")).toEqual({
      ok: false,
      error: "homeCore is not answering.",
    });
  });

  it("answered is its answer", async () => {
    setHost(hostAnswering({ ok: true, data: { status: "ok", nodes: [] } }));
    expect(await query("nodes")).toEqual({
      ok: true,
      data: { status: "ok", nodes: [] },
    });
  });
});
