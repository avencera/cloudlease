import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeNtfy } from "../../machines/test/fake-ntfy";
import { FakeVast, vastLabel } from "./fake-vast";
import {
  ADMIN,
  backdateGenerations,
  type Bootstrapped,
  bootstrap,
  call,
  claim,
  clearPermits,
  createManagedQueue,
  drainOpenPools,
  drainQueue,
  expectRouteError,
  generations,
  IMAGE_DIGEST,
  json,
  type ManagedQueue,
  OPERATOR,
  permits,
  poolStatus,
  type PoolStatus,
  putProfile,
  reconcileUntil,
  skipLaunchBackoff,
  stateOf,
  vastProfile,
} from "./support";

let vast: FakeVast;
let ntfy: FakeNtfy;

const BOOTSTRAP_ENV = [
  "CLOUDECK_BOOTSTRAP_URL",
  "CLOUDECK_BOOTSTRAP_TOKEN",
  "CLOUDECK_WORK_QUEUE_ID",
  "CLOUDECK_WORKER_ID",
];

function launched(status: PoolStatus): boolean {
  return stateOf(status) === "launching" && typeof status.workers[0]?.lifecycle.provider_resource_id === "string";
}

function instanceOf(status: PoolStatus): number {
  return Number(status.workers[0]?.lifecycle.provider_resource_id);
}

// the environment the last create handed the instance
function bootEnv(): Record<string, string> {
  const create = vast.creates.at(-1);
  expect(create).toBeDefined();
  return create?.body.env as Record<string, string>;
}

async function bootstrapLatest(queue: ManagedQueue): Promise<Bootstrapped> {
  const boot = bootEnv();
  return json<Bootstrapped>(await bootstrap(queue.queueId, boot.CLOUDECK_BOOTSTRAP_TOKEN ?? ""));
}

async function launchVastPool(pool: Record<string, unknown> = {}) {
  const profile = await vastProfile();
  const digest = await putProfile(profile);
  const queue = await createManagedQueue(profile, digest, pool);
  const status = await reconcileUntil(queue.poolId, launched);
  return { profile, queue, status };
}

describe("managed Vast.ai pools in miniflare", () => {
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
    // priority 5 sounds the alarm of a Superalert Mac following the topic
    expect(ntfy.sent.map((alert) => alert.priority).filter((priority) => !["3", "4"].includes(priority))).toEqual([]);
  });

  it("stores a Vast.ai profile only without worker secrets", async () => {
    const profile = await vastProfile();
    expect(await putProfile(profile)).toMatch(/^[0-9a-f]{64}$/);

    const leaky = await vastProfile({ allowed_secrets: ["HF_TOKEN"] });
    await expectRouteError(await call("POST", "/v1/worker-profiles", ADMIN, leaky), 400, "invalid_request");
    await expectRouteError(await call("POST", "/v1/worker-profiles", OPERATOR, profile), 401, "unauthorized");

    const listed = await json<{ profiles: Array<{ profile: { profile_id: string } }> }>(
      await call("GET", "/v1/worker-profiles", OPERATOR),
    );
    const ids = listed.profiles.map((stored) => stored.profile.profile_id);
    expect(ids).toContain(profile.profile_id);
    expect(ids).not.toContain(leaky.profile_id);
  });

  it("launches a worker, bootstraps it once, and proves its instance gone", async () => {
    const { queue, status } = await launchVastPool();
    const instance = instanceOf(status);

    // the five-tag label, the pinned image, the pull-only login and the bootstrap alone
    expect(vast.creates).toHaveLength(1);
    const create = vast.creates[0];
    const until = Number(/clq-until-(\d+)/.exec(String(create?.body.label))?.[1]);
    expect(create?.body).toEqual({
      client_id: "me",
      image: `ghcr.io/acme/worker@sha256:${IMAGE_DIGEST}`,
      image_login: "-u puller -p ghcr-pull-token ghcr.io",
      disk: 64,
      label: vastLabel(queue.poolId, 1, until),
      runtype: "args",
      args: ["/usr/local/bin/worker", "--serve"],
      env: expect.any(Object),
      cancel_unavail: true,
      target_state: "running",
    });
    expect(Object.keys(bootEnv()).sort()).toEqual([...BOOTSTRAP_ENV].sort());
    expect(bootEnv()).toMatchObject({
      CLOUDECK_BOOTSTRAP_URL: "https://queue.test/v1/work/bootstrap",
      CLOUDECK_WORK_QUEUE_ID: queue.queueId,
      CLOUDECK_WORKER_ID: status.workers[0]?.worker_id,
    });
    expect(JSON.stringify(create?.body)).not.toContain("hf-secret-never-sent");
    // the lease ends at the profile's one-hour timeout
    expect(until - Math.floor(Date.now() / 1000)).toBeGreaterThan(3_500);
    expect(until - Math.floor(Date.now() / 1000)).toBeLessThanOrEqual(3_600);
    expect(vast.searches[0]).toMatchObject({
      gpu_name: { eq: "RTX 4090" },
      dph_total: { lte: 0.75 },
      verified: { eq: true },
      type: "on-demand",
    });
    expect((await permits()).filter((permit) => permit.ownerId === queue.poolId)).toMatchObject([
      { generation: 1, units: 75 },
    ]);

    // the one-time token becomes a worker credential once
    const worker = await bootstrapLatest(queue);
    expect(worker).toMatchObject({ queue_id: queue.queueId, worker_id: status.workers[0]?.worker_id });
    const replay = await bootstrap(queue.queueId, bootEnv().CLOUDECK_BOOTSTRAP_TOKEN ?? "");
    expect(replay.status).toBeGreaterThanOrEqual(400);
    expect(replay.status).toBeLessThan(500);

    // the pool reads the instance back and, once the worker has bootstrapped, calls it active
    const active = await reconcileUntil(queue.poolId, (current) => stateOf(current) === "active");
    expect(instanceOf(active)).toBe(instance);
    expect(vast.log).toContain(`GET /api/v0/instances/${instance}/`);

    expect(await drainQueue(worker)).toBe(1);
    const draining = await reconcileUntil(queue.poolId, (current) => current.draining);
    expect(draining.draining).toBe(true);

    const absent = await reconcileUntil(queue.poolId, (current) => current.exact_absence_proved);
    expect(stateOf(absent)).toBe("absent");
    expect(absent.workers[0]?.lifecycle.proof).toMatchObject({ provider_resource_id: String(instance) });
    expect(vast.deletesOf(instance)).toEqual([`DELETE /api/v0/instances/${instance}/`]);
    expect(vast.instances.has(instance)).toBe(false);
    expect((await permits()).filter((permit) => permit.ownerId === queue.poolId)).toEqual([]);
    expect((await generations(queue.poolId)).map((row) => row.ended_at !== null && row.permit === null)).toEqual([
      true,
    ]);

    // the worker credential is revoked with its instance
    const revoked = await call(
      "POST",
      "/v1/work",
      worker.worker_token,
      JSON.stringify({
        version: 3,
        action: "claim",
        payload: { queue_id: queue.queueId, worker_id: worker.worker_id, mutation_id: crypto.randomUUID() },
      }),
    );
    expect(revoked.status).toBeGreaterThanOrEqual(400);
  });

  it("returns the permit at once when no offer can be rented, then retries", async () => {
    vast.offers = [];
    const profile = await vastProfile();
    const queue = await createManagedQueue(profile, await putProfile(profile));

    const waiting = await reconcileUntil(queue.poolId, (status) => status.workers[0]?.last_failure !== null);
    expect(waiting.workers[0]?.last_failure).toMatchObject({ code: "vast_no_capacity", retryable: true });
    expect(vast.creates).toEqual([]);
    expect((await permits()).filter((permit) => permit.ownerId === queue.poolId)).toEqual([]);

    // an offer taken before the rent rents nothing either
    vast.offers = [7002];
    vast.rents = ["unavailable"];
    await skipLaunchBackoff(queue.poolId);
    await reconcileUntil(queue.poolId, () => vast.creates.length === 1);
    expect((await poolStatus(queue.poolId)).workers[0]?.last_failure).toMatchObject({ code: "vast_no_capacity" });
    expect(vast.instances.size).toBe(0);
    expect((await permits()).filter((permit) => permit.ownerId === queue.poolId)).toEqual([]);

    await skipLaunchBackoff(queue.poolId);
    const status = await reconcileUntil(queue.poolId, launched);
    expect(vast.instances.has(instanceOf(status))).toBe(true);
    expect((await permits()).filter((permit) => permit.ownerId === queue.poolId)).toHaveLength(1);
  });

  it("keeps the permit through an uncertain create until the instance is found and deleted", async () => {
    vast.rents = ["created-but-500"];
    const profile = await vastProfile();
    const queue = await createManagedQueue(profile, await putProfile(profile));

    const uncertain = await reconcileUntil(queue.poolId, (status) => status.workers[0]?.last_failure !== null);
    expect(uncertain.workers[0]?.last_failure).toMatchObject({ code: "vast_create_uncertain", retryable: true });
    const [leaked] = [...vast.instances.keys()];
    expect(leaked).toBeDefined();
    const firstWorker = uncertain.workers[0]?.worker_id;
    // the instance may exist, so it still counts against the hourly cap
    expect((await permits()).filter((permit) => permit.ownerId === queue.poolId)).toHaveLength(1);

    // the label search finds the instance the lost answer created, and only once it is gone
    // does the permit return
    await reconcileUntil(queue.poolId, () => !vast.instances.has(leaked ?? 0));
    expect(vast.deletesOf(leaked ?? 0)).toHaveLength(1);
    await vi.waitUntil(
      async () => (await permits()).filter((permit) => permit.ownerId === queue.poolId).length === 0,
      { timeout: 5_000, interval: 50 },
    );

    // the next launch never reuses the identity the lost create may have delivered
    await skipLaunchBackoff(queue.poolId);
    const relaunched = await reconcileUntil(queue.poolId, launched);
    expect(relaunched.workers[0]?.worker_id).not.toBe(firstWorker);
    expect(bootEnv().CLOUDECK_WORKER_ID).toBe(relaunched.workers[0]?.worker_id);
    expect(vast.instances.size).toBe(1);
  });

  it("alerts and waits when the hourly spend cap refuses a worker", async () => {
    // 150 cents an hour is past the Worker's 100 cent cap on its own
    const profile = await vastProfile({
      provider: {
        provider: "vast_ai",
        gpu_name: "H100_SXM",
        num_gpus: 1,
        min_reliability_percent: 98,
        max_hourly_price_cents: 150,
        disk_gb: 64,
        verified_only: true,
      },
    });
    const queue = await createManagedQueue(profile, await putProfile(profile));

    const held = await reconcileUntil(queue.poolId, (status) => status.workers[0]?.last_failure !== null);
    expect(held.workers[0]?.last_failure).toMatchObject({ code: "hourly_spend_cap_reached", retryable: true });
    expect(held.draining).toBe(false);
    expect(vast.creates).toEqual([]);
    expect((await permits()).filter((permit) => permit.ownerId === queue.poolId)).toEqual([]);
    expect(ntfy.sent).toMatchObject([
      { title: `cloudlease: pool ${queue.poolId} is held back by the hourly spend cap`, priority: "4" },
    ]);
    expect(ntfy.sent[0]?.authorization).toBe("Bearer test-ntfy-token");
  });

  it("stops a pool at its own spend cap and deletes its worker", async () => {
    // 20 cents covers launching one 75 cent/hour worker with its teardown allowance
    const { queue, status } = await launchVastPool({ spend_cap_cents: 20 });
    const instance = instanceOf(status);

    // an hour of running at 75 cents is past the cap
    await backdateGenerations(queue.poolId, 60 * 60 * 1000);
    const stopped = await reconcileUntil(queue.poolId, (current) => current.draining);
    expect(stopped.workers[0]?.last_failure).toMatchObject({ code: "spend_cap_reached", retryable: false });
    expect(ntfy.sent).toMatchObject([
      { title: `cloudlease: pool ${queue.poolId} reached its spend cap`, priority: "4" },
    ]);

    const absent = await reconcileUntil(queue.poolId, (current) => current.exact_absence_proved);
    expect(stateOf(absent)).toBe("absent");
    expect(vast.deletesOf(instance)).toHaveLength(1);
    expect((await permits()).filter((permit) => permit.ownerId === queue.poolId)).toEqual([]);
    // the alert is sent once per pool
    expect(ntfy.sent).toHaveLength(1);
  });

  it("drains a cancelled pool and proves its instance gone", async () => {
    const { queue, status } = await launchVastPool();
    const instance = instanceOf(status);
    const worker = await bootstrapLatest(queue);
    expect(await claim(worker.worker_token, 3, queue.queueId, worker.worker_id)).not.toBeNull();

    await expectRouteError(await call("POST", `/v1/managed-pools/${queue.poolId}/cancel`, ADMIN), 401, "unauthorized");
    const cancelled = await json<PoolStatus>(await call("POST", `/v1/managed-pools/${queue.poolId}/cancel`, OPERATOR));
    expect(cancelled.draining).toBe(true);

    const absent = await reconcileUntil(queue.poolId, (current) => current.exact_absence_proved);
    expect(stateOf(absent)).toBe("absent");
    expect(vast.deletesOf(instance)).toHaveLength(1);
    expect((await permits()).filter((permit) => permit.ownerId === queue.poolId)).toEqual([]);
  });

  it("deletes every instance of a stopping pool in the same pass", async () => {
    // three 30 cent/hour workers fit under the 100 cent hourly gate together
    const base = await vastProfile();
    const profile = await vastProfile({ provider: { ...(base.provider as object), max_hourly_price_cents: 30 } });
    const queue = await createManagedQueue(profile, await putProfile(profile), { capacity: 3 });
    const running = await reconcileUntil(
      queue.poolId,
      (current) =>
        current.workers.every(
          (worker) => worker.lifecycle.state === "launching" && typeof worker.lifecycle.provider_resource_id === "string",
        ),
      20,
    );
    const instances = running.workers.map((worker) => Number(worker.lifecycle.provider_resource_id));
    expect(new Set(instances).size).toBe(3);

    // slow deletes show whether housekeeping waits for one before it sends the next
    const fake = vast as unknown as { handle: (request: Request, url: URL) => Promise<Response> };
    const handle = fake.handle.bind(vast);
    let inFlight = 0;
    let mostInFlight = 0;
    const slow = vi.spyOn(fake, "handle").mockImplementation(async (request, url) => {
      if (request.method !== "DELETE") {
        return handle(request, url);
      }
      inFlight += 1;
      mostInFlight = Math.max(mostInFlight, inFlight);
      const response = await handle(request, url);
      await new Promise((resolve) => setTimeout(resolve, 50));
      inFlight -= 1;
      return response;
    });

    await call("POST", `/v1/managed-pools/${queue.poolId}/cancel`, OPERATOR);
    // the first pass ends every lease, so teardown does not wait for each slot's turn: one
    // slot a pass would need four passes before its first delete
    await reconcileUntil(queue.poolId, () => vast.deletesOf(...instances).length === 3, 2);
    expect(mostInFlight).toBe(3);
    slow.mockRestore();

    const absent = await reconcileUntil(queue.poolId, (current) => current.exact_absence_proved, 20);
    expect(absent.workers.map((worker) => worker.lifecycle.state)).toEqual(["absent", "absent", "absent"]);
    expect((await permits()).filter((permit) => permit.ownerId === queue.poolId)).toEqual([]);
  });
});
