import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeModal } from "./fake-modal";
import {
  ADMIN,
  type Bootstrapped,
  bootstrap,
  call,
  createManagedQueue,
  drainOpenPools,
  drainQueue,
  expectRouteError,
  json,
  managedQueueBody,
  modalProfile,
  putProfile,
  queueFixture,
  reconcileUntil,
  stateOf,
} from "./support";

let modal: FakeModal;

describe("managed Modal pools through the command-only adapter in miniflare", () => {
  beforeEach(() => {
    modal = new FakeModal();
    modal.install();
  });

  afterEach(async () => {
    await drainOpenPools();
    vi.unstubAllGlobals();
  });

  it("refuses a pool that asks for a service worker or a spend cap it cannot meter", async () => {
    const profile = await modalProfile();
    const digest = await putProfile(profile);
    const fixture = await queueFixture({ units: 1 });
    const service = managedQueueBody(fixture, profile, digest, { service: { port: 8080 } });
    await expectRouteError(await call("POST", "/v1/managed-queues", ADMIN, service), 400, "invalid_request");

    // only Vast.ai workers are metered, so a cap on a Modal pool would limit nothing
    const capped = managedQueueBody(fixture, profile, digest, { spend_cap_cents: 500 });
    const refused = await call("POST", "/v1/managed-queues", ADMIN, capped);
    await expectRouteError(refused.clone(), 400, "invalid_request");
    expect(await refused.text()).toContain("spend_cap_cents applies only to Vast.ai pools");
    expect(modal.calls).toEqual([]);
  });

  it("ensures, inspects, terminates and proves a sandbox gone, passing secret names only", async () => {
    const profile = await modalProfile();
    const queue = await createManagedQueue(profile, await putProfile(profile));

    const launched = await reconcileUntil(
      queue.poolId,
      (status) => stateOf(status) === "launching" && typeof status.workers[0]?.lifecycle.provider_resource_id === "string",
    );
    const ensure = modal.calls.find((call) => call.operation === "ensure_worker");
    expect(ensure?.authorization).toBe("Bearer test-modal-adapter-token");
    expect(ensure?.body).toMatchObject({
      pool: { pool_id: queue.poolId, queue_id: queue.queueId, service: null },
      profile: { allowed_secrets: ["HF_TOKEN"], registry_auth_secret: "GHCR" },
      bootstrap_url: "https://queue.test/v1/work/bootstrap",
      bootstrap_claims: { worker_id: launched.workers[0]?.worker_id, queue_id: queue.queueId },
    });
    // the adapter resolves the names on Modal's side; no value leaves the Worker
    const sent = JSON.stringify(modal.calls);
    expect(sent).not.toContain("hf-secret-never-sent");
    expect(sent).not.toContain("ghcr-pull-token");

    const worker = await json<Bootstrapped>(await bootstrap(queue.queueId, String(ensure?.body.bootstrap_token)));
    expect(worker.worker_id).toBe(launched.workers[0]?.worker_id);
    // once the worker has bootstrapped, an inspection that finds the sandbox running makes it
    // active
    const active = await reconcileUntil(queue.poolId, (status) => stateOf(status) === "active");
    expect(active.workers[0]?.lifecycle.provider_resource_id).toBe(launched.workers[0]?.lifecycle.provider_resource_id);
    expect(await drainQueue(worker)).toBe(1);

    const absent = await reconcileUntil(queue.poolId, (status) => status.exact_absence_proved);
    expect(stateOf(absent)).toBe("absent");
    expect(absent.workers[0]?.lifecycle.proof).toMatchObject({
      provider_resource_id: launched.workers[0]?.lifecycle.provider_resource_id,
      evidence_digest: "e".repeat(64),
    });
    const operations = modal.operations();
    expect(operations[0]).toBe("ensure_worker");
    expect(operations.slice(-2)).toEqual(["terminate_worker", "prove_absence"]);
    expect(new Set(operations)).toEqual(new Set(["ensure_worker", "inspect_worker", "terminate_worker", "prove_absence"]));
    expect([...modal.sandboxes.values()].map((sandbox) => sandbox.state)).toEqual(["absent"]);
  });

  it("relaunches under a new launch a slot whose create failed before Modal accepted it", async () => {
    const profile = await modalProfile();
    const queue = await createManagedQueue(profile, await putProfile(profile));
    modal.ensureRefusals = [503];

    const relaunched = await reconcileUntil(
      queue.poolId,
      (status) => stateOf(status) === "launching" && typeof status.workers[0]?.lifecycle.provider_resource_id === "string",
    );
    expect(relaunched.draining).toBe(false);
    const launches = modal.calls
      .filter((call) => call.operation === "ensure_worker")
      .map((call) => (call.body.bootstrap_claims as { launch_id: string }).launch_id);
    expect(launches).toHaveLength(2);
    expect(launches[1]).not.toBe(launches[0]);
    // the fenced launch was looked up by name and proven absent rather than ensured again
    expect(modal.operations().slice(0, 4)).toEqual(["ensure_worker", "inspect_worker", "prove_absence", "ensure_worker"]);
    expect(modal.calls[2]?.body.target).toMatchObject({ launch_id: launches[0], provider_resource_id: null });
    expect([...modal.sandboxes.values()].map((sandbox) => sandbox.launchId)).toEqual([launches[1]]);
  });

  it("keeps a sandbox whose create lands between the lookup and the absence proof", async () => {
    const profile = await modalProfile();
    const queue = await createManagedQueue(profile, await putProfile(profile));
    modal.ensureRefusals = [503];
    const launchId = (await reconcileUntil(queue.poolId, (status) => status.workers[0]?.launch_id !== undefined))
      .workers[0]?.launch_id;
    modal.lateCreates.add(String(launchId));

    const kept = await reconcileUntil(
      queue.poolId,
      (status) => stateOf(status) === "launching" && typeof status.workers[0]?.lifecycle.provider_resource_id === "string",
    );
    expect(kept.draining).toBe(false);
    expect(kept.workers[0]?.launch_id).toBe(launchId);
    expect(kept.workers[0]?.lifecycle.provider_resource_id).toBe(`sb-${launchId}`);
    // the refused proof sends the slot back to a lookup, which finds the late sandbox
    expect(modal.operations()).toEqual(["ensure_worker", "inspect_worker", "prove_absence", "inspect_worker"]);
    expect([...modal.sandboxes.values()].map((sandbox) => sandbox.state)).toEqual(["active"]);
  });

  it("finds and terminates a sandbox whose create was refused after Modal accepted it", async () => {
    const profile = await modalProfile();
    const queue = await createManagedQueue(profile, await putProfile(profile));
    modal.ensureFailures = [409];

    // the refusal stops the pool with the slot holding no resource id
    const failed = await reconcileUntil(queue.poolId, (status) => status.draining);
    expect(failed.workers[0]?.lifecycle).toMatchObject({ state: "failed", provider_resource_id: null });
    expect(modal.sandboxes.size).toBe(1);

    // draining looks the sandbox up by name instead of asking straight for an absence proof
    const absent = await reconcileUntil(queue.poolId, (status) => status.exact_absence_proved);
    expect(stateOf(absent)).toBe("absent");
    expect([...modal.sandboxes.values()].map((sandbox) => sandbox.state)).toEqual(["absent"]);
    expect(modal.operations()).toEqual(["ensure_worker", "inspect_worker", "terminate_worker", "prove_absence"]);
  });
});
