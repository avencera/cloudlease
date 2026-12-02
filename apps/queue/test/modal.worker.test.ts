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

  it("refuses a pool that asks for a service worker", async () => {
    const profile = await modalProfile();
    const digest = await putProfile(profile);
    const fixture = await queueFixture({ units: 1 });
    const body = managedQueueBody(fixture, profile, digest, { service: { port: 8080 } });

    await expectRouteError(await call("POST", "/v1/managed-queues", ADMIN, body), 400, "invalid_request");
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
});
