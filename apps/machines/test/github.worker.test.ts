import { runDurableObjectAlarm, runInDurableObject, SELF } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { FakeEc2 } from "./fake-ec2";
import { FakeGcp } from "./fake-gcp";
import { FakeNtfy } from "./fake-ntfy";
import { ACTOR, API, FakeGithub, INSTALL, JIT, PR, REGISTER, REPO, ROOT, RUN, SHA, TOKEN } from "./fake-github";
import { BASE, call, gateStub, permits } from "./support";

declare global {
  namespace Cloudflare {
    interface Env {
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
  allowed_repos: [REPO], allowed_actors: [ACTOR], required_pr_label: "cloudlease-ci",
  max_concurrent_jobs: 1, max_pending_jobs: 1, runner_version: "2.339.0",
  runner_sha256_x64: "f0838d46be1acab720e7d01fdb60ff7b3b5b6c763c3de9d045aadfcbbb4a1599",
  runner_sha256_arm64: "e129f0ffb318df105d5bfe077981e1e064fda500be5e9f115574f490d0e21429",
  labels: {
    "cloudlease-test": { class: "gcp-spot", fallback_classes: ["spot"], max_job_minutes: 30 },
  },
};
const SECRET = "test-webhook-secret";
const jobs = () => env.GITHUB_JOBS.getByName("global");
let github: FakeGithub;
let gcp: FakeGcp;
let aws: FakeEc2;
let seq = 100;

function payload(id: number, action = "queued") {
  return {
    action, repository: { full_name: REPO }, sender: { login: ACTOR }, installation: { id: 12 },
    workflow_job: { id, run_id: 42, name: "build", head_sha: SHA, labels: ["self-hosted", "cloudlease-test"], status: action },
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
  new FakeNtfy().install();
  env.MACHINES_CONFIG.apps["github-actions"] = { classes: ["gcp-spot", "spot"] };
  env.GITHUB_ACTIONS_CONFIG = structuredClone(config);
  env.GITHUB_ACTIONS_TOKEN = TOKEN;
  env.GITHUB_WEBHOOK_SECRET = SECRET;
  env.GITHUB_API_BASE = API;
  await permits();
  await runInDurableObject(gateStub(), (_, state) => {
    state.storage.sql.exec("DELETE FROM cloudlease_permits");
  });
  await runInDurableObject(jobs(), async (_, state) => {
    await state.storage.deleteAll();
    await state.storage.deleteAlarm();
  });
});

afterEach(() => {
  vi.unstubAllGlobals();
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
  delete env.GITHUB_ACTIONS_TOKEN;
  await health(503, false);
  expect((await send({}, "ping")).status).toBe(503);
  delete env.GITHUB_ACTIONS_CONFIG;
  delete env.GITHUB_WEBHOOK_SECRET;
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
  env.GITHUB_ACTIONS_CONFIG = { ...config, labels: { "cloudlease-test": {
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

async function expectJob(id: number, status: string, action = "queued") {
  const response = await send(payload(id, action));
  expect(await response.json()).toEqual({ status });
  expect(response.status).toBe(["deferred", "failed", "queue_full"].includes(status) ? 202 : 200);
}

it("creates one private Spot runner for a labeled PR, then releases it", async () => {
  const id = ++seq;
  await expectJob(id, "provisioned");
  await expectJob(id, "duplicate");
  expect(github.paths).toEqual([RUN, PR, REGISTER]);
  for (const { headers } of github.requests) {
    expect(headers.get("Authorization")).toBe(`Bearer ${TOKEN}`);
    expect(headers.get("Accept")).toBe("application/vnd.github+json");
    expect(headers.get("User-Agent")).toBe("cloudlease-machines");
    expect(headers.get("X-GitHub-Api-Version")).toBe("2022-11-28");
  }
  expect(github.requests.at(-1)?.body).toMatchObject({
    name: `cloudlease-gha-${id}`, labels: ["self-hosted", "linux", "cloudlease-test"],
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

it("scopes an App installation token for workflow dispatch", async () => {
  delete env.GITHUB_ACTIONS_TOKEN;
  env.GITHUB_APP_ID = "1234";
  const key: unknown = JSON.parse(env.GCP_SERVICE_ACCOUNT_KEY);
  if (!key || typeof key !== "object" || !("private_key" in key) || typeof key.private_key !== "string") throw new Error("missing test RSA key");
  env.GITHUB_APP_PRIVATE_KEY = key.private_key;
  github.run.event = "workflow_dispatch";
  await expectJob(++seq, "provisioned");
  expect(github.paths).toEqual([INSTALL, RUN, REGISTER]);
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
  await expectJob(++seq, "provisioned");
  expect(gcp.inserts.map(({ zone }) => zone)).toEqual(["us-central1-a", "us-east1-b"]);
  const labels = gcp.inserts[0]?.body.labels;
  if (!labels || typeof labels !== "object" || !("clm-owner" in labels) || typeof labels["clm-owner"] !== "string") {
    throw new Error("missing GCP owner");
  }
  const ended = await runInDurableObject(env.RUNS.getByName(labels["clm-owner"]), (_, state) =>
    state.storage.sql.exec("SELECT json_extract(record, '$.ended.reason') AS reason FROM machines_run").one().reason,
  );
  expect(ended).toBe("requested");
  expect(github.paths).toEqual([RUN, PR, REGISTER]);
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
  await expectJob(second, "deferred");
  expect(github.paths).toEqual([RUN, PR, REGISTER]);
  const path = `${ROOT}/actions/jobs/${second}`;
  github.responses.set(path, { status: 200, body: { id: second, status } });
  await expectJob(first, "completed", "completed");
  expect(github.paths).toEqual([RUN, PR, REGISTER, RUN, PR, path, ...(status === "queued" ? [REGISTER] : [])]);
  await vi.waitUntil(() => gcp.instances.size === (status === "queued" ? 1 : 0), { timeout: 5000 });
});

async function retry(id: number) {
  await runInDurableObject(jobs(), (_, state) => {
    const updated = state.storage.sql.exec(
      "UPDATE github_jobs SET phase=json_set(phase,'$.next_retry_at',0) WHERE job_id=? AND json_extract(phase,'$.phase')='deferred'",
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
  await expectJob(id, "deferred");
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
  await expectJob(id, "deferred");
  expect(aws.fleets).toHaveLength(1);
  expect(await permits()).toEqual([]);
  gcp.outOfStockZones.clear();
  await retry(id);
});

it.each([429, 503])("retries GitHub HTTP %s without premature registration", async (status) => {
  const id = ++seq;
  github.responses.set(RUN, { status, body: {} });
  await expectJob(id, "deferred");
  expect(github.paths).toEqual([RUN]);
  github.responses.clear();
  await retry(id);
});

it("does not retry a permanent GitHub error", async () => {
  const id = ++seq;
  github.responses.set(PR, { status: 403, body: {} });
  await expectJob(id, "failed");
  await expectJob(id, "duplicate");
  expect(github.paths).toEqual([RUN, PR]);
  expect(gcp.inserts).toEqual([]);
});

it("releases the late machine if completion arrives during registration", async () => {
  const id = ++seq;
  github.beforeRegistration = async () => {
    await expectJob(id, "completed", "completed");
  };
  await expectJob(id, "completed");
  expect(gcp.inserts).toHaveLength(1);
  await vi.waitUntil(async () => gcp.instances.size === 0 && (await permits()).length === 0, { timeout: 5000 });
  expect(await permits()).toEqual([]);
});

it("reconciles a runner's own lease release on the alarm without a completion webhook", async () => {
  const first = ++seq;
  const second = ++seq;
  await expectJob(first, "provisioned");
  await expectJob(second, "deferred");
  const [vm] = gcp.instances.values();
  const encoded = /cloudlease_write '\/etc\/cloudlease\/lease\.json' 0600 '([A-Za-z0-9+/=]+)'/.exec(vm?.startupScript ?? "")?.[1];
  if (!encoded) throw new Error("missing lease file");
  const lease: unknown = JSON.parse(atob(encoded));
  if (!lease || typeof lease !== "object" || !("lease_id" in lease) || typeof lease.lease_id !== "string"
    || !("token" in lease) || typeof lease.token !== "string") throw new Error("invalid lease file");
  const released = await call("POST", `/v1/leases/${lease.lease_id}/release`, lease.token, { reason: "done" });
  expect(released.status).toBe(202);
  expect(await runDurableObjectAlarm(jobs())).toBe(true);
  expect(github.paths.slice(-2)).toEqual([`${ROOT}/actions/jobs/${second}`, REGISTER]);
  expect(gcp.inserts).toHaveLength(2);
  expect(gcp.instances.size).toBe(1);
});

it("drops a deferred job if its actor is no longer allowed", async () => {
  const id = ++seq;
  github.responses.set(RUN, { status: 503, body: {} });
  await expectJob(id, "deferred");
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
  await expectJob(waiting, "deferred");
  await expectJob(++seq, "queue_full");
  expect(github.paths).toEqual([RUN, PR, REGISTER]);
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
    const absent = await call("GET", "/v1/health", null);
    expect(await absent.json()).toMatchObject({ config: false, github_actions: null });
  } finally {
    env.MACHINES_CONFIG = saved;
  }
});
