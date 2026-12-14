import { runDurableObjectAlarm, runInDurableObject, SELF } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { FakeEc2 } from "./fake-ec2";
import { FakeGcp } from "./fake-gcp";
import { FakeNtfy } from "./fake-ntfy";
import { ACTOR, API, FakeGithub, INSTALL, JIT, PR, REGISTER, REPO, ROOT, RUN, SHA, TOKEN } from "./fake-github";
import { BASE, backdateMachine, call, CLIENT, gateStub, MINUTE, permits, runStub } from "./support";

declare global {
  namespace Cloudflare {
    interface Env {
      CLIENT_TOKENS: string;
      GITHUB_JOBS: DurableObjectNamespace;
      MACHINES_CONFIG: { apps: Record<string, { classes: string[] }> };
      GCP_SERVICE_ACCOUNT_KEY: string;
      AWS_SECRET_ACCESS_KEY: string;
      GITHUB_ACTIONS_CONFIG?: typeof config;
      GITHUB_WEBHOOK_SECRET?: string;
      GITHUB_ACTIONS_TOKEN?: string;
      GITHUB_APP_ID?: string;
      GITHUB_APP_PRIVATE_KEY?: string;
      GITHUB_API_BASE?: string;
    }
  }
}

const config = {
  allowed_push_refs: ["refs/tags/v*"], allowed_repos: [REPO], allowed_actors: [ACTOR], required_pr_label: "cloudlease-ci",
  max_concurrent_jobs: 1, max_pending_jobs: 1, runner_version: "2.339.0",
  runner_sha256_x64: "f0838d46be1acab720e7d01fdb60ff7b3b5b6c763c3de9d045aadfcbbb4a1599",
  runner_sha256_arm64: "e129f0ffb318df105d5bfe077981e1e064fda500be5e9f115574f490d0e21429",
  labels: {
    "cloudlease-32c": { class: "gcp-spot", fallback_classes: ["spot"], max_job_minutes: 30 },
  },
};
const SECRET = "test-webhook-secret";
const jobs = () => env.GITHUB_JOBS.getByName("global");
let github: FakeGithub;
let gcp: FakeGcp;
let aws: FakeEc2;
let ntfy: FakeNtfy;
let seq = 100;

const jobPath = (id: number) => `${ROOT}/actions/jobs/${id}`;
const runnerPath = (id: number) => `${ROOT}/actions/runners/${id}`;
const runnerName = (id: number, attempt = 1) => `cloudlease-gha-${id}-a${attempt}`;

function payload(id: number, action = "queued", runner: string | null = null, registration: number | null = null) {
  return {
    action, repository: { full_name: REPO }, sender: { login: ACTOR }, installation: { id: 12 },
    workflow_job: { id, runner_name: runner, runner_id: registration, run_id: 42, name: "build", head_sha: SHA, labels: ["self-hosted", "cloudlease-32c"], status: action },
  };
}

async function send(body: unknown, event = "workflow_job", signature?: string | null) {
  const raw = typeof body === "string" ? body : JSON.stringify(body);
  const bytes = new TextEncoder();
  const key = await crypto.subtle.importKey("raw", bytes.encode(SECRET), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const digest = await crypto.subtle.sign("HMAC", key, bytes.encode(raw));
  const hex = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
  const headers = new Headers({ "X-GitHub-Event": event, "X-GitHub-Delivery": crypto.randomUUID() });
  if (signature !== null) headers.set("X-Hub-Signature-256", signature ?? `sha256=${hex}`);
  return SELF.fetch(`${BASE}/v1/webhooks/github`, { method: "POST", headers, body: raw });
}

beforeEach(async () => {
  github = new FakeGithub();
  github.install();
  aws = new FakeEc2();
  aws.install();
  gcp = new FakeGcp();
  gcp.install();
  ntfy = new FakeNtfy();
  ntfy.install();
  env.MACHINES_CONFIG.apps["github-actions"] = { classes: ["gcp-spot", "spot"] };
  env.GITHUB_ACTIONS_CONFIG = structuredClone(config);
  env.GITHUB_ACTIONS_TOKEN = TOKEN;
  env.GITHUB_WEBHOOK_SECRET = SECRET;
  env.GITHUB_API_BASE = API;
  await permits();
  await runInDurableObject(gateStub(), (_, state) => {
    state.storage.sql.exec("DELETE FROM cloudlease_permits");
  });
  await runInDurableObject(env.MONITOR.getByName("global"), async (_, state) => {
    await state.storage.deleteAll();
  });
  await runInDurableObject(jobs(), async (_, state) => {
    await state.storage.deleteAll();
    await state.storage.deleteAlarm();
    // hold immediate alarms until the test explicitly drives the alarm handler
    const schedule = state.storage.setAlarm.bind(state.storage);
    vi.spyOn(state.storage, "setAlarm").mockImplementation((at) => schedule(Math.max(Number(at), Date.now() + 60_000)));
  });
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  delete env.MACHINES_CONFIG.apps["github-actions"];
  delete env.GITHUB_ACTIONS_CONFIG;
  delete env.GITHUB_ACTIONS_TOKEN;
  delete env.GITHUB_APP_PRIVATE_KEY;
  delete env.GITHUB_APP_ID;
  delete env.GITHUB_WEBHOOK_SECRET;
  delete env.GITHUB_API_BASE;
});

it("reports valid, partial and absent settings", async () => {
  const health = async (status: number, github_actions: boolean | null) => {
    const response = await call("GET", "/v1/health", null);
    expect(response.status).toBe(status);
    expect(await response.json()).toMatchObject({ github_actions });
  };
  await health(200, true);
  env.GITHUB_API_BASE = "http://github.test";
  await health(503, false);
  expect((await send({}, "ping")).status).toBe(503);
  env.GITHUB_API_BASE = API;
  delete env.GITHUB_ACTIONS_TOKEN;
  await health(503, false);
  expect((await send({}, "ping")).status).toBe(503);
  delete env.GITHUB_ACTIONS_CONFIG;
  delete env.GITHUB_WEBHOOK_SECRET;
  delete env.GITHUB_API_BASE;
  await health(200, null);
  expect((await send({}, "ping")).status).toBe(404);
});

it("authenticates raw bytes before parsing and limits the webhook body", async () => {
  expect((await send("{", "workflow_job", null)).status).toBe(401);
  expect((await send("{", "workflow_job", "sha256=" + "0".repeat(64))).status).toBe(401);
  expect((await send("{")).status).toBe(400);
  expect((await send(" ".repeat(512 * 1024) + "{}", "ping")).status).toBe(400);
  const ping = await send(" { }\n", "ping");
  expect(ping.status).toBe(200);
  expect(await ping.json()).toEqual({ status: "pong" });
  const ignored = await send({}, "issues");
  expect(ignored.status).toBe(202);
  expect(await ignored.json()).toEqual({ status: "ignored", reason: "unsupported_event" });
  expect(github.paths).toEqual([]);
});

it("refuses invalid endpoints and a missing fallback provider", async () => {
  for (const base of ["file:///tmp", "https://github.test/", "http://", "https://github.test?bad"]) {
    env.GITHUB_API_BASE = base;
    expect((await send({}, "ping")).status).toBe(503);
  }
  env.GITHUB_API_BASE = API;
  const saved = env.AWS_SECRET_ACCESS_KEY;
  try {
    env.AWS_SECRET_ACCESS_KEY = "";
    expect(await (await call("GET", "/v1/health", null)).json()).toMatchObject({ github_actions: false });
    expect((await send({}, "ping")).status).toBe(503);
  } finally {
    env.AWS_SECRET_ACCESS_KEY = saved;
  }
  env.GITHUB_ACTIONS_CONFIG = { ...config, labels: { "cloudlease-32c": {
    class: "gcp-spot", fallback_classes: ["gcp-od"], max_job_minutes: 30,
  } } };
  expect((await send({}, "ping")).status).toBe(503);
});

it.each([
  "repository", "sender", "actor", "triggering actor", "fork", "target", "no label",
  "other author", "fork head", "wrong commit", "unknown route", "missing actor",
])("rejects %s before registration or compute", async (reason) => {
  const job = payload(++seq);
  switch (reason) {
    case "repository": job.repository.full_name = "other/warpspec"; break;
    case "sender": job.sender.login = "other"; break;
    case "actor": github.run.actor.login = "other"; break;
    case "triggering actor": github.run.triggering_actor.login = "other"; break;
    case "fork": github.run.head_repository.full_name = "other/warpspec"; break;
    case "target": github.run.event = "pull_request_target"; break;
    case "no label": github.pr.labels = []; break;
    case "other author": github.pr.user.login = "other"; break;
    case "fork head": github.pr.head.repo.full_name = "other/warpspec"; break;
    case "wrong commit": github.pr.head.sha = "b".repeat(40); break;
    case "unknown route": job.workflow_job.labels = ["self-hosted"]; break;
    case "missing actor": github.responses.set(RUN, { status: 200, body: { ...github.run, triggering_actor: null } }); break;
  }
  expect((await send(job)).status).toBe(202);
  await runDurableObjectAlarm(jobs());
  expect(github.paths).not.toContain(REGISTER);
  expect(gcp.inserts).toEqual([]);
  expect(aws.fleets).toEqual([]);
  expect(await permits()).toEqual([]);
});

function checkBoot(script: string) {
  const files = new Map<string, string>();
  for (const [, path, encoded] of script.matchAll(/cloudlease_write '([^']+)' '?[0-7]+'? '([a-zA-Z0-9+/=]+)'/g)) {
    if (path && encoded) files.set(path, atob(encoded));
  }
  expect(files.get("/usr/local/sbin/cloudlease-github-runner")).toContain('./run.sh --jitconfig "$JIT_CONFIG"');
  expect(files.get("/etc/cloudlease/github-jit.b64")).toBe(JIT);
  expect(files.get("/etc/cloudlease/lease.json")).toContain('"token":"cll_');
  for (const secret of [SECRET, TOKEN, "PRIVATE KEY", "installation-token", "test-aws-key", "test-aws-secret",
    "test-provider-token", "client-homebased", "operator-test", "GITHUB_WEBHOOK_SECRET", "GITHUB_APP_PRIVATE_KEY", "GITHUB_ACTIONS_TOKEN"]) {
    expect([script, ...files.values()].join("\n")).not.toContain(secret);
  }
}

async function alarm() {
  expect(await runDurableObjectAlarm(jobs())).toBe(true);
}

async function phase(id: number) {
  return runInDurableObject(jobs(), (_, state) =>
    state.storage.sql.exec("SELECT json_extract(phase,'$.phase') AS phase FROM github_jobs WHERE job_id=?", String(id)).one().phase);
}

async function expectJob(id: number, status: string, action = "queued") {
  const response = await send(payload(id, action, action === "completed" ? runnerName(id) : null));
  const admission = ["duplicate", "completed", "queue_full"].includes(status) ? status : "enqueued";
  expect(await response.json()).toEqual({ status: admission });
  expect(response.status).toBe(["enqueued", "queue_full"].includes(admission) ? 202 : 200);
  if (admission === "enqueued" || admission === "completed") {
    await alarm();
    if (status === "provisioned") {
      const count = await runInDurableObject(jobs(), (_, state) =>
        state.storage.sql.exec("SELECT count(*) AS n FROM github_runners WHERE json_extract(runner_key,'$[0]')=? AND json_type(record,'$.state.Idle')='object'", id).one().n);
      expect(count).toBe(1);
    }
    expect(await phase(id)).toBe(status === "provisioned" ? "waiting" : status === "failed" ? "completed" : status);
  }
}

it("creates one private Spot runner for a labeled PR, then releases it", async () => {
  const id = ++seq;
  await expectJob(id, "provisioned");
  await expectJob(id, "duplicate");
  expect(github.paths).toEqual([RUN, PR, jobPath(id), REGISTER]);
  for (const { headers } of github.requests) {
    expect(headers.get("Authorization")).toBe(`Bearer ${TOKEN}`);
    expect(headers.get("Accept")).toBe("application/vnd.github+json");
    expect(headers.get("User-Agent")).toBe("cloudlease-machines");
    expect(headers.get("X-GitHub-Api-Version")).toBe("2022-11-28");
  }
  expect(github.requests.at(-1)?.body).toMatchObject({
    name: runnerName(id), labels: ["self-hosted", "linux", "cloudlease-32c"],
  });
  expect(gcp.inserts).toHaveLength(1);
  expect(gcp.instances.size).toBe(1);
  for (const vm of gcp.instances.values()) {
    expect(vm.provisioningModel).toBe("SPOT");
    checkBoot(vm.startupScript);
  }
  await expectJob(id, "completed", "completed");
  await vi.waitUntil(async () => gcp.instances.size === 0 && (await permits()).length === 0, { timeout: 5000 });
  expect(await permits()).toEqual([]);
});

function useApp() {
  delete env.GITHUB_ACTIONS_TOKEN;
  env.GITHUB_APP_ID = "1234";
  const key: unknown = JSON.parse(env.GCP_SERVICE_ACCOUNT_KEY);
  if (!key || typeof key !== "object" || !("private_key" in key) || typeof key.private_key !== "string") throw new Error("missing test RSA key");
  env.GITHUB_APP_PRIVATE_KEY = key.private_key;
}

it("scopes an App installation token for workflow dispatch", async () => {
  useApp();
  github.run.event = "workflow_dispatch";
  const id = ++seq;
  await expectJob(id, "provisioned");
  expect(github.paths).toEqual([INSTALL, RUN, jobPath(id), REGISTER]);
  expect(github.requests[0]?.headers.get("Authorization")).toMatch(/^Bearer [^.]+\.[^.]+\.[^.]+$/);
  expect(github.requests[0]?.body).toEqual({
    repositories: ["warpspec"], permissions: { administration: "write", actions: "read", pull_requests: "read" },
  });
  expect(github.requests[1]?.headers.get("Authorization")).toBe("Bearer installation-token");
  expect(gcp.instances.size).toBe(1);
  for (const vm of gcp.instances.values()) checkBoot(vm.startupScript);
});

it("keeps a completion tombstone when deliveries arrive out of order", async () => {
  const id = ++seq;
  await expectJob(id, "completed", "completed");
  await expectJob(id, "duplicate");
  expect(github.paths).toEqual([]);
  expect(gcp.inserts).toEqual([]);
});

function exhaustGcp() {
  gcp.outOfStockZones.add("us-central1-a");
  gcp.outOfStockZones.add("us-east1-b");
}

it("releases an exhausted GCP run and uses the same registration on AWS Spot", async () => {
  exhaustGcp();
  const id = ++seq;
  await expectJob(id, "provisioned");
  expect(gcp.inserts.map(({ zone }) => zone)).toEqual(["us-central1-a", "us-east1-b"]);
  const labels = gcp.inserts[0]?.body.labels;
  if (!labels || typeof labels !== "object" || !("clm-owner" in labels) || typeof labels["clm-owner"] !== "string") {
    throw new Error("missing GCP owner");
  }
  const ended = await runInDurableObject(env.RUNS.getByName(labels["clm-owner"]), (_, state) =>
    state.storage.sql.exec("SELECT json_extract(record, '$.ended.reason') AS reason FROM machines_run").one().reason,
  );
  expect(ended).toBe("requested");
  expect(github.paths).toEqual([RUN, PR, jobPath(id), REGISTER]);
  expect(aws.instances.size).toBe(1);
  for (const vm of aws.instances.values()) {
    expect(vm.spotType).toBe("one-time");
    checkBoot(vm.userData);
  }
  expect(await permits()).toEqual([expect.objectContaining({ units: 3 })]);
});

it.each(["queued", "completed"])("drains a %s job after a completion frees the only slot", async (status) => {
  const first = ++seq;
  const second = ++seq;
  await expectJob(first, "provisioned");
  await expectJob(second, "waiting");
  expect(github.paths).toEqual([RUN, PR, jobPath(first), REGISTER]);
  const path = `${ROOT}/actions/jobs/${second}`;
  github.responses.set(path, { status: 200, body: { id: second, status } });
  await expectJob(first, "completed", "completed");
  expect(github.paths).toEqual([RUN, PR, jobPath(first), REGISTER, RUN, PR, path, ...(status === "queued" ? [REGISTER] : [])]);
  await vi.waitUntil(() => gcp.instances.size === (status === "queued" ? 1 : 0), { timeout: 5000 });
});

async function retry(id: number) {
  await runInDurableObject(jobs(), (_, state) => {
    const updated = state.storage.sql.exec(
      "UPDATE github_jobs SET phase=json_set(phase,'$.next_retry_at',0) WHERE job_id=? AND json_extract(phase,'$.phase')='waiting'",
      String(id),
    );
    expect(updated.rowsWritten).toBe(1);
  });
  expect(await runDurableObjectAlarm(jobs())).toBe(true);
  expect(github.paths).toContain(`${ROOT}/actions/jobs/${id}`);
  expect(gcp.instances.size).toBe(1);
}

it("retries with a fresh run after the hourly cap frees up", async () => {
  await runInDurableObject(gateStub(), (_, state) => {
    state.storage.sql.exec(
      "INSERT INTO cloudlease_permits VALUES ('busy','other',1,100,?,'active')", Date.now() + 60_000,
    );
  });
  const id = ++seq;
  await expectJob(id, "waiting");
  expect(gcp.inserts).toEqual([]);
  await runInDurableObject(gateStub(), (_, state) => {
    state.storage.sql.exec("DELETE FROM cloudlease_permits WHERE permit_id='busy'");
  });
  await retry(id);
  expect(await permits()).toEqual([expect.objectContaining({ units: 2 })]);
});

it("restarts at the primary class after all Spot candidates sell out", async () => {
  exhaustGcp();
  aws.noCapacity.add("us-east-1a");
  aws.noCapacity.add("us-east-1b");
  const id = ++seq;
  await expectJob(id, "waiting");
  expect(aws.fleets).toHaveLength(1);
  expect(await permits()).toEqual([]);
  gcp.outOfStockZones.clear();
  await retry(id);
});

it.each([429, 503])("retries GitHub HTTP %s without premature registration", async (status) => {
  const id = ++seq;
  github.responses.set(RUN, { status, body: {} });
  await expectJob(id, "waiting");
  expect(github.paths).toEqual([RUN]);
  github.responses.clear();
  await retry(id);
});

it.each([401, 403, 404])("retries GitHub auth errors and alerts once for HTTP %s", async (status) => {
  const id = ++seq;
  github.responses.set(PR, { status, body: { message: "Resource not accessible by integration" } });
  const start = Date.now();
  await expectJob(id, "waiting");
  expect(await retryAt(id)).toBeGreaterThanOrEqual(start + 60_000);
  await makeDue();
  await alarm();
  expect(await phase(id)).toBe("waiting");
  expect(await retryAt(id)).toBeGreaterThanOrEqual(start + 120_000);
  expect(github.paths).toEqual([RUN, PR, RUN, PR]);
  expect(ntfy.sent).toEqual([
    expect.objectContaining({
      priority: "3",
      title: "GitHub runner authorization failed",
      body: expect.stringContaining(`HTTP ${status}`),
    }),
  ]);
  github.responses.clear();
  await retry(id);
});

it.each([
  { status: 422, detail: "HTTP 422" },
  { status: 200, detail: "invalid response" },
])("alerts as an API error rather than authorization failure for HTTP $status", async ({ status, detail }) => {
  const id = ++seq;
  github.responses.set(PR, { status, body: {} });
  await expectJob(id, "waiting");
  await makeDue();
  await alarm();
  expect(await phase(id)).toBe("waiting");
  expect(ntfy.sent).toEqual([
    expect.objectContaining({
      priority: "3",
      title: "GitHub runner API error",
      body: expect.stringContaining(detail),
    }),
  ]);
  github.responses.clear();
  await retry(id);
});

it("retries a 403 secondary rate limit without headers or an authorization alert", async () => {
  const id = ++seq;
  github.responses.set(PR, {
    status: 403,
    body: { message: "You have exceeded a secondary rate limit. Please wait a few minutes before you try again." },
  });
  const before = Date.now();
  await expectJob(id, "waiting");
  expect(await retryAt(id)).toBeGreaterThanOrEqual(before + 60_000);
  expect(ntfy.sent).toEqual([]);
  github.responses.clear();
  await retry(id);
});

it("deletes a late registration without creating a machine", async () => {
  const id = ++seq;
  github.beforeRegistration = async () => {
    expect((await send(payload(id, "completed"))).status).toBe(200);
  };
  expect((await send(payload(id))).status).toBe(202);
  await alarm();
  expect(await phase(id)).toBe("completed");
  expect(github.runners.size).toBe(0);
  expect(gcp.inserts).toHaveLength(0);
  await vi.waitUntil(async () => gcp.instances.size === 0 && (await permits()).length === 0, { timeout: 5000 });
  expect(await permits()).toEqual([]);
});

it("reconciles a runner's own lease release on the alarm without a completion webhook", async () => {
  const first = ++seq;
  const second = ++seq;
  await expectJob(first, "provisioned");
  await expectJob(second, "waiting");
  expect((await send(payload(first, "in_progress", runnerName(first)))).status).toBe(200);
  github.responses.set(jobPath(first), { status: 200, body: { id: first, status: "completed" } });
  await releaseVm();
  await alarm();
  expect(await phase(first)).toBe("completed");
  expect(github.paths.slice(-2)).toEqual([jobPath(second), REGISTER]);
  expect(gcp.inserts).toHaveLength(2);
  expect(gcp.instances.size).toBe(1);
});

async function releaseVm() {
  const [vm] = gcp.instances.values();
  const encoded = /cloudlease_write '\/etc\/cloudlease\/lease\.json' 0600 '([A-Za-z0-9+/=]+)'/.exec(vm?.startupScript ?? "")?.[1];
  if (!encoded) throw new Error("missing lease file");
  const lease: unknown = JSON.parse(atob(encoded));
  if (!lease || typeof lease !== "object" || !("lease_id" in lease) || typeof lease.lease_id !== "string"
    || !("token" in lease) || typeof lease.token !== "string") throw new Error("invalid lease file");
  const released = await call("POST", `/v1/leases/${lease.lease_id}/release`, lease.token, { reason: "done" });
  expect(released.status).toBe(202);
}

it("drops a deferred job if its actor is no longer allowed", async () => {
  const id = ++seq;
  github.responses.set(RUN, { status: 503, body: {} });
  await expectJob(id, "waiting");
  await runInDurableObject(jobs(), (_, state) => {
    state.storage.sql.exec("UPDATE github_jobs SET phase=json_set(phase,'$.next_retry_at',0)");
  });
  env.GITHUB_ACTIONS_CONFIG = { ...config, allowed_actors: ["other"] };
  expect(await runDurableObjectAlarm(jobs())).toBe(true);
  expect(github.paths).toEqual([RUN]);
  const reason = await runInDurableObject(jobs(), (_, state) =>
    state.storage.sql.exec("SELECT json_extract(phase,'$.reason') AS reason FROM github_jobs").one().reason,
  );
  expect(reason).toBe("policy_rejected");
});

it("prunes expired tombstones and deletes the last alarm", async () => {
  await expectJob(++seq, "completed", "completed");
  await runInDurableObject(jobs(), (_, state) => {
    state.storage.sql.exec("UPDATE github_jobs SET phase=json_set(phase,'$.completed_at',0)");
  });
  expect(await runDurableObjectAlarm(jobs())).toBe(true);
  await runInDurableObject(jobs(), async (_, state) => {
    expect(state.storage.sql.exec("SELECT COUNT(*) AS count FROM github_jobs").one().count).toBe(0);
    expect(await state.storage.getAlarm()).toBeNull();
  });
});

it("keeps one queued job and rejects excess work when the queue is full", async () => {
  const active = ++seq;
  const waiting = ++seq;
  await expectJob(active, "provisioned");
  await expectJob(waiting, "waiting");
  await expectJob(++seq, "queue_full");
  expect(github.paths).toEqual([RUN, PR, jobPath(active), REGISTER]);
  await expectJob(active, "completed", "completed");
  expect(github.paths.slice(-2)).toEqual([`${ROOT}/actions/jobs/${waiting}`, REGISTER]);
});

it("reports broken machine settings separately from absent GitHub settings", async () => {
  const saved = env.MACHINES_CONFIG;
  try {
    env.MACHINES_CONFIG = { apps: {} };
    const broken = await call("GET", "/v1/health", null);
    expect(broken.status).toBe(503);
    expect(await broken.json()).toMatchObject({ config: false, github_actions: false });
    delete env.GITHUB_ACTIONS_CONFIG;
    delete env.GITHUB_ACTIONS_TOKEN;
    delete env.GITHUB_WEBHOOK_SECRET;
    delete env.GITHUB_API_BASE;
    const absent = await call("GET", "/v1/health", null);
    expect(await absent.json()).toMatchObject({ config: false, github_actions: null });
  } finally {
    env.MACHINES_CONFIG = saved;
  }
});

it("authenticates before reading a broken App key", async () => {
  delete env.GITHUB_ACTIONS_TOKEN;
  env.GITHUB_APP_ID = "123";
  env.GITHUB_APP_PRIVATE_KEY = "malformed";
  expect((await send(payload(++seq), "workflow_job", "sha256=" + "0".repeat(64))).status).toBe(401);
  expect((await send(payload(++seq))).status).toBe(503);
  expect(github.paths).toEqual([]);
});

it("returns 202 with only a durable queue entry before the alarm", async () => {
  const id = ++seq;
  const response = await send(payload(id));
  expect(response.status).toBe(202);
  expect(await response.json()).toEqual({ status: "enqueued" });
  expect(await phase(id)).toBe("waiting");
  expect(github.paths).toEqual([]);
  expect(gcp.log).toEqual([]);
  expect(aws.fleets).toEqual([]);
  expect(await permits()).toEqual([]);
  await alarm();
  expect(github.paths).toEqual([RUN, PR, jobPath(id), REGISTER]);
  expect(gcp.instances.size).toBe(1);
});

it("releases the executor when two matrix shards exchange runners", async () => {
  env.GITHUB_ACTIONS_CONFIG = { ...config, max_concurrent_jobs: 2 };
  const a = ++seq;
  const b = ++seq;
  await expectJob(a, "provisioned");
  const original = [...gcp.instances.keys()];
  await expectJob(b, "provisioned");
  expect(gcp.instances.size).toBe(2);
  expect((await send(payload(a, "in_progress", runnerName(b), 12))).status).toBe(200);
  expect((await send(payload(b, "in_progress", runnerName(a), 11))).status).toBe(200);
  expect((await send(payload(a, "completed", runnerName(b), 12))).status).toBe(200);
  expect(gcp.instances.size).toBe(2);
  await alarm();
  await vi.waitUntil(() => gcp.instances.size === 1);
  expect([...gcp.instances.keys()]).toEqual(original);
  await expectJob(a, "duplicate");
  expect((await send(payload(b, "completed", runnerName(a), 11))).status).toBe(200);
  await alarm();
  await vi.waitUntil(() => gcp.instances.size === 0);
});

it.each([true, false])("requires successful idle deletion on cancellation, busy=%s", async (busy) => {
  const id = ++seq;
  await expectJob(id, "provisioned");
  if (busy) github.busy.add(11);
  expect((await send(payload(id, "completed"))).status).toBe(200);
  expect(github.paths).not.toContain(runnerPath(11));
  await alarm();
  expect(github.paths.at(-1)).toBe(runnerPath(11));
  expect(github.runners.has(11)).toBe(busy);
  if (busy) {
    expect(gcp.instances.size).toBe(1);
    expect((await send(payload(++seq, "completed", runnerName(id), 11))).status).toBe(200);
    await alarm();
  }
  await vi.waitUntil(() => gcp.instances.size === 0);
});

it("retries a failed boot with a new registration and ignores the old attempt", async () => {
  const id = ++seq;
  await expectJob(id, "provisioned");
  expect(github.runners.get(11)).toBe(runnerName(id));
  await releaseVm();
  await alarm();
  expect(await phase(id)).toBe("waiting");
  expect(github.paths.at(-1)).toBe(runnerPath(11));
  expect(github.runners.size).toBe(0);
  await retry(id);
  expect(github.runners.get(12)).toBe(runnerName(id, 2));
  expect((await send(payload(++seq, "completed", runnerName(id), 11))).status).toBe(200);
  await alarm();
  expect(gcp.instances.size).toBe(1);
});

it.each([403, 429])("honors the GitHub retry delay on %s", async (status) => {
  const id = ++seq;
  github.responses.set(RUN, { status, headers: { "retry-after": "83" }, body: {} });
  const before = Date.now();
  await expectJob(id, "waiting");
  const at = await runInDurableObject(jobs(), (_, state) =>
    state.storage.sql.exec("SELECT json_extract(phase,'$.next_retry_at') AS at FROM github_jobs").one().at);
  expect(at).toBeGreaterThanOrEqual(before + 83_000);
  expect(at).toBeLessThanOrEqual(Date.now() + 83_000);
  github.responses.clear();
  await retry(id);
});

it("retries a 403 with no requests remaining", async () => {
  const id = ++seq;
  github.responses.set(PR, { status: 403, headers: { "x-ratelimit-remaining": "0" }, body: {} });
  await expectJob(id, "waiting");
  github.responses.clear();
  await retry(id);
});

it.each(["enabled", "no-config", "no-token"])("drains release after Run recovery with %s", async (mode) => {
  const id = ++seq;
  await expectJob(id, "provisioned");
  const owner = [...gcp.instances.values()][0]?.labels["clm-owner"];
  if (!owner) throw new Error("missing run owner");
  const stub = env.RUNS.getByName(owner);
  const record = await runInDurableObject(stub, (_, state) => {
    const row = state.storage.sql.exec("SELECT record FROM machines_run").one();
    if (typeof row.record !== "string") throw new Error("missing run");
    state.storage.sql.exec("UPDATE machines_run SET record='{}'");
    return row.record;
  });
  await expectJob(id, "completed", "completed");
  const work = () => runInDurableObject(jobs(), (_, state) =>
    state.storage.sql.exec("SELECT json_array_length(items) AS n FROM github_cleanup").one().n);
  expect(await work()).toBe(1);
  expect(gcp.instances.size).toBe(1);
  await runInDurableObject(stub, (_, state) => {
    state.storage.sql.exec("UPDATE machines_run SET record=?", record);
  });
  if (mode === "no-config") delete env.GITHUB_ACTIONS_CONFIG;
  if (mode === "no-token") delete env.GITHUB_ACTIONS_TOKEN;
  await alarm();
  expect(await work()).toBe(1);
  await runInDurableObject(jobs(), (_, state) => {
    state.storage.sql.exec("UPDATE github_cleanup SET items=json_set(items,'$[0].retry_at',0)");
  });
  await alarm();
  expect(await work()).toBe(0);
  await vi.waitUntil(() => gcp.instances.size === 0);
});

it("keeps a throttled idle check pending across early alarms", async () => {
  const id = ++seq;
  await expectJob(id, "provisioned");
  github.responses.set(runnerPath(11), { status: 429, headers: { "retry-after": "120" }, body: {} });
  expect((await send(payload(id, "completed"))).status).toBe(200);
  await alarm();
  github.responses.clear();
  await alarm();
  expect(github.paths.filter((p) => p === runnerPath(11))).toHaveLength(1);
  expect(gcp.instances.size).toBe(1);
  await runInDurableObject(jobs(), (_, state) => {
    state.storage.sql.exec("UPDATE github_cleanup SET items=json_set(items,'$[0].retry_at',0)");
  });
  await alarm();
  await vi.waitUntil(() => gcp.instances.size === 0);
});

it("replaces the only runner when another job takes it", async () => {
  const a = ++seq;
  const b = ++seq;
  await expectJob(a, "provisioned");
  await expectJob(b, "waiting");
  expect((await send(payload(b, "in_progress", runnerName(a), 11))).status).toBe(200);
  expect(await phase(b)).toBe("running");
  expect((await send(payload(b, "completed", runnerName(a), 11))).status).toBe(200);
  await alarm();
  expect(await phase(a)).toBe("waiting");
  expect(github.runners.get(12)).toBe(runnerName(a, 2));
  expect(gcp.inserts).toHaveLength(2);
  expect((await send(payload(a, "completed", runnerName(a, 2), 12))).status).toBe(200);
  await alarm();
  await vi.waitUntil(() => gcp.instances.size === 0);
});

it("recovers a lost registration response by exact name", async () => {
  const id = ++seq;
  github.loseRegistrationResponse = true;
  await expectJob(id, "waiting");
  expect(github.requests.at(-2)?.url).toBe(`${API}${ROOT}/actions/runners?name=${runnerName(id)}`);
  expect(github.paths.at(-1)).toBe(runnerPath(11));
  expect(github.runners.size).toBe(0);
  expect(gcp.inserts).toHaveLength(0);
});

it.each([401, 403])("alerts once on DELETE %s and releases the failed run", async (status) => {
  const id = ++seq;
  github.responses.set(runnerPath(11), { status, body: {} });
  exhaustGcp();
  aws.noCapacity.add("us-east-1a");
  aws.noCapacity.add("us-east-1b");
  await expectJob(id, "waiting");
  await alarm();
  expect(github.paths.filter((p) => p === runnerPath(11))).toHaveLength(1);
  expect(ntfy.sent.filter((a) => a.title === "GitHub runner cleanup failed")).toEqual([
    expect.objectContaining({ priority: "3" }),
  ]);
  expect(await permits()).toEqual([]);
  const count = await runInDurableObject(jobs(), (_, state) =>
    state.storage.sql.exec("SELECT json_array_length(items) AS n FROM github_cleanup").one().n);
  expect(count).toBe(0);
});

it("uses a live job assignment when the in-progress delivery is missing", async () => {
  env.GITHUB_ACTIONS_CONFIG = { ...config, max_concurrent_jobs: 2 };
  const a = ++seq;
  const b = ++seq;
  await expectJob(a, "provisioned");
  github.responses.set(jobPath(b), { status: 200, body: { id: b, status: "in_progress", runner_name: runnerName(a), runner_id: 11 } });
  await expectJob(b, "running");
  expect(github.runners.get(12)).toBe(runnerName(a, 2));
  expect((await send(payload(b, "completed"))).status).toBe(200);
  await alarm();
  await vi.waitUntil(() => gcp.instances.size === 1);
});

async function retryAt(id: number) {
  return runInDurableObject(jobs(), (_, state) =>
    state.storage.sql.exec("SELECT json_extract(phase,'$.next_retry_at') AS at FROM github_jobs WHERE job_id=?", String(id)).one().at);
}

async function makeDue() {
  await runInDurableObject(jobs(), (_, state) => {
    state.storage.sql.exec("UPDATE github_jobs SET phase=json_set(phase,'$.next_retry_at',0)");
  });
}

it("refuses a client token for the runner app", async () => {
  const saved = env.CLIENT_TOKENS;
  try {
    env.CLIENT_TOKENS = JSON.stringify({ "github-actions": "a".repeat(64) });
    const response = await call("GET", "/v1/health", null);
    expect(response.status).toBe(503);
    expect(await response.json()).toMatchObject({ github_actions: false });
  } finally {
    env.CLIENT_TOKENS = saved;
  }
});

it("ignores unrelated hosted jobs without a row or alarm", async () => {
  const job = payload(++seq, "in_progress", "GitHub Actions 1");
  job.workflow_job.labels = ["ubuntu-24.04"];
  expect(await (await send(job)).json()).toEqual({ status: "ignored" });
  await runInDurableObject(jobs(), async (_, state) => {
    expect(state.storage.sql.exec("SELECT count(*) AS n FROM github_jobs").one().n).toBe(0);
    expect(await state.storage.getAlarm()).toBeNull();
  });
});

it("limits alarm work to four claims and shares each installation token for one pass", async () => {
  useApp();
  env.GITHUB_ACTIONS_CONFIG = { ...config, max_concurrent_jobs: 5, max_pending_jobs: 5 };
  await runInDurableObject(gateStub(), (_, state) => {
    state.storage.sql.exec("INSERT INTO cloudlease_permits VALUES ('busy','other',1,100,?,'active')", Date.now() + 600_000);
  });
  const first = ++seq;
  for (let i = 0; i < 5; i++) expect((await send(payload(first + i))).status).toBe(202);
  seq += 4;
  const start = Date.now();
  await alarm();
  expect(github.paths.filter(p => p === INSTALL)).toHaveLength(1);
  expect(github.paths.filter(p => p === RUN)).toHaveLength(4);
  expect(github.paths).not.toContain(REGISTER);
  expect(await retryAt(first)).toBeGreaterThanOrEqual(start + 60_000);
  expect(await retryAt(first + 4)).toBeLessThanOrEqual(start);
  await alarm();
  expect(github.paths.filter(p => p === INSTALL)).toHaveLength(2);
  expect(github.paths.filter(p => p === RUN)).toHaveLength(5);
  await makeDue();
  await alarm();
  expect(await retryAt(first)).toBeGreaterThanOrEqual(start + 120_000);
  expect(gcp.inserts).toHaveLength(0);
});

it("alerts once at queue expiry and retries unknown statuses", async () => {
  const id = ++seq;
  github.responses.set(jobPath(id), { status: 200, body: { id, status: "waiting" } });
  await expectJob(id, "waiting");
  expect(ntfy.sent).toHaveLength(0);
  await runInDurableObject(jobs(), (_, state) => {
    state.storage.sql.exec("UPDATE github_jobs SET phase=json_set(phase,'$.pending.expires_at',0)");
  });
  await alarm();
  await alarm();
  expect(await phase(id)).toBe("completed");
  expect(ntfy.sent).toEqual([expect.objectContaining({ priority: "3", title: "GitHub queue expired", body: `${REPO} job ${id} expired before pickup` })]);
});

it("recovers a lost busy runner after one early queued delivery", async () => {
  const id = ++seq;
  await expectJob(id, "provisioned");
  expect((await send(payload(id, "in_progress", runnerName(id)))).status).toBe(200);
  await releaseVm();
  await expectJob(id, "duplicate");
  await alarm();
  expect(github.runners.get(12)).toBe(runnerName(id, 2));
  expect(github.paths.slice(-5)).toEqual([jobPath(id), RUN, PR, jobPath(id), REGISTER]);
});

it("recovers a lost busy runner when GitHub still reports in_progress until a later queued delivery", async () => {
  const id = ++seq;
  await expectJob(id, "provisioned");
  expect((await send(payload(id, "in_progress", runnerName(id)))).status).toBe(200);
  github.responses.set(jobPath(id), { status: 200, body: { id, status: "in_progress", runner_name: runnerName(id) } });
  await releaseVm();
  await alarm();
  expect(await phase(id)).toBe("lost_executor");
  github.responses.delete(jobPath(id));
  await expectJob(id, "provisioned");
  expect(github.runners.get(12)).toBe(runnerName(id, 2));
});

it("handles unassigned webhooks with runner_id 0 and empty runner_name", async () => {
  const id = ++seq;
  const queued = payload(id, "queued", "", 0);
  expect((await send(queued)).status).toBe(202);
  await alarm();
  expect(gcp.instances.size).toBe(1);
  expect(ntfy.sent).toEqual([]);
  const canceled = payload(id, "completed", "", 0);
  expect((await send(canceled)).status).toBe(200);
  await alarm();
  await vi.waitUntil(() => gcp.instances.size === 0);
});

it("deduplicates repeated burst create-failure and API alerts across runs", async () => {
  env.GITHUB_ACTIONS_CONFIG = { ...config, max_concurrent_jobs: 4, max_pending_jobs: 4 };
  github.responses.set(PR, { status: 401, body: { message: "Bad credentials" } });
  const a = ++seq;
  const b = ++seq;
  expect((await send(payload(a))).status).toBe(202);
  expect((await send(payload(b))).status).toBe(202);
  await alarm();
  expect(ntfy.sent.filter((m) => m.title === "GitHub runner authorization failed")).toHaveLength(1);

  github.responses.clear();
  ntfy.sent.length = 0;
  exhaustGcp();
  aws.noCapacity.add("us-east-1a");
  aws.noCapacity.add("us-east-1b");
  const c = ++seq;
  const d = ++seq;
  expect((await send(payload(c))).status).toBe(202);
  expect((await send(payload(d))).status).toBe(202);
  await alarm();
  expect(ntfy.sent.filter((m) => m.title.startsWith("cloudlease: machine create failed"))).toHaveLength(2);
  expect(ntfy.sent.filter((m) => m.body.includes("class gcp-spot"))).toHaveLength(1);
  expect(ntfy.sent.filter((m) => m.body.includes("class spot"))).toHaveLength(1);
});

it("clears the alert cooldown when ntfy delivery fails so a later alert can deliver", async () => {
  env.GITHUB_ACTIONS_CONFIG = { ...config, max_concurrent_jobs: 4, max_pending_jobs: 4 };
  github.responses.set(PR, { status: 401, body: { message: "Bad credentials" } });
  ntfy.status = 503;
  const a = ++seq;
  expect((await send(payload(a))).status).toBe(202);
  await alarm();
  expect(ntfy.sent).toHaveLength(1);

  ntfy.status = 200;
  ntfy.sent.length = 0;
  const b = ++seq;
  expect((await send(payload(b))).status).toBe(202);
  await alarm();
  expect(ntfy.sent.filter((m) => m.title === "GitHub runner authorization failed")).toHaveLength(1);
});

it("exposes operator-only GitHub runner metrics with cold start, cache steps and estimated GCP Spot cost", async () => {
  const OPERATOR = "operator-test";
  await runInDurableObject(env.RUN_INDEX.get(env.RUN_INDEX.idFromName("global")), async (_, state) => {
    await state.storage.deleteAll();
  });

  // auth and query validation
  expect((await call("GET", "/v1/github/metrics", null)).status).toBe(401);
  expect((await call("GET", "/v1/github/metrics", CLIENT)).status).toBe(403);
  expect((await call("GET", "/v1/github/metrics?provider=bogus", OPERATOR)).status).toBe(400);

  const nowMs = Date.now();
  const sinceIso = new Date(nowMs - 10 * MINUTE).toISOString();
  const createdAt = new Date(nowMs - 180_000).toISOString();
  const startedAt = new Date(nowMs - 120_000).toISOString();
  const restoreStart = new Date(nowMs - 115_000).toISOString();
  const restoreEnd = new Date(nowMs - 100_000).toISOString();
  const saveStart = new Date(nowMs - 20_000).toISOString();
  const saveEnd = new Date(nowMs - 10_000).toISOString();
  const completedAt = new Date(nowMs - 5_000).toISOString();

  const id = ++seq;
  const queued = payload(id, "queued");
  Object.assign(queued.workflow_job, { created_at: createdAt });
  expect((await send(queued)).status).toBe(202);
  await alarm();
  expect(gcp.instances.size).toBe(1);

  // renew lease to stamp first_renewed_at (VM cold start to heartbeat)
  const vm = [...gcp.instances.values()][0];
  const encoded = /cloudlease_write '\/etc\/cloudlease\/lease\.json' 0600 '([A-Za-z0-9+/=]+)'/.exec(vm?.startupScript ?? "")?.[1];
  expect(encoded).toBeTruthy();
  const lease = JSON.parse(atob(encoded!)) as { lease_id: string; token: string };
  expect((await call("POST", `/v1/leases/${lease.lease_id}/renew`, lease.token, {})).status).toBe(200);

  const running = payload(id, "in_progress", runnerName(id), 11);
  Object.assign(running.workflow_job, { created_at: createdAt, started_at: startedAt });
  expect((await send(running)).status).toBe(200);

  const completed = payload(id, "completed", runnerName(id), 11);
  Object.assign(completed.workflow_job, {
    created_at: createdAt,
    started_at: startedAt,
    completed_at: completedAt,
    conclusion: "success",
    steps: [
      { name: "Run Swatinem/rust-cache@d1527c8f", conclusion: "success", started_at: restoreStart, completed_at: restoreEnd },
      { name: "Run cargo test", conclusion: "success", started_at: restoreEnd, completed_at: saveStart },
      { name: "Post Run Swatinem/rust-cache@d1527c8f", conclusion: "success", started_at: saveStart, completed_at: saveEnd },
    ],
  });
  expect((await send(completed)).status).toBe(200);
  await alarm();
  await vi.waitUntil(() => gcp.instances.size === 0);

  const res = await call(
    "GET",
    `/v1/github/metrics?since=${encodeURIComponent(sinceIso)}&repo=${encodeURIComponent(REPO)}&provider=gcp`,
    OPERATOR,
  );
  expect(res.status).toBe(200);
  const report = await res.json() as {
    complete: boolean;
    timing: {
      queue_to_job_start: { samples: number; p50_secs?: number };
      job_total_duration: { samples: number; p50_secs?: number };
      job_execution_duration: { samples: number; p50_secs?: number };
      workflow_run_wall_clock: { samples: number; p50_secs?: number };
      completed_workflow_runs: number;
    };
    cold_start: {
      claim_to_provisioned: { samples: number };
      vm_create_to_first_heartbeat: { samples: number };
      vm_create_to_job_pickup: { samples: number };
    };
    cost: {
      pricing_basis: string;
      total_estimated_ceiling_usd: string;
      total_actual_usd?: string;
      cost_per_successful_job_estimated_usd?: string;
      cost_per_successful_job_complete: boolean;
    };
    reliability: {
      total_jobs: number;
      successful_jobs: number;
      spot_interruptions: number;
      answered_runner_vms: number;
    };
    cache: {
      jobs_with_step_data: number;
      jobs_with_cache_steps: number;
      restore_duration: { samples: number; p50_secs?: number };
      save_duration: { samples: number; p50_secs?: number };
      hit_rate_measurable: boolean;
    };
    missing_data: {
      unanswered_runs: number;
      runs_without_actual_billing: number;
      runners_missing_first_heartbeat: number;
    };
    by_class: Array<{ provider: string; class: string; successful_jobs: number }>;
  };

  expect(report.complete).toBe(true);
  expect(report.timing.queue_to_job_start).toMatchObject({ samples: 1, p50_secs: 60 });
  expect(report.timing.job_total_duration).toMatchObject({ samples: 1, p50_secs: 175 });
  expect(report.timing.job_execution_duration).toMatchObject({ samples: 1, p50_secs: 115 });
  expect(report.timing.workflow_run_wall_clock).toMatchObject({ samples: 1, p50_secs: 175 });
  expect(report.timing.completed_workflow_runs).toBe(1);
  expect(report.cold_start.claim_to_provisioned.samples).toBe(1);
  expect(report.cold_start.vm_create_to_first_heartbeat.samples).toBe(1);
  expect(report.cost.pricing_basis).toBe("estimated_ceiling_only");
  expect(report.cost.total_actual_usd).toBeUndefined();
  expect(Number(report.cost.total_estimated_ceiling_usd)).toBeGreaterThan(0);
  expect(report.cost.cost_per_successful_job_estimated_usd).toBe(report.cost.total_estimated_ceiling_usd);
  expect(report.cost.cost_per_successful_job_complete).toBe(true);
  expect(report.reliability).toMatchObject({
    total_jobs: 1,
    successful_jobs: 1,
    spot_interruptions: 0,
    answered_runner_vms: 1,
  });
  expect(report.cache).toMatchObject({
    jobs_with_step_data: 1,
    jobs_with_cache_steps: 1,
    restore_duration: { samples: 1, p50_secs: 15 },
    save_duration: { samples: 1, p50_secs: 10 },
    hit_rate_measurable: false,
  });
  expect(report.missing_data).toMatchObject({
    unanswered_runs: 0,
    runs_without_actual_billing: 1,
    runners_missing_first_heartbeat: 0,
  });
  expect(report.by_class).toEqual([
    expect.objectContaining({ provider: "gcp", class: "gcp-spot", successful_jobs: 1 }),
  ]);

  // unconfigured GitHub Actions returns 404
  delete env.GITHUB_ACTIONS_CONFIG;
  delete env.GITHUB_WEBHOOK_SECRET;
  delete env.GITHUB_ACTIONS_TOKEN;
  delete env.GITHUB_API_BASE;
  expect((await call("GET", "/v1/github/metrics", OPERATOR)).status).toBe(404);
});

it("tracks Spot interruption waste, retries and combined cost per successful job", async () => {
  const OPERATOR = "operator-test";
  await runInDurableObject(env.RUN_INDEX.get(env.RUN_INDEX.idFromName("global")), async (_, state) => {
    await state.storage.deleteAll();
  });
  const sinceIso = new Date(Date.now() - 10 * MINUTE).toISOString();

  const id = ++seq;
  await expectJob(id, "provisioned");
  expect((await send(payload(id, "in_progress", runnerName(id, 1), 11))).status).toBe(200);

  // simulate GCP Spot preemption on the first runner VM
  const firstVm = [...gcp.instances.values()][0];
  if (!firstVm) throw new Error("missing first VM");
  const encoded = /cloudlease_write '\/etc\/cloudlease\/lease\.json' 0600 '([A-Za-z0-9+/=]+)'/.exec(firstVm.startupScript ?? "")?.[1];
  const firstLease = JSON.parse(atob(encoded!)) as { lease_id: string };
  const firstRunId = firstLease.lease_id.slice(0, firstLease.lease_id.lastIndexOf("-"));
  gcp.instances.delete(firstVm.id);
  await backdateMachine({ lease_id: firstLease.lease_id, run_id: firstRunId } as never, 3 * MINUTE);
  await runDurableObjectAlarm(runStub(firstRunId));

  // coordinator reconciles the interrupted runner, re-queues the job and launches attempt 2
  await alarm();
  expect(gcp.instances.size).toBe(1);
  expect(github.runners.get(12)).toBe(runnerName(id, 2));

  // attempt 2 picks up and succeeds
  expect((await send(payload(id, "in_progress", runnerName(id, 2), 12))).status).toBe(200);
  const done = payload(id, "completed", runnerName(id, 2), 12);
  Object.assign(done.workflow_job, { conclusion: "success" });
  expect((await send(done)).status).toBe(200);
  await alarm();
  await vi.waitUntil(() => gcp.instances.size === 0);

  const res = await call(
    "GET",
    `/v1/github/metrics?since=${encodeURIComponent(sinceIso)}&provider=gcp`,
    OPERATOR,
  );
  expect(res.status).toBe(200);
  const report = await res.json() as {
    complete: boolean;
    cost: {
      total_estimated_ceiling_usd: string;
      cost_per_successful_job_estimated_usd?: string;
      spot_interrupted_runs_estimated_usd: string;
      successful_job_runs_estimated_usd: string;
    };
    reliability: {
      successful_jobs: number;
      answered_runner_vms: number;
      spot_interruptions: number;
      spot_interruption_rate_bps?: number;
      jobs_with_retries: number;
      total_retry_attempts: number;
      requeued_after_executor_loss: number;
    };
    compute_time: {
      total_vm_secs: number;
      spot_interrupted_secs: number;
      wasted_infra_secs: number;
      productive_success_secs: number;
      failed_or_cancelled_job_secs: number;
      in_progress_or_other_secs: number;
    };
  };

  expect(report.complete).toBe(true);
  expect(report.reliability).toMatchObject({
    successful_jobs: 1,
    answered_runner_vms: 2,
    spot_interruptions: 1,
    spot_interruption_rate_bps: 5000,
    jobs_with_retries: 1,
    total_retry_attempts: 1,
    requeued_after_executor_loss: 1,
  });
  expect(Number(report.cost.spot_interrupted_runs_estimated_usd)).toBeGreaterThan(0);
  expect(Number(report.cost.successful_job_runs_estimated_usd)).toBeGreaterThan(0);
  // cost per successful job includes BOTH the interrupted attempt and the successful retry
  expect(report.cost.cost_per_successful_job_estimated_usd).toBe(report.cost.total_estimated_ceiling_usd);
  expect(Number(report.cost.total_estimated_ceiling_usd)).toBeGreaterThan(
    Number(report.cost.successful_job_runs_estimated_usd),
  );
  expect(report.compute_time.spot_interrupted_secs).toBeGreaterThan(0);
  expect(
    report.compute_time.productive_success_secs +
      report.compute_time.wasted_infra_secs +
      report.compute_time.failed_or_cancelled_job_secs +
      report.compute_time.in_progress_or_other_secs,
  ).toBe(report.compute_time.total_vm_secs);
});

it("keeps active jobs across narrow since windows, avoids false boot failures, attributes stockouts to GCP, and closes expired lost-executor jobs", async () => {
  const OPERATOR = "operator-test";
  await runInDurableObject(env.RUN_INDEX.get(env.RUN_INDEX.idFromName("global")), async (_, state) => {
    await state.storage.deleteAll();
  });

  // 1. Healthy starting VM whose last update is backdated before `since`
  const activeId = ++seq;
  await expectJob(activeId, "provisioned");
  const narrowSince = new Date(Date.now() - 10_000).toISOString();
  await runInDurableObject(jobs(), (_, state) => {
    state.storage.sql.exec("UPDATE github_job_metrics SET updated_at = updated_at - 600000");
    state.storage.sql.exec("UPDATE github_runner_metrics SET updated_at = updated_at - 600000");
  });
  const activeRes = await call(
    "GET",
    `/v1/github/metrics?since=${encodeURIComponent(narrowSince)}`,
    OPERATOR,
  );
  expect(activeRes.status).toBe(200);
  const activeReport = await activeRes.json() as {
    reliability: { total_jobs: number; boot_or_provision_failures: number };
    compute_time: { boot_or_provision_failed_secs: number; wasted_infra_secs: number };
    missing_data: { legacy_untracked_runs: number };
  };
  expect(activeReport.reliability.total_jobs).toBe(1);
  expect(activeReport.reliability.boot_or_provision_failures).toBe(0);
  expect(activeReport.compute_time.boot_or_provision_failed_secs).toBe(0);
  expect(activeReport.compute_time.wasted_infra_secs).toBe(0);
  expect(activeReport.missing_data.legacy_untracked_runs).toBe(0);

  // 2. Expire a LostExecutor job and confirm metrics close it cleanly
  expect((await send(payload(activeId, "in_progress", runnerName(activeId, 1), 11))).status).toBe(200);
  github.responses.set(jobPath(activeId), {
    status: 200,
    body: { id: activeId, status: "in_progress", runner_name: runnerName(activeId, 1) },
  });
  await releaseVm();
  await alarm();
  expect(await phase(activeId)).toBe("lost_executor");
  await runInDurableObject(jobs(), (_, state) => {
    state.storage.sql.exec("UPDATE github_jobs SET phase=json_set(phase,'$.pending.expires_at',0)");
  });
  await alarm();
  const expiredRes = await call(
    "GET",
    `/v1/github/metrics?since=${encodeURIComponent(new Date(Date.now() - 10 * MINUTE).toISOString())}`,
    OPERATOR,
  );
  const expiredReport = await expiredRes.json() as {
    reliability: { in_progress_jobs: number; other_completed_jobs: number };
    timing: { in_progress_workflow_runs: number; completed_workflow_runs: number };
  };
  expect(expiredReport.reliability.in_progress_jobs).toBe(0);
  expect(expiredReport.reliability.other_completed_jobs).toBe(1);
  expect(expiredReport.timing.in_progress_workflow_runs).toBe(0);
  expect(expiredReport.timing.completed_workflow_runs).toBe(1);

  // 3. GCP stockout falling back to AWS credits stockout to GCP (visible under provider=gcp)
  github.responses.clear();
  await runInDurableObject(jobs(), async (_, state) => {
    await state.storage.deleteAll();
  });
  await runInDurableObject(env.RUN_INDEX.get(env.RUN_INDEX.idFromName("global")), async (_, state) => {
    await state.storage.deleteAll();
  });
  exhaustGcp();
  const stockoutId = ++seq;
  expect((await send(payload(stockoutId, "queued"))).status).toBe(202);
  await alarm();
  expect(aws.instances.size).toBe(1);

  const gcpStockoutRes = await call(
    "GET",
    `/v1/github/metrics?since=${encodeURIComponent(new Date(Date.now() - 10 * MINUTE).toISOString())}&provider=gcp`,
    OPERATOR,
  );
  expect(gcpStockoutRes.status).toBe(200);
  const gcpStockout = await gcpStockoutRes.json() as {
    reliability: { stockout_fallbacks: number };
    by_class: Array<{ provider: string; class: string; stockouts: number }>;
  };
  expect(gcpStockout.reliability.stockout_fallbacks).toBe(1);
  expect(gcpStockout.by_class).toEqual([
    expect.objectContaining({ provider: "gcp", class: "gcp-spot", stockouts: 1 }),
  ]);

  const awsFallbackRes = await call(
    "GET",
    `/v1/github/metrics?since=${encodeURIComponent(new Date(Date.now() - 10 * MINUTE).toISOString())}&provider=aws`,
    OPERATOR,
  );
  const awsFallback = await awsFallbackRes.json() as {
    reliability: { stockout_fallbacks: number };
    by_class: Array<{ provider: string; class: string; stockouts: number }>;
  };
  expect(awsFallback.reliability.stockout_fallbacks).toBe(0);
  expect(awsFallback.by_class).toEqual([
    expect.objectContaining({ provider: "aws", class: "spot", stockouts: 0 }),
  ]);

  // 4. Expired unowned Running job with pending: null (missed queued webhook) closes in metrics and can be pruned
  await runInDurableObject(jobs(), async (_, state) => {
    await state.storage.deleteAll();
  });
  await runInDurableObject(env.RUN_INDEX.get(env.RUN_INDEX.idFromName("global")), async (_, state) => {
    await state.storage.deleteAll();
  });
  const orphanId = ++seq;
  expect((await send(payload(orphanId, "in_progress", runnerName(orphanId, 1), 99))).status).toBe(200);
  await runInDurableObject(jobs(), (_, state) => {
    state.storage.sql.exec("UPDATE github_jobs SET phase=json_set(phase,'$.expires_at',0)");
  });
  await alarm();
  const orphanRes = await call(
    "GET",
    `/v1/github/metrics?since=${encodeURIComponent(new Date(Date.now() - 10 * MINUTE).toISOString())}`,
    OPERATOR,
  );
  const orphanReport = await orphanRes.json() as {
    reliability: { in_progress_jobs: number; other_completed_jobs: number };
  };
  expect(orphanReport.reliability.in_progress_jobs).toBe(0);
  expect(orphanReport.reliability.other_completed_jobs).toBe(1);
});
