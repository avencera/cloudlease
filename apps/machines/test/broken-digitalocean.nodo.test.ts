// the Worker with AWS credentials and broken DigitalOcean settings
// (vitest.machines-nodo.config.ts)

import { runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeEc2, type Instance, instanceTags } from "./fake-ec2";
import { FakeNtfy } from "./fake-ntfy";
import {
  call,
  CLIENT,
  createMachine,
  createRun,
  editHolding,
  gateStub,
  permits,
  runBody,
  runStub,
  scheduled,
  settle,
} from "./support";

describe("a Worker whose DigitalOcean settings are broken", () => {
  let ec2: FakeEc2;
  let ntfy: FakeNtfy;

  beforeEach(async () => {
    ec2 = new FakeEc2();
    ec2.install();
    ntfy = new FakeNtfy();
    ntfy.install();
    await permits();
    await runInDurableObject(gateStub(), (_instance, state) => {
      state.storage.sql.exec("DELETE FROM cloudlease_permits");
    });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  function instanceOf(hostname: string): Instance {
    const instance = ec2.named(hostname);
    expect(instance).toBeDefined();
    return instance as Instance;
  }

  it("still terminates an AWS instance whose lease lapsed and returns its permit", async () => {
    const run = await createRun({ class: "spot", name: "pool-nodo" });
    const lease = await createMachine(run, "hb-nodo-lapse");
    const id = instanceOf("hb-nodo-lapse").id;

    await editHolding(lease, (holding) => {
      holding.state.lease.heartbeatDueAt = Date.now() - 1_000;
    });
    await runDurableObjectAlarm(runStub(run.run_id));
    const released = await settle(lease);

    expect(released.state).toBe("released");
    expect(released.release).toMatchObject({ reason: "heartbeat_lapsed", by: "cloudlease" });
    expect(ec2.instances.get(id)?.state).toBe("terminated");
    expect(await permits()).toEqual([]);
  });

  it("refuses a DigitalOcean class with a clear error", async () => {
    const response = await call("POST", "/v1/runs", CLIENT, runBody({ class: "small" }));
    expect(response.status).toBe(400);
    const body = (await response.json()) as { error: { code: string; message: string } };
    expect(body.error.code).toBe("unknown_class");
    expect(body.error.message).toContain("settings on this Worker are broken");
  });

  it("sweeps AWS orphans and reports DigitalOcean as unlisted only while a machine holds a permit", async () => {
    const past = Math.floor(Date.now() / 1000) - 10;
    const ghost = ec2.addInstance([...instanceTags("run_000000000000000000000000", 1, past), { key: "Name", value: "ghost" }]);

    await scheduled();
    expect(ec2.instances.get(ghost)?.state).toBe("terminated");
    await scheduled();
    await scheduled();
    // with no held permits, broken DigitalOcean settings do not alert (the deleted orphan did)
    expect(ntfy.titles()).not.toContain("cloudlease: the sweep cannot list digitalocean");

    const run = await createRun({ class: "spot", name: "pool-nodo-sweep" });
    await createMachine(run, "hb-nodo-active");
    await scheduled();
    await scheduled();
    expect(ntfy.titles()).not.toContain("cloudlease: the sweep cannot list digitalocean");
    await scheduled();

    expect(ntfy.titles()).toContain("cloudlease: the sweep cannot list digitalocean");
  });
});
