import { runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeDigitalOcean } from "../../../tests/worker/test/fake-digitalocean";
import { DEFAULT_SPOT_PRICE, FakeEc2, type Instance, instanceTags } from "./fake-ec2";
import { FakeGcp } from "./fake-gcp";
import { FakeLatitude } from "./fake-latitude";
import { FakeNtfy } from "./fake-ntfy";
import { FakePhoenixNap } from "./fake-phoenixnap";
import {
  backdateMachine,
  call,
  CLIENT,
  createMachine,
  createRun,
  editHolding,
  dollars,
  expectError,
  gateStub,
  generationOf,
  HOUR,
  type LeaseView,
  machineBody,
  micros,
  MINUTE,
  permits,
  readLease,
  readRun,
  runStub,
  scheduled,
  settle,
  spotBill,
} from "./support";

let ec2: FakeEc2;
let ntfy: FakeNtfy;

function instanceOf(hostname: string): Instance {
  const instance = ec2.named(hostname);
  expect(instance).toBeDefined();
  return instance as Instance;
}

// the lease file reaches the instance only inside its user data
function leaseFile(hostname: string): Record<string, unknown> {
  const match = /cloudlease_write '\/etc\/cloudlease\/lease\.json' 0600 '([A-Za-z0-9+/=]+)'/.exec(
    instanceOf(hostname).userData,
  );
  expect(match).not.toBeNull();
  return JSON.parse(atob(match?.[1] ?? ""));
}

function leaseToken(hostname: string): string {
  return leaseFile(hostname).token as string;
}

// every pool the spot class's requirements expand to, smallest and then by name, each in the
// zones' order
const ALL_POOLS = ["c7g.4xlarge@us-east-1a", "c7g.4xlarge@us-east-1b", "c8a.4xlarge@us-east-1a", "c8a.4xlarge@us-east-1b"];

async function alarmAt(runId: string): Promise<number | null> {
  return runInDurableObject(runStub(runId), (_instance, state) => state.storage.getAlarm());
}

// moves a failed price history read's retry into the past, as if its 10 minutes had passed
async function retryPricingNow(lease: LeaseView): Promise<void> {
  await runInDurableObject(runStub(lease.run_id), (_instance, state) => {
    const generation = generationOf(lease.lease_id);
    const row = state.storage.sql.exec("SELECT record FROM machines_requests WHERE generation = ?", generation).one();
    const record = JSON.parse(row.record as string);
    record.admission.aws_spot.pricing.retry_at = Date.now() - 1_000;
    state.storage.sql.exec("UPDATE machines_requests SET record = ? WHERE generation = ?", JSON.stringify(record), generation);
  });
}

async function spotRun(overrides: Record<string, unknown> = {}) {
  return createRun({ class: "spot", name: "pool-spot", ...overrides });
}

describe("AWS Spot machines in miniflare", () => {
  beforeEach(async () => {
    // the sweep lists the other providers too
    new FakeDigitalOcean().install();
    new FakePhoenixNap().install();
    new FakeLatitude().install();
    ec2 = new FakeEc2();
    ec2.install();
    new FakeGcp().install();
    ntfy = new FakeNtfy();
    ntfy.install();

    // permits of earlier tests' machines would count against the hourly cap
    await permits();
    await runInDurableObject(gateStub(), (_instance, state) => {
      state.storage.sql.exec("DELETE FROM cloudlease_permits");
    });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("launches a one-time Spot instance through one fleet over every pool, with its tags and boot data", async () => {
    const run = await spotRun();
    const lease = await createMachine(run, "hb-spot-1");

    // one call offers every type in every zone; the fake takes the first with capacity
    expect(ec2.fleets).toEqual([ALL_POOLS]);
    const instance = instanceOf("hb-spot-1");
    expect(instance).toMatchObject({
      instanceType: "c7g.4xlarge",
      zone: "us-east-1a",
      subnetId: "subnet-0123456789abcdef0",
      // a Graviton pool launches the arm64 image, with that image's root device
      imageId: "ami-0123456789abcdef1",
      // the security group comes from the pinned launch template version
      launchTemplate: "lt-0123456789abcdef0:3",
      rootDevice: "/dev/xvda",
      rootVolumeGib: 20,
      // a class that provisions no IOPS or throughput leaves gp3's baseline to EC2
      rootIops: null,
      rootThroughputMibps: null,
      rootEncrypted: true,
      httpTokens: "required",
      // terminated on interruption, so EC2 never relaunches a machine whose lease ended
      spotType: "one-time",
      interruptionBehavior: "terminate",
      allocationStrategy: "price-capacity-optimized",
      maxPrice: "0.022",
    });
    const until = Math.floor(Date.parse(lease.hard_deadline_at) / 1000);
    // EC2 adds its own launch template and fleet tags after the ones the Worker sent
    expect(instance.tags.filter((tag) => !tag.key.startsWith("aws:"))).toEqual([...instanceTags(run.run_id, 1, until), { key: "Name", value: "hb-spot-1" }]);
    expect(instance.tags.map((tag) => tag.key)).toContain("aws:ec2:fleet-id");
    // a fleet cannot tag the Spot request it opens
    expect(ec2.spotRequests.get(instance.spotRequestId ?? "")?.tags).toEqual([]);
    expect(instance.userData).toMatch(/^#!\/bin\/sh\n/);
    // the machine records the type, zone and architecture EC2 chose from instance metadata
    expect(instance.userData).toContain("/etc/cloudlease/machine.json");
    expect(instance.userData).toContain("placement/availability-zone");
    expect(leaseToken("hb-spot-1")).toMatch(/^cll_[0-9a-f]{64}$/);
    // EC2 gives no notice the Worker relays: the presence check ends an interrupted lease
    expect(leaseFile("hb-spot-1")).not.toHaveProperty("interruption_notice");

    // an 8 minute boot grace, a 3 cent permit, and a wake to check the instance after 2 minutes
    expect(lease.state).toBe("running");
    expect(Date.parse(lease.heartbeat_deadline_at) - Date.parse(lease.created_at)).toBe(8 * MINUTE);
    expect(await permits()).toEqual([expect.objectContaining({ ownerId: run.run_id, generation: 1, units: 3 })]);
    const wake = await alarmAt(run.run_id);
    expect(wake).not.toBeNull();
    expect((wake ?? 0) - Date.parse(lease.created_at)).toBeLessThanOrEqual(2 * MINUTE + 5_000);
  });

  it("launches in the first pool with capacity, and fails the create when every pool refuses", async () => {
    ec2.noCapacity.add("c7g.4xlarge@us-east-1a");
    ec2.noCapacity.add("c7g.4xlarge@us-east-1b");
    const run = await spotRun();

    await createMachine(run, "hb-spot-capacity-1");
    // an x86 pool launches the x86_64 image
    expect(instanceOf("hb-spot-capacity-1")).toMatchObject({
      instanceType: "c8a.4xlarge",
      zone: "us-east-1a",
      imageId: "ami-0123456789abcdef0",
      rootDevice: "/dev/sda1",
    });
    // one fleet, not one launch per pool
    expect(ec2.launches()).toHaveLength(1);

    ec2.noCapacity.add("c8a.4xlarge");
    const response = await call("POST", `/v1/runs/${run.run_id}/machines`, CLIENT, machineBody("hb-spot-capacity-2"));
    expect(response.status).toBe(201);
    const failed = (await response.json()) as LeaseView;
    // a capacity refusal is a failed create, marked out of stock: nothing was created
    expect(failed.release).toMatchObject({ reason: "create_failed", by: "cloudlease", out_of_stock: true });
    expect(ec2.named("hb-spot-capacity-2")).toBeUndefined();
    expect(ec2.launches()).toHaveLength(2);
    expect(ntfy.titles()).toEqual(["cloudlease: machine create failed in run pool-spot"]);
    expect(ntfy.sent[0]?.body).toContain(
      "no Spot capacity under the price cap for c7g.4xlarge in us-east-1a, c7g.4xlarge in us-east-1b, c8a.4xlarge in us-east-1a, c8a.4xlarge in us-east-1b",
    );

    // EC2 launched nothing, so the refused create's permit is back at once
    const held = (await permits()).filter((permit) => permit.ownerId === run.run_id).map((permit) => permit.generation);
    expect(held).toEqual([1]);
  });

  it("renews, and terminates a released instance and confirms it gone", async () => {
    const run = await spotRun();
    const lease = await createMachine(run, "hb-spot-release");
    const token = leaseToken("hb-spot-release");
    const id = instanceOf("hb-spot-release").id;

    expect((await call("POST", `/v1/leases/${lease.lease_id}/renew`, token, {})).status).toBe(200);
    expect((await call("POST", `/v1/leases/${lease.lease_id}/release`, token, { reason: "done" })).status).toBe(202);

    const released = await settle(lease);
    expect(released.state).toBe("released");
    expect(released.release).toMatchObject({ reason: "done", by: "machine" });
    expect(ec2.terminationsOf(id)).toHaveLength(1);
    expect(ec2.instances.get(id)?.state).toBe("terminated");
    expect(await permits()).toEqual([]);
  });

  it("terminates an instance whose heartbeat lapsed", async () => {
    const run = await spotRun();
    const lease = await createMachine(run, "hb-spot-lapse");
    const id = instanceOf("hb-spot-lapse").id;

    await editHolding(lease, (holding) => {
      holding.state.lease.heartbeatDueAt = Date.now() - 1_000;
    });
    const released = await settle(lease);

    expect(released.state).toBe("released");
    expect(released.release).toMatchObject({ reason: "heartbeat_lapsed", by: "cloudlease" });
    expect(ec2.terminationsOf(id)).toHaveLength(1);
    expect(ec2.instances.get(id)?.state).toBe("terminated");
  });

  it("terminates an instance at its hard deadline", async () => {
    const run = await spotRun();
    const lease = await createMachine(run, "hb-spot-deadline");
    const id = instanceOf("hb-spot-deadline").id;

    await editHolding(lease, (holding) => {
      const now = Date.now();
      holding.state.lease.startedAt = now - 3_000;
      holding.state.lease.lastHeartbeatAt = now - 3_000;
      holding.state.lease.heartbeatDueAt = now - 2_000;
      holding.state.lease.hardDeadline = now - 1_000;
    });
    const released = await settle(lease);

    expect(released.release).toMatchObject({ reason: "hard_deadline", by: "cloudlease" });
    expect(released.state).toBe("released");
    expect(ec2.instances.get(id)?.state).toBe("terminated");
  });

  it("ends the lease of an interrupted instance as interrupted and returns its permit", async () => {
    const run = await spotRun();
    const lease = await createMachine(run, "hb-spot-interrupt");
    const token = leaseToken("hb-spot-interrupt");
    const id = instanceOf("hb-spot-interrupt").id;
    ec2.interrupt(id);

    // inside the first two minutes a missing instance may only be EC2's eventual consistency
    await runDurableObjectAlarm(runStub(run.run_id));
    expect((await readLease(lease.lease_id)).state).toBe("running");

    await backdateMachine(lease, 3 * MINUTE);
    await runDurableObjectAlarm(runStub(run.run_id));
    const released = await settle(lease);

    expect(released.state).toBe("released");
    expect(released.release).toMatchObject({ reason: "interrupted", by: "cloudlease" });
    expect(released.gone_at).not.toBeNull();
    // EC2 already terminated it and closed its one-time request, so nothing is sent
    expect(ec2.terminationsOf(id)).toEqual([]);
    expect(ec2.log.filter((entry) => entry.startsWith("CancelSpotInstanceRequests"))).toEqual([]);
    expect(await permits()).toEqual([]);
    // the machine's own token stops working with the lease
    await expectError(await call("POST", `/v1/leases/${lease.lease_id}/renew`, token, {}), 410, "lease_ended");
  });

  it("keeps the reason of a release that lands while a presence check is in flight", async () => {
    const run = await spotRun();
    const lease = await createMachine(run, "hb-spot-race");
    const token = leaseToken("hb-spot-race");
    const id = instanceOf("hb-spot-race").id;
    await backdateMachine(lease, 3 * MINUTE);

    // the machine finishes and releases its lease, and EC2 terminates the instance, while the
    // alarm waits on its DescribeInstances
    let release: Response | undefined;
    ec2.beforeAnswer = async (action) => {
      expect(action).toBe("DescribeInstances");
      release = await call("POST", `/v1/leases/${lease.lease_id}/release`, token, { reason: "done" });
      ec2.interrupt(id);
    };
    await runDurableObjectAlarm(runStub(run.run_id));
    expect(release?.status).toBe(202);

    const released = await settle(lease);
    expect(released.release).toMatchObject({ reason: "done", by: "machine" });
    expect(await permits()).toEqual([]);
  });

  it("keeps a running instance's lease across presence checks", async () => {
    const run = await spotRun();
    const lease = await createMachine(run, "hb-spot-present");

    await backdateMachine(lease, 3 * MINUTE);
    await runDurableObjectAlarm(runStub(run.run_id));

    expect((await readLease(lease.lease_id)).state).toBe("running");
    expect(ec2.log).toContain(`DescribeInstances ${instanceOf("hb-spot-present").id}`);
    // the next check is at the next whole minute
    const wake = (await alarmAt(run.run_id)) ?? 0;
    expect(wake % MINUTE).toBe(0);
    expect(wake - Date.now()).toBeGreaterThan(0);
    expect(wake - Date.now()).toBeLessThanOrEqual(MINUTE);
  });

  it("sweeps an unclaimed instance past its ceiling and keeps a claimed one", async () => {
    const run = await spotRun();
    await createMachine(run, "hb-spot-sweep");
    const claimed = instanceOf("hb-spot-sweep").id;
    const past = Math.floor(Date.now() / 1000) - 10;
    const ghost = ec2.addInstance([...instanceTags("run_000000000000000000000000", 1, past), { key: "Name", value: "ghost" }]);
    // a near miss is never managed, so it is reported but left alone
    const foreign = ec2.addInstance([
      { key: "clm-managed", value: "true" },
      { key: "clm-owner", value: run.run_id },
    ]);
    // another app's instance is not listed at all
    const rembuild = ec2.addInstance(instanceTags("prj_1", 1, past, "rb"));

    await scheduled();

    expect(ec2.terminationsOf(ghost)).toHaveLength(1);
    expect(ec2.instances.get(ghost)?.state).toBe("terminated");
    expect(ec2.instances.get(claimed)?.state).toBe("pending");
    expect(ec2.instances.get(foreign)?.state).toBe("running");
    expect(ec2.instances.get(rembuild)?.state).toBe("running");
    expect(ntfy.titles()).toContain("cloudlease: sweep deleted 1 orphaned resources");
  });

  it("bills per second with a 60 second minimum: half an hour costs half an hour", async () => {
    // a 2 cent cap holds about 40 minutes of a $0.03 instance
    const run = await spotRun({ spend_cap_cents: 2 });
    const lease = await createMachine(run, "hb-spot-spend-1");

    // after 30 minutes the instance has cost $0.015, so another fits; billed by the
    // started hour it would already have cost $0.03
    await backdateMachine(lease, 30 * MINUTE);
    await createMachine(run, "hb-spot-spend-2");

    // at 42 minutes it has cost $0.021, past the cap with the second's minute
    await backdateMachine(lease, 12 * MINUTE);
    await expectError(
      await call("POST", `/v1/runs/${run.run_id}/machines`, CLIENT, machineBody("hb-spot-spend-3")),
      429,
      "spend_cap_reached",
    );
    expect(ec2.launches()).toHaveLength(2);
  });

  it("refuses a machine its run cannot keep for its minimum runtime, before buying it", async () => {
    // a 2 hour run whose 2 cent cap holds about 40 minutes of a $0.03 instance
    const run = await spotRun({ spend_cap_cents: 2 });
    const create = (hostname: string, minutes: number) =>
      call("POST", `/v1/runs/${run.run_id}/machines`, CLIENT, { ...machineBody(hostname), min_runtime_secs: minutes * 60 });

    // 8 minutes to boot and 2 hours to work outlast the run's deadline
    await expectError(await create("hb-spot-short-1", 120), 409, "run_ended");
    // 8 to boot, 30 to work and 5 to tear down cost 2.15 cents
    await expectError(await create("hb-spot-short-2", 30), 429, "spend_cap_reached");
    expect(ec2.launches()).toEqual([]);
    expect(await permits()).toEqual([]);

    // 20 minutes of work fit both
    const fits = await create("hb-spot-short-3", 20);
    expect(fits.status).toBe(201);
    expect(ec2.launches()).toHaveLength(1);
  });

  it("checks a create's minimum runtime again once the gate answers", async () => {
    const run = await spotRun({ spend_cap_cents: 2 });
    let openGate!: () => void;
    const gateClosed = new Promise<void>((resolve) => {
      openGate = resolve;
    });
    const stall = runInDurableObject(gateStub(), (_instance, state) => state.blockConcurrencyWhile(() => gateClosed));

    // each 20 minute need fits the cap while the other is only pending, but not both live
    const creates = ["hb-spot-race-1", "hb-spot-race-2"].map((hostname) =>
      call("POST", `/v1/runs/${run.run_id}/machines`, CLIENT, { ...machineBody(hostname), min_runtime_secs: 20 * 60 }),
    );
    await vi.waitUntil(
      () =>
        runInDurableObject(runStub(run.run_id), (_instance, state) => {
          return state.storage.sql.exec("SELECT generation FROM machines_requests").toArray().length === 2;
        }),
      { timeout: 5_000, interval: 20 },
    );
    openGate();
    await stall;

    const statuses = await Promise.all(creates.map(async (create) => (await create).status));
    expect(statuses.sort()).toEqual([201, 429]);
    expect(ec2.launches()).toHaveLength(1);
    // the refused create gave its permit back and left no pending record
    expect(await permits()).toHaveLength(1);
    expect(
      await runInDurableObject(runStub(run.run_id), (_instance, state) =>
        state.storage.sql.exec("SELECT generation FROM machines_requests").toArray(),
      ),
    ).toHaveLength(1);
  }, 20_000);

  it("refuses boot data that fits a droplet but not EC2's 16 KiB of user data", async () => {
    const run = await spotRun();
    // about 17 KB of script, which a DigitalOcean class takes
    const body = { ...machineBody("hb-spot-big"), boot: { files: [], run: [["x".repeat(17_000)]] } };

    await expectError(await call("POST", `/v1/runs/${run.run_id}/machines`, CLIENT, body), 400, "invalid_boot");
    expect(ec2.launches()).toEqual([]);
    expect(await permits()).toEqual([]);
  });

  it("prepares scratch and Rust before the client's commands when the boot asks", async () => {
    const run = await spotRun();
    const base = machineBody("hb-spot-prep");
    const body = { ...base, boot: { ...base.boot, prepare: { scratch: true, toolchain: "rust" } } };
    const response = await call("POST", `/v1/runs/${run.run_id}/machines`, CLIENT, body);
    expect(response.status).toBe(201);

    const userData = instanceOf("hb-spot-prep").userData;
    const at = (needle: string) => {
      const index = userData.indexOf(needle);
      expect(index, needle).toBeGreaterThan(-1);
      return index;
    };
    // the helpers come from cloudlease, after the machine report and before the client's files
    expect(at("/etc/cloudlease/machine.json")).toBeLessThan(at("cat >'/usr/local/sbin/cloudlease-scratch'"));
    expect(at("'/usr/local/sbin/cloudlease-scratch' '/scratch'")).toBeLessThan(
      at("'/usr/local/sbin/cloudlease-toolchain' rust"),
    );
    expect(at("'/usr/local/sbin/cloudlease-toolchain' rust")).toBeLessThan(at("'/etc/homebased/agent.toml'"));
    expect(userData).toContain("https://sh.rustup.rs");

    // a toolchain cloudlease does not ship is refused before anything launches
    const unknown = { ...base, request_id: crypto.randomUUID(), hostname: "hb-spot-prep-2" };
    const refused = { ...unknown, boot: { ...base.boot, prepare: { toolchain: "go" } } };
    await expectError(await call("POST", `/v1/runs/${run.run_id}/machines`, CLIENT, refused), 400, "invalid_request");
    expect(ec2.launches()).toHaveLength(1);
  });

  it("prices a released instance from EC2's price history, each instance hour at the price it started at", async () => {
    const run = await spotRun();
    const lease = await createMachine(run, "hb-spot-cost");
    // the create answers without waiting on a price read; the next alarm reads the pool's
    // live price, and a running machine then shows an estimate
    expect(ec2.spotPriceReads()).toEqual([]);
    expect((await readLease(lease.lease_id)).spot).not.toHaveProperty("actual_cost_usd");
    await runDurableObjectAlarm(runStub(run.run_id));
    const launched = await readLease(lease.lease_id);
    expect(launched.spot).toMatchObject({
      instance_type: "c7g.4xlarge",
      availability_zone: "us-east-1a",
      spot_price_per_hour_usd: DEFAULT_SPOT_PRICE,
      // 20 GiB of gp3 and a public IPv4 address
      overhead_per_hour_usd: "0.007381",
      finalized: false,
    });
    expect(launched.spot?.actual_cost_usd).toBeDefined();
    expect(ec2.spotPriceReads()).toEqual(["DescribeSpotPriceHistory c7g.4xlarge@us-east-1a"]);

    await backdateMachine(lease, 90 * MINUTE);
    const from = Date.parse((await readLease(lease.lease_id)).created_at);
    // the first hour starts at 1 cent and the second at 2, though the price fell again
    // before the instance was gone; three prices make the Worker read two pages
    ec2.spotPrices.push(
      { instanceType: "c7g.4xlarge", zone: "us-east-1a", at: from - 2 * HOUR, price: "0.010000" },
      { instanceType: "c7g.4xlarge", zone: "us-east-1a", at: from + 30 * MINUTE, price: "0.020000" },
      { instanceType: "c7g.4xlarge", zone: "us-east-1a", at: from + 70 * MINUTE, price: "0.012000" },
    );
    const token = leaseToken("hb-spot-cost");
    expect((await call("POST", `/v1/leases/${lease.lease_id}/release`, token, { reason: "done" })).status).toBe(202);
    await settle(lease);
    const released = await vi.waitUntil(
      async () => {
        const current = await readLease(lease.lease_id);
        return current.spot?.finalized === true ? current : undefined;
      },
      { timeout: 5_000, interval: 20 },
    );

    const to = Date.parse(released.gone_at ?? "");
    const priceAt = (at: number) => (at < from + 30 * MINUTE ? 10_000 : 20_000);
    expect(released.spot?.actual_cost_usd).toBe(dollars(spotBill(from, to, priceAt, 7_381)));
    // a launch read and the two pages of the final one
    expect(ec2.spotPriceReads()).toHaveLength(3);

    const view = await readRun(run.run_id);
    expect(view.actual_cost_usd).toBe(released.spot?.actual_cost_usd);
    expect(view.actual_cost_final).toBe(true);
    // the ceiling the spend cap holds is the price cap, never less than what EC2 bills
    expect(micros(view.accrued_usd)).toBeGreaterThan(micros(view.actual_cost_usd ?? ""));
  });

  it("bills only the overhead of an instance EC2 interrupts in its first hour", async () => {
    const run = await spotRun();
    const lease = await createMachine(run, "hb-spot-free");
    ec2.interrupt(instanceOf("hb-spot-free").id);
    await backdateMachine(lease, 3 * MINUTE);
    await runDurableObjectAlarm(runStub(run.run_id));
    await settle(lease);

    const released = await vi.waitUntil(
      async () => {
        const current = await readLease(lease.lease_id);
        return current.spot?.finalized === true ? current : undefined;
      },
      { timeout: 5_000, interval: 20 },
    );
    expect(released.release).toMatchObject({ reason: "interrupted" });
    const from = Date.parse(released.created_at);
    const to = Date.parse(released.gone_at ?? "");
    expect(released.spot?.actual_cost_usd).toBe(dollars(spotBill(from, to, () => 15_000, 7_381, true)));
  });

  it("launches, releases and returns permits when price history is refused, and claims no actual cost", async () => {
    const run = await spotRun();
    const priced = await createMachine(run, "hb-spot-priced");
    await runDurableObjectAlarm(runStub(run.run_id));
    expect((await readLease(priced.lease_id)).spot?.actual_cost_usd).toBeDefined();

    // a role without ec2:DescribeSpotPriceHistory
    ec2.refuseSpotPrices = true;
    const unpriced = await createMachine(run, "hb-spot-unpriced");
    expect(unpriced.state).toBe("running");
    await runDurableObjectAlarm(runStub(run.run_id));
    const view = await readLease(unpriced.lease_id);
    expect(view.spot).toEqual({
      instance_type: "c7g.4xlarge",
      availability_zone: "us-east-1a",
      overhead_per_hour_usd: "0.007381",
      finalized: false,
    });
    // one machine of unknown cost leaves the run's actual cost unknown, never a partial sum
    const open = await readRun(run.run_id);
    expect(open.actual_cost_usd).toBeUndefined();
    expect(open.actual_cost_final).toBeUndefined();
    expect(micros(open.accrued_usd)).toBeGreaterThan(0);

    const token = leaseToken("hb-spot-unpriced");
    expect((await call("POST", `/v1/leases/${unpriced.lease_id}/release`, token, { reason: "done" })).status).toBe(202);
    const released = await settle(unpriced);
    expect(released.state).toBe("released");
    expect(ec2.instances.get(instanceOf("hb-spot-unpriced").id)?.state).toBe("terminated");
    expect((await permits()).map((permit) => permit.generation)).toEqual([1]);
    expect(released.spot?.actual_cost_usd).toBeUndefined();
    expect(released.spot?.finalized).toBe(false);

    // a refusal is final: later passes do not ask again
    const reads = ec2.spotPriceReads().length;
    await runDurableObjectAlarm(runStub(run.run_id));
    expect(ec2.spotPriceReads()).toHaveLength(reads);
    expect((await readRun(run.run_id)).actual_cost_usd).toBeUndefined();
  });

  it("keeps the launch price as an estimate while a failing price history read retries", async () => {
    const run = await spotRun();
    const lease = await createMachine(run, "hb-spot-retry");
    await runDurableObjectAlarm(runStub(run.run_id));
    expect((await readLease(lease.lease_id)).spot?.spot_price_per_hour_usd).toBe(DEFAULT_SPOT_PRICE);
    ec2.failSpotPrices = true;
    const token = leaseToken("hb-spot-retry");
    expect((await call("POST", `/v1/leases/${lease.lease_id}/release`, token, { reason: "done" })).status).toBe(202);
    const released = await settle(lease);

    expect(released.state).toBe("released");
    expect(await permits()).toEqual([]);
    expect(released.spot?.finalized).toBe(false);
    const from = Date.parse(released.created_at);
    const to = Date.parse(released.gone_at ?? "");
    expect(released.spot?.actual_cost_usd).toBe(dollars(spotBill(from, to, () => 15_000, 7_381)));
    expect((await readRun(run.run_id)).actual_cost_final).toBe(false);
    // the first read after the release fails, and the run object wakes to retry 10 minutes on
    await vi.waitUntil(
      async () => {
        await runDurableObjectAlarm(runStub(run.run_id));
        return ec2.spotPriceReads().length >= 2;
      },
      { timeout: 5_000, interval: 20 },
    );
    const wake = (await alarmAt(run.run_id)) ?? 0;
    expect(wake - Date.now()).toBeGreaterThan(9 * MINUTE);
    expect(wake - Date.now()).toBeLessThanOrEqual(10 * MINUTE);
    // a pass before then does not read again
    const reads = ec2.spotPriceReads().length;
    await runDurableObjectAlarm(runStub(run.run_id));
    expect(ec2.spotPriceReads()).toHaveLength(reads);
    expect((await readLease(lease.lease_id)).spot).toMatchObject({ finalized: false, actual_cost_usd: released.spot?.actual_cost_usd });

    ec2.failSpotPrices = false;
    await retryPricingNow(lease);
    await runDurableObjectAlarm(runStub(run.run_id));
    expect(ec2.spotPriceReads()).toHaveLength(reads + 1);
    const settled = await readLease(lease.lease_id);
    expect(settled.spot?.finalized).toBe(true);
    expect(settled.spot?.actual_cost_usd).toBe(released.spot?.actual_cost_usd);
    expect((await readRun(run.run_id)).actual_cost_final).toBe(true);
  });

  it("reads a machine's launch price before retrying an older machine whose read failed", async () => {
    const run = await spotRun();
    const older = await createMachine(run, "hb-spot-turn-1");
    ec2.failSpotPrices = true;
    await runDurableObjectAlarm(runStub(run.run_id));
    expect(ec2.spotPriceReads()).toHaveLength(1);
    ec2.failSpotPrices = false;

    const newer = await createMachine(run, "hb-spot-turn-2");
    await retryPricingNow(older);
    // both are due and a pass reads one price: the machine never read goes first
    await runDurableObjectAlarm(runStub(run.run_id));
    expect(ec2.spotPriceReads()).toHaveLength(2);
    expect((await readLease(newer.lease_id)).spot?.spot_price_per_hour_usd).toBe(DEFAULT_SPOT_PRICE);
    expect((await readLease(older.lease_id)).spot?.spot_price_per_hour_usd).toBeUndefined();

    await runDurableObjectAlarm(runStub(run.run_id));
    expect(ec2.spotPriceReads()).toHaveLength(3);
    expect((await readLease(older.lease_id)).spot?.spot_price_per_hour_usd).toBe(DEFAULT_SPOT_PRICE);
  });

  it("reports aws on health", async () => {
    const response = await call("GET", "/v1/health", null);
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({ ok: true, aws: true });
  });
});
