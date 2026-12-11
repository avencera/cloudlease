import { runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeDigitalOcean } from "../../../tests/worker/test/fake-digitalocean";
import { FakeEc2 } from "./fake-ec2";
import { FakeGcp, GCP_PROJECT, GCP_VM_SA, type GcpInstance, gcpLabels } from "./fake-gcp";
import { FakeLatitude } from "./fake-latitude";
import { FakeNtfy } from "./fake-ntfy";
import { FakePhoenixNap } from "./fake-phoenixnap";
import {
  backdateMachine,
  call,
  CLIENT,
  createMachine,
  createRun,
  expectError,
  gateStub,
  HOUR,
  type LeaseView,
  MINUTE,
  permits,
  readLease,
  runBody,
  runStub,
  scheduled,
  settle,
} from "./support";

let gcp: FakeGcp;
let ntfy: FakeNtfy;

function onlyInstance(): GcpInstance {
  const all = [...gcp.instances.values()];
  expect(all).toHaveLength(1);
  return all[0] as GcpInstance;
}

function leaseFileOf(instance: GcpInstance): { token: string; heartbeat_ttl_secs: number } {
  const match = /cloudlease_write '\/etc\/cloudlease\/lease\.json' 0600 '([A-Za-z0-9+/=]+)'/.exec(
    instance.startupScript,
  );
  expect(match).not.toBeNull();
  return JSON.parse(atob(match?.[1] ?? ""));
}

describe("GCP Compute Engine machines in miniflare", () => {
  beforeEach(async () => {
    new FakeDigitalOcean().install();
    new FakePhoenixNap().install();
    new FakeLatitude().install();
    new FakeEc2().install();
    gcp = new FakeGcp();
    gcp.install();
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

  it("creates, renews, and deletes a GCP Spot VM with pinned network, VM SA, labels, and boot metadata", async () => {
    const run = await createRun({ class: "gcp-spot", name: "pool-gcp-spot" });
    const lease = await createMachine(run, "hb-gcp-spot-1");

    expect(lease.state).toBe("running");
    expect(Date.parse(lease.heartbeat_deadline_at) - Date.parse(lease.created_at)).toBe(8 * MINUTE);
    expect(await permits()).toEqual([expect.objectContaining({ ownerId: run.run_id, generation: 1, units: 2 })]);

    const instance = onlyInstance();
    expect(instance.zone).toBe("us-central1-a");
    expect(instance.machineType).toBe("n2-standard-4");
    expect(instance.provisioningModel).toBe("SPOT");
    const until = Math.floor(Date.parse(lease.hard_deadline_at) / 1000);
    expect(instance.labels).toEqual(gcpLabels(run.run_id, 1, until));
    expect(instance.body.networkInterfaces).toEqual([
      {
        network: `projects/${GCP_PROJECT}/global/networks/cloudlease-machines`,
        accessConfigs: [{ type: "ONE_TO_ONE_NAT", name: "External NAT" }],
      },
    ]);
    expect(instance.body.serviceAccounts).toEqual([{ email: GCP_VM_SA, scopes: [] }]);
    expect(instance.body.scheduling).toMatchObject({
      provisioningModel: "SPOT",
      automaticRestart: false,
      onHostMaintenance: "TERMINATE",
      instanceTerminationAction: "DELETE",
    });
    expect(instance.startupScript).toContain("/etc/cloudlease/machine.json");
    expect(instance.startupScript).toContain("Metadata-Flavor: Google");

    // renew with the lease token from startup-script
    const token = leaseFileOf(instance).token;
    const renewed = await call("POST", `/v1/leases/${lease.lease_id}/renew`, token, {});
    expect(renewed.status).toBe(200);
    expect((await renewed.json()) as { idle_hold_until: string | null }).toMatchObject({ idle_hold_until: null });

    // release deletes the VM and returns the permit
    const rel = await call("POST", `/v1/leases/${lease.lease_id}/release`, CLIENT, { reason: "done" });
    expect(rel.status).toBe(202);
    const gone = await settle(lease);
    expect(gone.state).toBe("released");
    expect(gcp.instances.size).toBe(0);
    expect(await permits()).toEqual([]);
  });

  it("creates a GCP On-Demand VM with STANDARD scheduling and maxRunDuration DELETE", async () => {
    const run = await createRun({ class: "gcp-od", name: "pool-gcp-od" });
    const lease = await createMachine(run, "hb-gcp-od-1");

    expect(lease.state).toBe("running");
    const instance = onlyInstance();
    expect(instance.machineType).toBe("e2-standard-4");
    expect(instance.provisioningModel).toBe("STANDARD");
    expect(instance.body.scheduling).toMatchObject({
      provisioningModel: "STANDARD",
      automaticRestart: false,
      onHostMaintenance: "TERMINATE",
      instanceTerminationAction: "DELETE",
    });
  });

  it("creates an immediate Flex-start GPU VM with local SSD, gVNIC, NO_RESERVATION, and 0s wait", async () => {
    const run = await createRun({ class: "gcp-flex", name: "pool-gcp-flex" });
    const lease = await createMachine(run, "hb-gcp-flex-1");

    expect(lease.state).toBe("running");
    const instance = onlyInstance();
    expect(instance.machineType).toBe("g2-standard-4");
    expect(instance.provisioningModel).toBe("FLEX_START");
    expect(instance.body.reservationAffinity).toEqual({ consumeReservationType: "NO_RESERVATION" });
    expect(instance.body.params).toEqual({ requestValidForDuration: { seconds: "0" } });
    expect(instance.body.networkInterfaces).toEqual([
      {
        network: `projects/${GCP_PROJECT}/global/networks/cloudlease-machines`,
        nicType: "GVNIC",
        accessConfigs: [{ type: "ONE_TO_ONE_NAT", name: "External NAT" }],
      },
    ]);
    const disks = instance.body.disks as Array<{ type: string; interface?: string }>;
    expect(disks).toHaveLength(2);
    expect(disks[1]).toMatchObject({ type: "SCRATCH", interface: "NVME" });
  });

  it("creates a queued Flex-start VM with extended boot grace and returns its PENDING instance", async () => {
    gcp.queuedZones.add("us-central1-a");
    const run = await createRun({ class: "gcp-flex-q", name: "pool-gcp-flex-q" });
    const lease = await createMachine(run, "hb-gcp-flex-q-1");

    // 8m default GCP boot grace + 10m queue window = 18m
    expect(Date.parse(lease.heartbeat_deadline_at) - Date.parse(lease.created_at)).toBe(18 * MINUTE);
    expect(lease.state).toBe("running");
    const instance = onlyInstance();
    expect(instance.status).toBe("PENDING");
    expect(instance.body.params).toEqual({ requestValidForDuration: { seconds: "600" } });
  }, 30_000);

  it("falls back across zones on stockout and frees the permit when every zone is out of stock", async () => {
    gcp.outOfStockZones.add("us-central1-a");
    const run = await createRun({ class: "gcp-spot", name: "pool-gcp-fallback" });
    const lease = await createMachine(run, "hb-gcp-fallback-1");

    expect(lease.state).toBe("running");
    const instance = onlyInstance();
    expect(instance.zone).toBe("us-east1-b");
    expect(gcp.inserts.map((entry) => entry.zone)).toEqual(["us-central1-a", "us-east1-b"]);

    // now both zones fail: first immediate HTTP 503, second async operation error
    gcp.asyncStockoutZones.add("us-east1-b");
    const out = await createMachine(run, "hb-gcp-out");
    expect(out.state).toBe("releasing");
    expect(out.release).toMatchObject({ reason: "create_failed", out_of_stock: true });
    // only the first machine holds a permit; the out-of-stock create returned its permit immediately
    expect(await permits()).toHaveLength(1);
  });

  it("ends a preempted GCP Spot VM as interrupted on its presence check", async () => {
    const run = await createRun({ class: "gcp-spot", name: "pool-gcp-preempt" });
    const lease: LeaseView = await createMachine(run, "hb-gcp-preempt-1");
    const instance = onlyInstance();

    // Compute Engine preempts and deletes the VM
    gcp.instances.delete(instance.id);
    await backdateMachine(lease, 3 * MINUTE);
    await runDurableObjectAlarm(runStub(run.run_id));

    const updated = await readLease(lease.lease_id);
    expect(updated.release).toMatchObject({ reason: "interrupted", by: "cloudlease" });
    const released = await settle(lease);
    expect(released.state).toBe("released");
    expect(await permits()).toEqual([]);
  });

  it("sweeps orphaned GCP instances and fails closed when aggregatedList reports unreachable zones", async () => {
    const past = Math.floor(Date.now() / 1000) - 60;
    const orphan = gcp.addInstance(
      "us-central1-a",
      "clm-0123456789abcdef",
      gcpLabels("run_000000000000000000000000", 1, past),
    );
    const foreign = gcp.addInstance("us-central1-a", "hand-built-vm", { env: "dev" });

    // unreachable zone fails inventory closed, so neither instance is deleted yet
    gcp.unreachables = ["zones/us-west4-a"];
    await scheduled();
    expect(gcp.instances.has(orphan)).toBe(true);
    expect(gcp.instances.has(foreign)).toBe(true);

    // once every zone answers, the orphan is deleted and the foreign VM is untouched
    gcp.unreachables = [];
    await scheduled();
    expect(gcp.instances.has(orphan)).toBe(false);
    expect(gcp.instances.has(foreign)).toBe(true);
  });

  it("refuses a Flex-start create when the remaining run deadline cannot fit queue plus minimum run time", async () => {
    const run = await createRun({
      class: "gcp-flex-q",
      name: "pool-gcp-short",
      deadline_at: new Date(Date.now() + 15 * MINUTE).toISOString(),
    });
    // 600s queue + 600s min flex run = 20m > 15m remaining
    await expectError(
      await call("POST", `/v1/runs/${run.run_id}/machines`, CLIENT, {
        request_id: crypto.randomUUID(),
        hostname: "hb-gcp-too-short",
        boot: { files: [], run: [["true"]] },
      }),
      409,
      "run_ended",
    );
    expect(gcp.inserts).toHaveLength(0);
    expect(await permits()).toEqual([]);
  });

  it("ends a stopped GCP VM as interrupted, deletes it, and releases its permit", async () => {
    const run = await createRun({ class: "gcp-od", name: "pool-gcp-maint" });
    const lease = await createMachine(run, "hb-gcp-maint");
    const instance = onlyInstance();
    const token = leaseFileOf(instance).token;
    // machine booted and renewed, so heartbeat is fresh
    const renew = await call("POST", `/v1/leases/${lease.lease_id}/renew`, token, {});
    expect(renew.status).toBe(200);

    // host maintenance stops the VM (TERMINATED), leaving its disks until deleted
    gcp.stop(instance.id);
    await backdateMachine(lease, 3 * MINUTE);
    await runDurableObjectAlarm(runStub(run.run_id));
    const released = await settle(lease);

    expect(released.state).toBe("released");
    expect(released.release).toMatchObject({ reason: "interrupted", by: "cloudlease" });
    expect(gcp.instances.has(instance.id)).toBe(false);
    expect(gcp.log.some((entry) => entry.startsWith(`DELETE `))).toBe(true);
    expect(await permits()).toEqual([]);
  });

  it("reports gcp on health and rejects runs on unknown classes", async () => {
    const response = await call("GET", "/v1/health", null);
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({ ok: true, gcp: true });
    await expectError(await call("POST", "/v1/runs", CLIENT, runBody({ class: "gcp-missing" })), 400, "unknown_class");
    expect(HOUR).toBe(3_600_000);
  });
});
