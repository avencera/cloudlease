import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeNtfy } from "../../machines/test/fake-ntfy";
import { FakeVast, vastLabel } from "./fake-vast";
import {
  clearPermits,
  createManagedQueue,
  drainOpenPools,
  putProfile,
  reconcileUntil,
  scheduled,
  stateOf,
  uuidv7,
  vastProfile,
} from "./support";

let vast: FakeVast;
let ntfy: FakeNtfy;

describe("the 5-minute Vast.ai sweep in miniflare", () => {
  beforeEach(async () => {
    vast = new FakeVast();
    vast.install();
    ntfy = new FakeNtfy();
    ntfy.install();
    await clearPermits();
  });

  afterEach(async () => {
    await drainOpenPools();
    vi.unstubAllGlobals();
    expect(ntfy.sent.map((alert) => alert.priority).filter((priority) => !["3", "4"].includes(priority))).toEqual([]);
  });

  it("deletes orphans and instances past their ceiling, and keeps what a pool still holds", async () => {
    const profile = await vastProfile();
    const queue = await createManagedQueue(profile, await putProfile(profile));
    const live = await reconcileUntil(
      queue.poolId,
      (status) => stateOf(status) === "launching" && status.workers[0]?.lifecycle.provider_resource_id !== null,
    );
    const held = Number(live.workers[0]?.lifecycle.provider_resource_id);

    const now = Math.floor(Date.now() / 1000);
    // a worker of a pool that never recorded it, so no holding claims it
    const orphan = 61_001;
    vast.addInstance(orphan, vastLabel(uuidv7(), 1, now + 3_600));
    // a later generation of the live pool past its ceiling, deleted without asking the pool
    const expired = 61_002;
    vast.addInstance(expired, vastLabel(queue.poolId, 9, now - 60));
    // someone else's instance, and one whose label lost its single spaces
    const foreign = 61_003;
    vast.addInstance(foreign, "my-own-training-box");
    const mangled = 61_004;
    vast.addInstance(mangled, `clq-managed  clq-owner-${uuidv7()} clq-gen-1 clq-kind-instance`);

    await scheduled();

    expect(vast.deletesOf(orphan, expired)).toEqual([
      `DELETE /api/v0/instances/${expired}/`,
      `DELETE /api/v0/instances/${orphan}/`,
    ]);
    expect(vast.deletesOf(held, foreign, mangled)).toEqual([]);
    expect([...vast.instances.keys()].sort()).toEqual([held, foreign, mangled].sort());

    const alerts = ntfy.sent.filter((alert) => alert.title.includes("orphaned"));
    expect(alerts).toMatchObject([
      { title: "cloudlease: queue sweep deleted 2 orphaned Vast.ai instances", priority: "3" },
    ]);
    expect(alerts[0]?.body).toContain(`instance ${orphan}`);
    expect(alerts[0]?.body).toContain(`instance ${expired}`);

    // a clean sweep deletes and alerts nothing more
    await scheduled();
    expect(vast.deletesOf(orphan, expired, held, foreign, mangled)).toHaveLength(2);
    expect(ntfy.sent.filter((alert) => alert.title.includes("orphaned"))).toHaveLength(1);
  });

  it("alerts once the sweep keeps failing three times in a row while a worker holds a permit, and stays quiet when idle", async () => {
    // Vast.ai refuses the key, so no sweep gets as far as asking a pool
    vast.addInstance(62_001, vastLabel(uuidv7(), 1, Math.floor(Date.now() / 1000) + 600));
    const fail = vi.spyOn(vast as unknown as { handle: () => Promise<Response> }, "handle");
    fail.mockImplementation(async () => Response.json({ success: false, error: "auth_error" }, { status: 401 }));

    // with no held permits (no Vast.ai workers running), failed sweeps stay in the log only
    await scheduled();
    await scheduled();
    await scheduled();
    expect(ntfy.sent).toEqual([]);
    fail.mockRestore();

    // once a Vast.ai pool holds a permit, three consecutive failed sweeps alert
    const profile = await vastProfile();
    const queue = await createManagedQueue(profile, await putProfile(profile));
    await reconcileUntil(
      queue.poolId,
      (status) => stateOf(status) === "launching" && status.workers[0]?.lifecycle.provider_resource_id !== null,
    );

    const failWhileRunning = vi.spyOn(vast as unknown as { handle: () => Promise<Response> }, "handle");
    failWhileRunning.mockImplementation(async () =>
      Response.json({ success: false, error: "auth_error" }, { status: 401 }),
    );
    await scheduled();
    await scheduled();
    expect(ntfy.sent).toEqual([]);
    await scheduled();
    expect(ntfy.sent).toMatchObject([{ title: "cloudlease: the queue sweep keeps failing", priority: "4" }]);
    failWhileRunning.mockRestore();

    // one good sweep resets the streak
    await scheduled();
    await scheduled();
    await scheduled();
    expect(ntfy.sent.filter((alert) => alert.title.includes("keeps failing"))).toHaveLength(1);
  });

  it("paginates GET /api/v1/instances/ across pages to delete later orphans", async () => {
    vast.pageSize = 2;
    const now = Math.floor(Date.now() / 1000);
    // three foreign instances occupy pages 1 and 2, pushing the orphan onto page 2
    vast.addInstance(63_001, "foreign-1");
    vast.addInstance(63_002, "foreign-2");
    vast.addInstance(63_003, "foreign-3");
    const orphan = 63_004;
    vast.addInstance(orphan, vastLabel(uuidv7(), 1, now + 3_600));

    await scheduled();

    expect(vast.log.filter((entry) => entry === "GET /api/v1/instances/")).toHaveLength(2);
    expect(vast.deletesOf(orphan)).toEqual([`DELETE /api/v0/instances/${orphan}/`]);
    expect([...vast.instances.keys()].sort()).toEqual([63_001, 63_002, 63_003]);
  });
});
