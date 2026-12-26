// helpers the queue suites share: calls to the Worker, protocol envelopes with their digests,
// worker profiles, managed pools and the stored state of the gate and pool objects

import {
  createExecutionContext,
  createScheduledController,
  evictDurableObject,
  runDurableObjectAlarm,
  runInDurableObject,
  SELF,
  waitOnExecutionContext,
} from "cloudflare:test";
import { env } from "cloudflare:workers";
import { expect } from "vitest";
// scheduled controllers cannot cross the loopback binding, so the suite calls the shim directly
// @ts-expect-error worker-build emits no declaration for its JavaScript shim
import RustWorker from "../build/index.js";

export const BASE = "https://queue.test";
export const ADMIN = "test-admin-token-0123456789abcdef0123456789";
export const OPERATOR = "test-operator-token-0123456789abcdef01234567";
export const HOUR_SECONDS = 3_600;
export const IMAGE_DIGEST = "1".repeat(64);

export interface RouteErrorBody {
  error: string;
  message: string;
}

export interface ProtocolBody {
  version: number;
  result: string;
  payload: Record<string, unknown> & { code?: string };
}

export async function call(
  method: "GET" | "POST" | "PUT" | "DELETE",
  path: string,
  token: string | null,
  body?: unknown,
): Promise<Response> {
  const headers: Record<string, string> = { "content-type": "application/json" };
  if (token !== null) {
    headers.authorization = `Bearer ${token}`;
  }
  return SELF.fetch(`${BASE}${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : typeof body === "string" ? body : JSON.stringify(body),
  });
}

export async function expectRouteError(response: Response, status: number, code: string): Promise<void> {
  const text = await response.text();
  expect(response.status, text).toBe(status);
  expect((JSON.parse(text) as RouteErrorBody).error).toBe(code);
}

export async function json<T>(response: Response, status = 200): Promise<T> {
  const text = await response.text();
  expect(response.status, text).toBe(status);
  return JSON.parse(text) as T;
}

export async function sha256Hex(text: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
}

// a canonical UUIDv7, the identity the queue requires for queues, pools and mutations
export function uuidv7(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  const millis = BigInt(Date.now());
  for (let index = 0; index < 6; index += 1) {
    bytes[index] = Number((millis >> BigInt(8 * (5 - index))) & 0xffn);
  }
  bytes[6] = ((bytes[6] ?? 0) & 0x0f) | 0x70;
  bytes[8] = ((bytes[8] ?? 0) & 0x3f) | 0x80;
  const hex = [...bytes].map((byte) => byte.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function workerToken(): string {
  return `wt_${crypto.randomUUID().replaceAll("-", "")}${crypto.randomUUID().replaceAll("-", "")}`;
}

// compact JSON with sorted keys, which is how serde_json writes a `Value`
export function canonicalJson(value: unknown): string {
  if (Array.isArray(value)) {
    return `[${value.map(canonicalJson).join(",")}]`;
  }
  if (value !== null && typeof value === "object") {
    const entries = Object.entries(value as Record<string, unknown>).sort(([a], [b]) => (a < b ? -1 : 1));
    return `{${entries.map(([key, inner]) => `${JSON.stringify(key)}:${canonicalJson(inner)}`).join(",")}}`;
  }
  return JSON.stringify(value);
}

export interface Unit {
  unit_id: string;
  ordinal: number;
  payload: unknown;
  payload_digest: string;
  progress_total: null;
}

export interface QueueOptions {
  version?: 2 | 3;
  units?: number;
  deadlineSeconds?: number;
  maxActiveLeases?: number;
}

export interface QueueFixture {
  queueId: string;
  request: Record<string, unknown>;
  units: Unit[];
}

export async function queueFixture(options: QueueOptions = {}): Promise<QueueFixture> {
  const queueId = uuidv7();
  const units: Unit[] = [];
  for (let ordinal = 0; ordinal < (options.units ?? 2); ordinal += 1) {
    const payload = { n: ordinal };
    units.push({
      unit_id: `unit-${ordinal}`,
      ordinal,
      payload,
      payload_digest: await sha256Hex(canonicalJson(payload)),
      progress_total: null,
    });
  }
  const manifest = JSON.stringify(
    units.map(({ unit_id, ordinal, payload_digest, progress_total }) => ({
      unit_id,
      ordinal,
      payload_digest,
      progress_total,
    })),
  );
  const workloadPayload = { campaign: "queue-suite" };
  const request: Record<string, unknown> = {
    queue_id: queueId,
    workload_revision: await sha256Hex("queue-suite"),
    manifest_digest: await sha256Hex(manifest),
    payload_schema: "cloudlease.suite.v1",
    workload_payload: workloadPayload,
    workload_payload_digest: await sha256Hex(canonicalJson(workloadPayload)),
    max_payload_bytes: 1_048_576,
    lease_duration_seconds: 60,
    retry_policy: { max_attempts: 3, retry_worker_failures: true, retry_deadline_exceeded: false },
    progress_unit: null,
    result_policy: { mode: "retain_json", max_bytes: 65_536 },
    deadline_unix_seconds: Math.floor(Date.now() / 1000) + (options.deadlineSeconds ?? 2 * HOUR_SECONDS),
    max_active_leases: options.maxActiveLeases ?? 8,
  };
  // a legacy v2 queue omits the protocol field entirely
  if ((options.version ?? 3) === 3) {
    request.protocol = { version: 3, artifact_access: { mode: "disabled" } };
  }
  return { queueId, request, units };
}

export interface ExternalQueue extends QueueFixture {
  token: string;
}

export async function createQueue(options: QueueOptions = {}): Promise<ExternalQueue> {
  const fixture = await queueFixture(options);
  const token = workerToken();
  const created = await json<{ queue_id: string; created: boolean; state: string }>(
    await call("POST", "/v1/queues", ADMIN, { request: fixture.request, units: fixture.units, worker_token: token }),
  );
  expect(created).toEqual({ queue_id: fixture.queueId, created: true, state: "active" });
  return { ...fixture, token };
}

// rewrites a new queue's stored request as one CloudDeck created before protocol v3, which
// omits the protocol, since the Worker creates only v3 queues but keeps serving older ones
export async function storeAsLegacyV2(queueId: string): Promise<void> {
  const stub = env.QUEUES.get(env.QUEUES.idFromName(queueId));
  await runInDurableObject(stub, (_instance, state) => {
    const row = state.storage.sql.exec("SELECT request FROM queue").one();
    const request = JSON.parse(row.request as string) as Record<string, unknown>;
    delete request.protocol;
    state.storage.sql.exec("UPDATE queue SET request = ?, protocol = NULL", JSON.stringify(request));
    // exercise the migration from a queue without a separate policy
    state.storage.sql.exec("DROP TABLE queue_policy");
    state.storage.sql.exec("DELETE FROM schema_migrations WHERE version = 8");
  });
  await evictDurableObject(stub);
}

// sends one work action, as raw text so a completion's result bytes stay exact
export async function work(token: string, envelope: string): Promise<{ status: number; body: ProtocolBody }> {
  const response = await call("POST", "/v1/work", token, envelope);
  const text = await response.text();
  return { status: response.status, body: JSON.parse(text) as ProtocolBody };
}

export function envelope(version: number, action: string, payload: unknown): string {
  return JSON.stringify({ version, action, payload });
}

export async function expectWork(
  token: string,
  version: number,
  action: string,
  payload: unknown,
  result: string,
): Promise<Record<string, unknown>> {
  const { status, body } = await work(token, envelope(version, action, payload));
  expect(status, JSON.stringify(body)).toBe(200);
  expect(body.version).toBe(version);
  expect(body.result, JSON.stringify(body)).toBe(result);
  return body.payload;
}

export interface Assignment {
  unit_id: string;
  lease_id: string;
}

export async function register(token: string, version: number, queueId: string, workerId: string): Promise<void> {
  const mutationId = uuidv7();
  const receipt = await expectWork(
    token,
    version,
    "register",
    { queue_id: queueId, worker_id: workerId, mutation_id: mutationId },
    "registered",
  );
  expect(receipt).toEqual({ mutation_id: mutationId });
}

export async function claim(
  token: string,
  version: number,
  queueId: string,
  workerId: string,
): Promise<Assignment | null> {
  const outcome = await expectWork(
    token,
    version,
    "claim",
    { queue_id: queueId, worker_id: workerId, mutation_id: uuidv7() },
    "claimed",
  );
  return outcome.assignment as Assignment | null;
}

export function lease(queueId: string, workerId: string, assignment: Assignment) {
  return { queue_id: queueId, unit_id: assignment.unit_id, worker_id: workerId, lease_id: assignment.lease_id };
}

// a complete envelope whose result is written by hand, so its exact bytes are what is digested
export async function completeEnvelope(
  version: number,
  identity: ReturnType<typeof lease>,
  resultText: string,
  mutationId = uuidv7(),
): Promise<string> {
  const payload =
    `{"lease":${JSON.stringify(identity)},"mutation_id":"${mutationId}",` +
    `"result_digest":"${await sha256Hex(resultText)}","result":${resultText}}`;
  return `{"version":${version},"action":"complete","payload":${payload}}`;
}

export const CAPABILITIES = {
  protocol_versions: [3],
  workload_family: "queue-suite",
  request_schemas: [1],
  result_schemas: [1],
  proof_schemas: [1],
  max_payload_bytes: 1_048_576,
  max_result_bytes: 65_536,
  progress: null,
  cancellation: "cooperative",
  resume: "unit_boundary",
};

export async function capabilityDigest(): Promise<string> {
  return sha256Hex(canonicalJson(CAPABILITIES));
}

export type Profile = Record<string, unknown> & { profile_id: string };

export async function vastProfile(overrides: Record<string, unknown> = {}): Promise<Profile> {
  return {
    profile_id: `vast-${crypto.randomUUID().slice(0, 8)}`,
    provider: {
      provider: "vast_ai",
      gpu_name: "RTX_4090",
      num_gpus: 1,
      min_reliability_percent: 98,
      max_hourly_price_cents: 75,
      disk_gb: 64,
      verified_only: true,
    },
    image: { repository: "ghcr.io/acme/worker", digest: IMAGE_DIGEST },
    command: ["/usr/local/bin/worker", "--serve"],
    cpu_millis: 2_000,
    memory_mib: 4_096,
    timeout_seconds: 3_600,
    network: "egress",
    registry_auth_secret: "GHCR",
    allowed_secrets: [],
    capacity_limit: 4,
    capability_digest: await capabilityDigest(),
    ...overrides,
  };
}

export async function modalProfile(overrides: Record<string, unknown> = {}): Promise<Profile> {
  return {
    profile_id: `modal-${crypto.randomUUID().slice(0, 8)}`,
    provider: { provider: "modal", app_name: "cloudlease-workers", runtime: "sandbox", region: "us-east" },
    image: { repository: "ghcr.io/acme/worker", digest: IMAGE_DIGEST },
    command: ["/usr/local/bin/worker"],
    cpu_millis: 2_000,
    memory_mib: 4_096,
    timeout_seconds: 3_600,
    network: "egress",
    registry_auth_secret: "GHCR",
    allowed_secrets: ["HF_TOKEN"],
    capacity_limit: 4,
    capability_digest: await capabilityDigest(),
    ...overrides,
  };
}

export async function putProfile(profile: Profile): Promise<string> {
  const stored = await json<{ profile: Profile; profile_digest: string }>(
    await call("POST", "/v1/worker-profiles", ADMIN, profile),
    201,
  );
  expect(stored.profile).toEqual(profile);
  return stored.profile_digest;
}

export interface ManagedWorker {
  worker_id: string;
  launch_id: string;
  lifecycle: { state: string; provider_resource_id?: string | null; proof?: Record<string, unknown> };
  last_failure: { code: string; message: string; retryable: boolean } | null;
}

export interface PoolStatus {
  pool: Record<string, unknown>;
  profile: Profile;
  draining: boolean;
  workers: ManagedWorker[];
  retired_worker_count: number;
  interrupted_worker_count: number;
  exact_absence_proved: boolean;
}

export interface ManagedQueue extends QueueFixture {
  poolId: string;
  status: PoolStatus;
}

export function managedQueueBody(
  fixture: QueueFixture,
  profile: Profile,
  profileDigest: string,
  pool: Record<string, unknown> = {},
) {
  return {
    request: fixture.request,
    units: fixture.units,
    pool: {
      pool_id: uuidv7(),
      queue_id: fixture.queueId,
      profile_id: profile.profile_id,
      profile_digest: profileDigest,
      capacity: 1,
      reuse: "queue_lifetime",
      ...pool,
    },
  };
}

export async function createManagedQueue(
  profile: Profile,
  profileDigest: string,
  pool: Record<string, unknown> = {},
  options: QueueOptions = {},
): Promise<ManagedQueue> {
  const fixture = await queueFixture({ units: 1, ...options });
  const body = managedQueueBody(fixture, profile, profileDigest, pool);
  const status = await json<PoolStatus>(await call("POST", "/v1/managed-queues", ADMIN, body), 201);
  openPools.add(body.pool.pool_id as string);
  return { ...fixture, poolId: body.pool.pool_id as string, status };
}

export async function poolStatus(poolId: string): Promise<PoolStatus> {
  return json<PoolStatus>(await call("GET", `/v1/managed-pools/${poolId}`, OPERATOR));
}

export function poolStub(poolId: string): DurableObjectStub {
  return env.MANAGED_POOLS.get(env.MANAGED_POOLS.idFromName(poolId));
}

// runs the pool object's reconcile passes until its status satisfies `done`
export async function reconcileUntil(
  poolId: string,
  done: (status: PoolStatus) => boolean,
  passes = 12,
): Promise<PoolStatus> {
  const stub = poolStub(poolId);
  for (let pass = 0; pass < passes; pass += 1) {
    const status = await poolStatus(poolId);
    if (done(status)) {
      return status;
    }
    // miniflare may already be running a due alarm in the background, during which
    // getAlarm() is null until that pass finishes and schedules its next alarm
    if (!(await runDurableObjectAlarm(stub))) {
      const deadline = Date.now() + 1_000;
      let advanced = false;
      while (Date.now() < deadline) {
        await new Promise((resolve) => setTimeout(resolve, 20));
        const current = await poolStatus(poolId);
        if (done(current)) {
          return current;
        }
        if (await runDurableObjectAlarm(stub)) {
          advanced = true;
          break;
        }
      }
      if (!advanced) {
        break;
      }
    }
  }
  const status = await poolStatus(poolId);
  expect(done(status), JSON.stringify(status)).toBe(true);
  return status;
}

export function stateOf(status: PoolStatus): string {
  return status.workers[0]?.lifecycle.state ?? "none";
}

export interface GenerationRow {
  generation: number;
  cents_per_hour: number;
  started_at: number;
  ended_at: number | null;
  permit: Record<string, unknown> | null;
}

export async function generations(poolId: string): Promise<GenerationRow[]> {
  return runInDurableObject(poolStub(poolId), (_instance, state) =>
    state.storage.sql
      .exec("SELECT value FROM vast_generations ORDER BY generation")
      .toArray()
      .map((row) => JSON.parse(row.value as string) as GenerationRow),
  );
}

// moves a generation's start into the past, as if its worker had run that long
export async function backdateGenerations(poolId: string, byMillis: number): Promise<void> {
  await runInDurableObject(poolStub(poolId), (_instance, state) => {
    for (const row of state.storage.sql.exec("SELECT generation, value FROM vast_generations").toArray()) {
      const value = JSON.parse(row.value as string) as GenerationRow;
      value.started_at -= byMillis;
      state.storage.sql.exec(
        "UPDATE vast_generations SET value = ? WHERE generation = ?",
        JSON.stringify(value),
        row.generation,
      );
    }
  });
}

export interface Permit {
  permitId: string;
  ownerId: string;
  generation: number;
  units: number;
}

export function gateStub(): DurableObjectStub {
  return env.GATE.get(env.GATE.idFromName("global"));
}

export async function permits(): Promise<Permit[]> {
  const response = await gateStub().fetch("https://gate/cloudlease/capacity/snapshot");
  expect(response.status).toBe(200);
  return ((await response.json()) as { permits: Permit[] }).permits;
}

export async function clearPermits(): Promise<void> {
  await permits();
  await runInDurableObject(gateStub(), (_instance, state) => {
    state.storage.sql.exec("DELETE FROM cloudlease_permits");
  });
}

export async function scheduled(): Promise<void> {
  const controller = createScheduledController({ cron: "*/5 * * * *", scheduledTime: new Date() });
  const context = createExecutionContext();
  const worker = new RustWorker(context, env);

  await worker.scheduled(controller);
  await waitOnExecutionContext(context);
}

export interface Bootstrapped {
  queue_id: string;
  worker_id: string;
  worker_token: string;
}

export async function bootstrap(queueId: string, bootstrapToken: string): Promise<Response> {
  return call("POST", "/v1/work/bootstrap", null, { queue_id: queueId, bootstrap_token: bootstrapToken });
}

// claims and completes every unit as the managed worker, returning how many it completed
export async function drainQueue(worker: Bootstrapped): Promise<number> {
  let completed = 0;
  for (;;) {
    const assignment = await claim(worker.worker_token, 3, worker.queue_id, worker.worker_id);
    if (assignment === null) {
      return completed;
    }
    const done = await work(
      worker.worker_token,
      await completeEnvelope(3, lease(worker.queue_id, worker.worker_id, assignment), `{"ok":true}`),
    );
    expect(done.body.result, JSON.stringify(done.body)).toBe("completed");
    completed += 1;
  }
}

// the pools a test created, which it drains before the next test so their alarms never
// rent from another test's fake
export const openPools = new Set<string>();

export async function drainOpenPools(): Promise<void> {
  for (const poolId of openPools) {
    await call("POST", `/v1/managed-pools/${poolId}/cancel`, OPERATOR);
    await reconcileUntil(poolId, (status) => status.exact_absence_proved, 30);
  }
  openPools.clear();
}

// lets a slot waiting out a failed launch try again now
export async function skipLaunchBackoff(poolId: string): Promise<void> {
  await runInDurableObject(poolStub(poolId), (_instance, state) => {
    for (const row of state.storage.sql.exec("SELECT slot, value FROM workers").toArray()) {
      const value = JSON.parse(row.value as string) as Record<string, unknown>;
      value.launch_not_before_unix_seconds = null;
      state.storage.sql.exec("UPDATE workers SET value = ? WHERE slot = ?", JSON.stringify(value), row.slot);
    }
  });
}
