#!/usr/bin/env node
// Drives the machines Worker under a real `wrangler dev` across a crash in the middle of a
// lease, and checks that every lease recovers from the Durable Objects' stored state
//
// The Worker runs against the in-process fake DigitalOcean of fake-provider.mjs, never a
// real provider. Phase one opens two leases, renews one and plants an orphan droplet; then
// wrangler's whole process group is killed with SIGKILL and started again on the same
// --persist-to directory. Phase two checks that the renewed lease still renews and releases,
// that the other lease's alarm deletes its machine at its hard deadline without any request
// waking its run object, that the sweep deletes the orphan but keeps the live machine, and
// that no machine was created twice
//
// Build the Worker first (`pnpm run build:machines`), or run `just machines-restart-smoke`

import { createHash, randomBytes, randomUUID } from "node:crypto";
import { execFileSync, spawn } from "node:child_process";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { appendFile, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { connect, createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { FakeProvider } from "./fake-provider.mjs";

class SmokeFailure extends Error {}

// the step a failure belongs to, so its message says whether recovery or setup broke
let step = "setup";

/** @param {string} message */
function fail(message) {
  throw new SmokeFailure(`[${step}] ${message}`);
}

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
const WRANGLER_BIN = join(REPO_ROOT, "node_modules/wrangler/bin/wrangler.js");
const WORKER_CONFIG = join(REPO_ROOT, "apps/machines/wrangler.jsonc");
const WORKER_BUILD = join(REPO_ROOT, "apps/machines/build/index.js");

const PORT = positiveInt("CLOUDLEASE_SMOKE_PORT", 8797);
// the second lease's run ends this long after it opens; long enough for the restart, short
// enough that the run takes a couple of minutes
const HARD_DEADLINE_SECS = positiveInt("CLOUDLEASE_SMOKE_HARD_DEADLINE_SECS", 75);
// every lease renews within this window, which must outlast the wait for the hard deadline
const HEARTBEAT_TTL_SECS = 600;
if (HARD_DEADLINE_SECS > HEARTBEAT_TTL_SECS / 2) {
  console.error(`restart-smoke: CLOUDLEASE_SMOKE_HARD_DEADLINE_SECS may be at most ${HEARTBEAT_TTL_SECS / 2}`);
  process.exit(2);
}
// how long after a hard deadline the run object's alarm may take to delete the machine
const ALARM_SLACK_MS = 45_000;
const READY_TIMEOUT_MS = 120_000;
const BASE = `http://127.0.0.1:${PORT}`;
const CLASS = "smoke-small";
const APP = "smoke";
// a generation no create was given, so no lease claims a droplet tagged with it
const ORPHAN_GENERATION = 99;

/** @param {string} message */
function log(message) {
  console.log(`restart-smoke: ${message}`);
}

/**
 * @param {string} name
 * @param {number} fallback
 */
function positiveInt(name, fallback) {
  const raw = process.env[name];
  if (raw === undefined || raw === "") {
    return fallback;
  }
  const value = Number(raw);
  if (!Number.isInteger(value) || value <= 0) {
    console.error(`restart-smoke: ${name} must be a positive whole number, not ${JSON.stringify(raw)}`);
    process.exit(2);
  }
  return value;
}

const sleep = (/** @type {number} */ ms) => new Promise((done) => setTimeout(done, ms));

// --- the wrangler process ------------------------------------------------------------------

/** One `wrangler dev`, in its own process group so the workerd it supervises goes with it */
class Wrangler {
  // the process group, kept until a kill confirms it gone: the leader may exit while workerd
  // still runs in it
  /** @type {number | null} */
  #group = null;
  #leaderExited = true;
  /** @type {Promise<void>} */
  #exited = Promise.resolve();

  /**
   * @param {{ persistDir: string, configFile: string, envFile: string, logFile: string, certFile: string }} paths
   */
  constructor(paths) {
    this.paths = paths;
  }

  /** @param {string} label */
  async start(label) {
    await refuseIfPortAnswers(PORT);
    const inspectorPort = await freePort();
    await appendFile(this.paths.logFile, `\n=== wrangler dev for ${label} ===\n`);
    log(`starting wrangler dev on ${BASE} for ${label}`);
    const child = spawn(
      process.execPath,
      [
        WRANGLER_BIN,
        "dev",
        "--config",
        this.paths.configFile,
        "--ip",
        "127.0.0.1",
        "--port",
        String(PORT),
        "--inspector-port",
        String(inspectorPort),
        "--persist-to",
        this.paths.persistDir,
        "--env-file",
        this.paths.envFile,
        "--test-scheduled",
        "--show-interactive-dev-session=false",
      ],
      {
        cwd: REPO_ROOT,
        // a new process group, so a kill of the group takes workerd too
        detached: true,
        stdio: ["ignore", "pipe", "pipe"],
        env: wranglerEnv(this.paths.certFile),
      },
    );
    if (child.pid === undefined) {
      fail(`wrangler did not start for ${label}`);
    }
    this.#group = child.pid;
    this.#leaderExited = false;
    this.#exited = new Promise((done) =>
      child.once("exit", () => {
        this.#leaderExited = true;
        done();
      }),
    );
    for (const stream of [child.stdout, child.stderr]) {
      stream?.on("data", (chunk) => {
        appendFile(this.paths.logFile, chunk).catch(() => {});
      });
    }
    await this.#waitForHealth(label);
  }

  /**
   * Kills the whole process group
   * @param {"SIGKILL" | "SIGTERM"} signal
   */
  async kill(signal) {
    const group = this.#group;
    if (group === null) {
      return;
    }
    killGroup(group, signal);
    const stopped = await Promise.race([this.#exited.then(() => true), sleep(10_000).then(() => false)]);
    if (!stopped) {
      killGroup(group, "SIGKILL");
      await Promise.race([this.#exited, sleep(5_000)]);
    }
    // the group leader can exit before workerd; the group is gone once no member answers
    for (let attempt = 0; attempt < 50 && groupAlive(group); attempt += 1) {
      await sleep(100);
    }
    if (groupAlive(group)) {
      killGroup(group, "SIGKILL");
      await sleep(500);
    }
    if (groupAlive(group)) {
      fail(`wrangler's process group ${group} survived SIGKILL`);
    }
    this.#group = null;
    await waitForPortRelease(PORT);
  }

  /** @param {string} label */
  async #waitForHealth(label) {
    const until = Date.now() + READY_TIMEOUT_MS;
    while (Date.now() < until) {
      if (this.#leaderExited) {
        fail(`wrangler exited before it served ${label}\n${await logTail(this.paths.logFile)}`);
      }
      try {
        const response = await fetch(`${BASE}/v1/health`, { signal: AbortSignal.timeout(2_000) });
        const body = await response.json();
        if (response.status !== 200) {
          fail(`health answered ${response.status} for ${label}: ${JSON.stringify(body)}`);
        }
        if (body?.digitalocean !== true) {
          fail(`health does not report the fake DigitalOcean for ${label}: ${JSON.stringify(body)}`);
        }
        log(`the Worker is healthy for ${label}`);
        return;
      } catch (error) {
        if (error instanceof SmokeFailure) {
          throw error;
        }
      }
      await sleep(500);
    }
    fail(`the Worker never became healthy for ${label}\n${await logTail(this.paths.logFile)}`);
  }
}

// the only variables wrangler inherits: anything else, such as a provider's credentials or
// CLOUDFLARE_INCLUDE_PROCESS_ENV, could reach the Worker and send it to a real provider
const INHERITED_ENV = ["PATH", "HOME", "TMPDIR", "TMP", "TEMP", "LANG", "TERM", "XDG_CONFIG_HOME"];

/** @param {string} certFile */
function wranglerEnv(certFile) {
  /** @type {Record<string, string>} */
  const env = {};
  for (const name of INHERITED_ENV) {
    const value = process.env[name];
    if (value !== undefined) {
      env[name] = value;
    }
  }
  return {
    ...env,
    CLOUDFLARE_INCLUDE_PROCESS_ENV: "false",
    WRANGLER_SEND_METRICS: "false",
    CI: "1",
    // workerd trusts the fake provider's throwaway certificate
    NODE_EXTRA_CA_CERTS: certFile,
  };
}

/**
 * @param {number} pid
 * @param {NodeJS.Signals} signal
 */
function killGroup(pid, signal) {
  try {
    process.kill(-pid, signal);
  } catch (error) {
    // ESRCH: the group is already gone; anything else means it may still run
    if (/** @type {NodeJS.ErrnoException} */ (error).code !== "ESRCH") {
      throw error;
    }
  }
}

/**
 * Reports whether any live process is left in the group; on Linux a zombie that no init
 * reaped, as in some containers, does not count, since it holds no port
 * @param {number} pid
 */
function groupAlive(pid) {
  if (existsSync("/proc/self/stat")) {
    return readdirSync("/proc").some((entry) => /^\d+$/.test(entry) && isLiveMember(entry, pid));
  }
  try {
    process.kill(-pid, 0);
    return true;
  } catch (error) {
    return /** @type {NodeJS.ErrnoException} */ (error).code !== "ESRCH";
  }
}

/**
 * @param {string} entry a /proc process directory
 * @param {number} group
 */
function isLiveMember(entry, group) {
  let stat;
  try {
    stat = readFileSync(`/proc/${entry}/stat`, "utf8");
  } catch {
    // the process exited while the list was read
    return false;
  }
  // the fields after the parenthesized command name: state, ppid, pgrp, ...
  const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
  return Number(fields[2]) === group && fields[0] !== "Z";
}

/**
 * Refuses to start when something already listens on the port, since every check would
 * then talk to that process instead
 * @param {number} port
 */
async function refuseIfPortAnswers(port) {
  if (await portAnswers(port)) {
    fail(`port ${port} already answers; stop whatever listens there or set CLOUDLEASE_SMOKE_PORT`);
  }
}

/** @param {number} port */
function portAnswers(port) {
  return new Promise((done) => {
    const socket = connect({ host: "127.0.0.1", port });
    socket.setTimeout(1_000);
    socket.once("connect", () => {
      socket.destroy();
      done(true);
    });
    socket.once("timeout", () => {
      socket.destroy();
      done(false);
    });
    socket.once("error", () => done(false));
  });
}

/** @param {number} port */
async function waitForPortRelease(port) {
  for (let attempt = 0; attempt < 60; attempt += 1) {
    if (!(await portAnswers(port))) {
      return;
    }
    await sleep(500);
  }
  fail(`port ${port} still answers after wrangler's process group was killed`);
}

/** @returns {Promise<number>} */
function freePort() {
  return new Promise((done, reject) => {
    const server = createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      const port = typeof address === "object" && address !== null ? address.port : 0;
      server.close(() => done(port));
    });
  });
}

/** @param {string} file */
async function logTail(file) {
  try {
    const text = await readFile(file, "utf8");
    return `--- last lines of the wrangler log ---\n${text.split("\n").slice(-40).join("\n")}`;
  } catch {
    return "(no wrangler log)";
  }
}

// --- the Worker's API, parsed at the edge ---------------------------------------------------

/**
 * @typedef {object} Release
 * @property {string} reason
 * @property {string} by
 */

/**
 * @typedef {object} Lease
 * @property {string} leaseId
 * @property {string} runId
 * @property {string} hostname
 * @property {"provisioning" | "running" | "releasing" | "released"} state
 * @property {number} hardDeadlineAt
 * @property {number} heartbeatDeadlineAt
 * @property {Release | null} release
 */

const LEASE_STATES = new Set(["provisioning", "running", "releasing", "released"]);

/**
 * @param {unknown} value
 * @param {string} what
 * @returns {Lease}
 */
function parseLease(value, what) {
  const body = /** @type {Record<string, unknown>} */ (value ?? {});
  const state = body.state;
  if (
    typeof body.lease_id !== "string" ||
    typeof body.run_id !== "string" ||
    typeof body.hostname !== "string" ||
    typeof state !== "string" ||
    !LEASE_STATES.has(state)
  ) {
    fail(`${what} is not a lease: ${JSON.stringify(value)}`);
  }
  const release = /** @type {Record<string, unknown> | null} */ (body.release ?? null);
  return {
    leaseId: /** @type {string} */ (body.lease_id),
    runId: /** @type {string} */ (body.run_id),
    hostname: /** @type {string} */ (body.hostname),
    state: /** @type {Lease["state"]} */ (state),
    hardDeadlineAt: parseTime(body.hard_deadline_at, `${what}'s hard_deadline_at`),
    heartbeatDeadlineAt: parseTime(body.heartbeat_deadline_at, `${what}'s heartbeat_deadline_at`),
    release:
      release === null
        ? null
        : { reason: String(release.reason), by: String(release.by) },
  };
}

/**
 * @param {unknown} value
 * @param {string} what
 */
function parseTime(value, what) {
  const at = typeof value === "string" ? Date.parse(value) : Number.NaN;
  if (Number.isNaN(at)) {
    fail(`${what} is not a time: ${JSON.stringify(value)}`);
  }
  return at;
}

/**
 * @param {"GET" | "POST"} method
 * @param {string} path
 * @param {string | null} token
 * @param {unknown} [body]
 * @returns {Promise<{ status: number, body: any }>}
 */
async function call(method, path, token, body) {
  /** @type {Record<string, string>} */
  const headers = { "content-type": "application/json" };
  if (token !== null) {
    headers.authorization = `Bearer ${token}`;
  }
  const response = await fetch(`${BASE}${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    signal: AbortSignal.timeout(30_000),
  });
  const text = await response.text();
  let parsed = null;
  try {
    parsed = text === "" ? null : JSON.parse(text);
  } catch {
    parsed = text;
  }
  return { status: response.status, body: parsed };
}

/**
 * @param {{ status: number, body: unknown }} answer
 * @param {number} status
 * @param {string} what
 */
function expectStatus(answer, status, what) {
  if (answer.status !== status) {
    fail(`${what} answered ${answer.status}, expected ${status}: ${JSON.stringify(answer.body)}`);
  }
}

// --- the scenario ---------------------------------------------------------------------------

/**
 * @typedef {object} Scenario
 * @property {FakeProvider} fake
 * @property {string} clientToken
 */

/**
 * @param {Scenario} scenario
 * @param {number} deadlineAt
 * @param {string} name
 */
async function openRun(scenario, deadlineAt, name) {
  const answer = await call("POST", "/v1/runs", scenario.clientToken, {
    request_id: randomUUID(),
    name,
    class: CLASS,
    max_machines: 2,
    deadline_at: new Date(deadlineAt).toISOString(),
  });
  expectStatus(answer, 201, `opening run ${name}`);
  if (typeof answer.body?.run_id !== "string") {
    fail(`the run create answered no run_id: ${JSON.stringify(answer.body)}`);
  }
  return /** @type {string} */ (answer.body.run_id);
}

/** @param {string} hostname */
function machineBody(hostname) {
  return {
    request_id: randomUUID(),
    hostname,
    boot: {
      files: [{ path: "/etc/smoke/hello", mode: "0644", content: "hello\n" }],
      run: [["true"]],
    },
  };
}

/**
 * The lease token reaches the machine only in its user data, as on a real droplet
 * @param {FakeProvider} fake
 * @param {string} hostname
 */
function leaseToken(fake, hostname) {
  const droplet = fake.dropletNamed(hostname);
  if (droplet === undefined) {
    fail(`the fake provider has no droplet named ${hostname}`);
  }
  const match = /cloudlease_write '\/etc\/cloudlease\/lease\.json' 0600 '([A-Za-z0-9+/=]+)'/.exec(
    droplet.userData,
  );
  if (match === null) {
    fail(`the user data of ${hostname} writes no lease file`);
  }
  const file = JSON.parse(Buffer.from(match[1], "base64").toString("utf8"));
  if (typeof file?.token !== "string") {
    fail(`the lease file of ${hostname} holds no token`);
  }
  return /** @type {string} */ (file.token);
}

/**
 * @param {Scenario} scenario
 * @param {string} leaseId
 */
async function readLease(scenario, leaseId) {
  const answer = await call("GET", `/v1/leases/${leaseId}`, scenario.clientToken);
  expectStatus(answer, 200, `reading ${leaseId}`);
  return parseLease(answer.body, leaseId);
}

/**
 * @param {Scenario} scenario
 * @param {string} leaseId
 * @param {number} timeoutMs
 */
async function waitReleased(scenario, leaseId, timeoutMs) {
  const until = Date.now() + timeoutMs;
  let lease = await readLease(scenario, leaseId);
  while (lease.state !== "released" && Date.now() < until) {
    await sleep(1_000);
    lease = await readLease(scenario, leaseId);
  }
  if (lease.state !== "released") {
    fail(`${leaseId} is still ${lease.state} ${timeoutMs / 1000}s later: ${JSON.stringify(lease)}`);
  }
  return lease;
}

/**
 * @param {string} token
 * @param {string} leaseId
 */
async function renew(token, leaseId) {
  return call("POST", `/v1/leases/${leaseId}/renew`, token, {});
}

/**
 * Runs the cron trigger once, as Cloudflare does every 5 minutes
 */
async function runSweep() {
  for (const path of ["/cdn-cgi/handler/scheduled", "/__scheduled"]) {
    const response = await fetch(`${BASE}${path}?cron=${encodeURIComponent("*/5 * * * *")}`, {
      signal: AbortSignal.timeout(60_000),
    });
    await response.text();
    if (response.ok) {
      return;
    }
  }
  fail("wrangler dev ran no scheduled event; is --test-scheduled supported?");
}

/**
 * @param {() => boolean} done
 * @param {number} timeoutMs
 */
async function waitFor(done, timeoutMs) {
  const until = Date.now() + timeoutMs;
  while (!done()) {
    if (Date.now() >= until) {
      return false;
    }
    await sleep(250);
  }
  return true;
}

/**
 * @param {Scenario} scenario
 * @param {Wrangler} wrangler
 */
async function scenarioRun(scenario, wrangler) {
  const { fake, clientToken } = scenario;

  // phase one: open the leases and plant the orphan
  step = "phase one, before the restart";
  await wrangler.start("phase one");
  const longRun = await openRun(scenario, Date.now() + 50 * 60_000, "smoke-renew");
  const shortDeadline = Date.now() + HARD_DEADLINE_SECS * 1_000;
  const shortRun = await openRun(scenario, shortDeadline, "smoke-lapse");

  const renewedBody = machineBody("smoke-renew-1");
  const created = await call("POST", `/v1/runs/${longRun}/machines`, clientToken, renewedBody);
  expectStatus(created, 201, "creating the renewed machine");
  const renewed = parseLease(created.body, "the renewed lease");

  const lapsing = await call("POST", `/v1/runs/${shortRun}/machines`, clientToken, machineBody("smoke-lapse-1"));
  expectStatus(lapsing, 201, "creating the lapsing machine");
  const lapse = parseLease(lapsing.body, "the lapsing lease");
  if (Math.abs(lapse.hardDeadlineAt - shortDeadline) > 1_000) {
    fail(`the lapsing lease's hard deadline is not its run's deadline: ${JSON.stringify(lapse)}`);
  }

  const renewToken = leaseToken(fake, renewed.hostname);
  const firstRenew = await renew(renewToken, renewed.leaseId);
  expectStatus(firstRenew, 200, "the renew before the restart");
  const heartbeatBefore = parseTime(firstRenew.body?.heartbeat_deadline_at, "the first renew's deadline");
  if (heartbeatBefore >= renewed.heartbeatDeadlineAt) {
    fail(
      `the first renew answered heartbeat deadline ${new Date(heartbeatBefore).toISOString()}, not before ` +
        `the create's boot deadline ${new Date(renewed.heartbeatDeadlineAt).toISOString()}: it did not renew`,
    );
  }
  const renewedBefore = await readLease(scenario, renewed.leaseId);
  if (renewedBefore.state !== "running" || renewedBefore.heartbeatDeadlineAt !== heartbeatBefore) {
    fail(
      `a renewed lease should be running with the renew's heartbeat deadline ` +
        `${new Date(heartbeatBefore).toISOString()} before the restart: ${JSON.stringify(renewedBefore)}`,
    );
  }

  const renewedDroplet = fake.dropletNamed(renewed.hostname);
  const lapseDroplet = fake.dropletNamed(lapse.hostname);
  if (renewedDroplet === undefined || lapseDroplet === undefined) {
    fail("the fake provider is missing a droplet the Worker created");
  }
  // the orphan carries the live machine's tags but a generation the run never gave out
  const orphan = fake.addDroplet(
    "smoke-orphan",
    renewedDroplet.tags.map((tag) =>
      tag
        .replace(/-gen-\d+$/, `-gen-${ORPHAN_GENERATION}`)
        .replace(/^(.*-sel-.*-)\d+$/, `$1${ORPHAN_GENERATION}`),
    ),
  );
  log(`phase one: ${renewed.leaseId} renewed, ${lapse.leaseId} lapses at ${new Date(shortDeadline).toISOString()}, orphan droplet ${orphan.id} planted`);

  // the crash: no shutdown hook runs, as when the host loses the process
  log("killing wrangler's process group with SIGKILL mid-lease");
  await wrangler.kill("SIGKILL");
  const callsAtCrash = fake.calls.length;

  // phase two: every check reads only what the objects stored before the crash
  step = "phase two, after the restart";
  await wrangler.start("phase two");
  const restartedAt = Date.now();
  if (restartedAt > shortDeadline - 10_000) {
    fail(
      `the restart finished ${Math.round((restartedAt - shortDeadline) / 1000)}s from the lapsing lease's hard ` +
        `deadline, too late to see its alarm fire after the restart; raise CLOUDLEASE_SMOKE_HARD_DEADLINE_SECS`,
    );
  }

  const renewedAfter = await readLease(scenario, renewed.leaseId);
  if (
    renewedAfter.state !== "running" ||
    renewedAfter.hardDeadlineAt !== renewed.hardDeadlineAt ||
    renewedAfter.heartbeatDeadlineAt !== heartbeatBefore
  ) {
    fail(
      `after the restart ${renewed.leaseId} should be running with its stored hard deadline and the ` +
        `heartbeat deadline of the renew before the crash; ` +
        `before ${JSON.stringify(renewedBefore)}, after ${JSON.stringify(renewedAfter)}`,
    );
  }
  const secondRenew = await renew(renewToken, renewed.leaseId);
  expectStatus(secondRenew, 200, "the renew after the restart");
  const heartbeatAfter = parseTime(secondRenew.body?.heartbeat_deadline_at, "the second renew's deadline");
  if (heartbeatAfter <= heartbeatBefore) {
    fail(`the renew after the restart did not move the heartbeat deadline: ${heartbeatBefore} then ${heartbeatAfter}`);
  }
  log(`after the restart ${renewed.leaseId} is running and renews`);

  // a client retrying its create across the restart gets the stored lease, not a new machine
  const retry = await call("POST", `/v1/runs/${longRun}/machines`, clientToken, renewedBody);
  expectStatus(retry, 200, "the create retried after the restart");
  const retried = parseLease(retry.body, "the retried create");
  if (retried.leaseId !== renewed.leaseId) {
    fail(`the retried create made lease ${retried.leaseId} instead of answering ${renewed.leaseId}`);
  }

  // nothing reads the lapsing lease's run before its machine is deleted, not even the sweep,
  // so only its stored alarm can delete it
  const lapseWait = shortDeadline + ALARM_SLACK_MS - Date.now();
  log(`waiting up to ${Math.round(lapseWait / 1000)}s for ${lapse.leaseId}'s alarm at its hard deadline`);
  const lapsed = await waitFor(() => fake.deletesOf(lapseDroplet.id).length > 0, lapseWait);
  if (!lapsed) {
    fail(
      `no delete of ${lapse.leaseId}'s droplet ${lapseDroplet.id} reached the provider within ` +
        `${ALARM_SLACK_MS / 1000}s of its hard deadline: its run object's alarm did not survive the restart`,
    );
  }
  const deletedAt = fake.deletesOf(lapseDroplet.id)[0].at;
  if (deletedAt < shortDeadline) {
    fail(`${lapse.leaseId}'s droplet was deleted ${shortDeadline - deletedAt}ms before its hard deadline`);
  }
  const lapseView = await waitReleased(scenario, lapse.leaseId, 30_000);
  if (lapseView.release?.reason !== "hard_deadline" || lapseView.release.by !== "cloudlease") {
    fail(`${lapse.leaseId} should end on its hard deadline by cloudlease: ${JSON.stringify(lapseView)}`);
  }
  log(`${lapse.leaseId} ended on its hard deadline ${Math.round((deletedAt - shortDeadline) / 1000)}s late`);

  // the sweep asks the run object which droplets it claims, from its stored holdings
  await runSweep();
  const orphanGone = await waitFor(() => fake.deletesOf(orphan.id).length > 0 && orphan.deleted, 45_000);
  if (!orphanGone) {
    fail(`the sweep after the restart did not delete orphan droplet ${orphan.id}`);
  }
  if (fake.deletesOf(renewedDroplet.id).length > 0) {
    fail(`the sweep after the restart deleted ${renewed.leaseId}'s live droplet ${renewedDroplet.id}`);
  }
  log(`the sweep deleted orphan droplet ${orphan.id} and kept ${renewed.leaseId}'s droplet`);

  const release = await call("POST", `/v1/leases/${renewed.leaseId}/release`, clientToken, {
    reason: "requested",
  });
  expectStatus(release, 202, "releasing the renewed lease after the restart");
  const releasedView = await waitReleased(scenario, renewed.leaseId, 30_000);
  if (releasedView.release?.reason !== "requested" || releasedView.release.by !== "client") {
    fail(`${renewed.leaseId} should end as requested by the client: ${JSON.stringify(releasedView)}`);
  }
  if (!renewedDroplet.deleted) {
    fail(`${renewed.leaseId} is released but its droplet ${renewedDroplet.id} still exists`);
  }
  const lateRenew = await renew(renewToken, renewed.leaseId);
  expectStatus(lateRenew, 410, "a renew of the released lease");
  log(`${renewed.leaseId} released and its droplet is gone`);

  // one create per machine across both phases
  for (const hostname of [renewed.hostname, lapse.hostname]) {
    const creates = fake.createsOf(hostname).length;
    if (creates !== 1) {
      fail(`the provider got ${creates} creates for ${hostname}; a restart must not create a machine again`);
    }
  }
  const allCreates = fake.calls.filter((call) => call.method === "POST").length;
  if (allCreates !== 2) {
    fail(`the provider got ${allCreates} creates in all, expected 2`);
  }
  const live = [...fake.droplets.values()].filter((droplet) => !droplet.deleted);
  if (live.length !== 0) {
    fail(`droplets left at the end: ${live.map((droplet) => `${droplet.id} ${droplet.name}`).join(", ")}`);
  }
  const loud = fake.alerts.filter((alert) => !["3", "4"].includes(alert.priority));
  if (loud.length > 0) {
    fail(`the Worker sent alerts above priority 4: ${JSON.stringify(loud)}`);
  }
  log(`provider calls: ${callsAtCrash} before the crash, ${fake.calls.length - callsAtCrash} after; ${fake.alerts.length} alerts`);
}

// --- setup and teardown ---------------------------------------------------------------------

/** The deployed config replaced by one short class on the fake */
function smokeConfig() {
  return {
    // only written into lease files, which no real machine reads here; the config takes
    // only an HTTPS base
    api_base: "https://machines.smoke.test",
    max_run_hours: 1,
    max_machines_per_run: 2,
    run_spend_cap_usd: "1.00",
    // longer than the run, so only the hard deadline and explicit releases end leases; the
    // boot grace is the longer, so a stored renew moves a lease's heartbeat deadline earlier
    // than its create's and a lost one shows
    heartbeat_ttl_secs: HEARTBEAT_TTL_SECS,
    boot_grace_secs: 900,
    classes: {
      [CLASS]: {
        region: "nyc3",
        size: "s-1vcpu-1gb",
        image: "ubuntu-24-04-x64",
        price_per_hour_usd: "0.01",
        max_hours: 1,
      },
    },
    apps: { [APP]: { classes: [CLASS] } },
  };
}

/**
 * Writes a wrangler config with the deployed Worker's bindings, migrations and cron, and
 * vars of its own: the Worker reads MACHINES_CONFIG as a JSON object, which neither an env
 * file nor `--var` can bind
 * @param {string} file
 */
async function writeWorkerConfig(file) {
  const { experimental_readRawConfig: readRawConfig } = await import("wrangler");
  const { rawConfig } = readRawConfig({ config: WORKER_CONFIG });
  const config = {
    ...rawConfig,
    main: WORKER_BUILD,
    vars: {
      CLOUDLEASE_TAG_PREFIX: "clsmoke",
      HOURLY_SPEND_CAP_CENTS: "100",
      MACHINES_CONFIG: smokeConfig(),
    },
  };
  await writeFile(file, `${JSON.stringify(config, null, 2)}\n`);
}

/**
 * Writes the env file of the Worker's secrets and provider settings, all pointing at the fake
 * @param {string} file
 * @param {string} fakeOrigin
 * @param {string} clientToken
 */
async function writeEnvFile(file, fakeOrigin, clientToken) {
  const vars = {
    CLIENT_TOKENS: JSON.stringify({ [APP]: createHash("sha256").update(clientToken).digest("hex") }),
    DIGITALOCEAN_TOKEN: "smoke-fake-token",
    DIGITALOCEAN_API_URL: `${fakeOrigin}/v2`,
    NTFY_URL: `${fakeOrigin}/ntfy/cloudlease-smoke`,
  };
  const lines = Object.entries(vars).map(([name, value]) => `${name}='${value}'`);
  await writeFile(file, `${lines.join("\n")}\n`, { mode: 0o600 });
}

/**
 * Makes a self-signed certificate for 127.0.0.1, valid one day
 * @param {string} workDir
 * @param {string} certFile
 */
async function makeCertificate(workDir, certFile) {
  const keyFile = join(workDir, "fake-provider.key");
  execFileSync(
    "openssl",
    [
      "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes",
      "-keyout", keyFile, "-out", certFile, "-days", "1", "-subj", "/CN=cloudlease-smoke",
      "-addext", "subjectAltName=IP:127.0.0.1",
      "-addext", "basicConstraints=critical,CA:TRUE",
    ],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  return { key: await readFile(keyFile, "utf8"), cert: await readFile(certFile, "utf8") };
}

async function main() {
  if (!existsSync(WRANGLER_BIN)) {
    fail("wrangler is not installed; run `pnpm install --frozen-lockfile`");
  }
  if (!existsSync(WORKER_BUILD)) {
    fail("the machines Worker is not built; run `pnpm run build:machines`");
  }
  // refuse before any setup, so a stray wrangler is never mistaken for this run's
  await refuseIfPortAnswers(PORT);

  const workDir = await mkdtemp(join(tmpdir(), "cloudlease-restart-smoke-"));
  const persistDir = join(workDir, "state");
  await mkdir(persistDir);
  const paths = {
    persistDir,
    configFile: join(workDir, "wrangler.json"),
    envFile: join(workDir, "smoke.env"),
    logFile: join(workDir, "wrangler.log"),
    certFile: join(workDir, "fake-provider.crt"),
  };
  const fake = new FakeProvider(await makeCertificate(workDir, paths.certFile));
  const wrangler = new Wrangler(paths);
  let passed = false;

  const teardown = async () => {
    try {
      await wrangler.kill("SIGTERM");
    } catch (error) {
      passed = false;
      console.error(`restart-smoke: FAIL: cleanup: ${error instanceof Error ? error.message : error}`);
    }
    await fake.stop();
  };
  for (const signal of /** @type {const} */ (["SIGINT", "SIGTERM", "SIGHUP"])) {
    process.once(signal, () => {
      log(`${signal}: stopping wrangler`);
      teardown().finally(() => process.exit(130));
    });
  }

  const started = Date.now();
  try {
    const fakeOrigin = await fake.start();
    const clientToken = randomBytes(24).toString("hex");
    await writeWorkerConfig(paths.configFile);
    await writeEnvFile(paths.envFile, fakeOrigin, clientToken);
    await scenarioRun({ fake, clientToken }, wrangler);
    passed = true;
  } catch (error) {
    if (error instanceof SmokeFailure) {
      console.error(`restart-smoke: FAIL: ${error.message}`);
    } else {
      console.error("restart-smoke: FAIL with an unexpected error:", error);
    }
    console.error(await logTail(paths.logFile));
  } finally {
    await teardown();
    if (passed || process.env.CLOUDLEASE_SMOKE_KEEP !== "1") {
      await rm(workDir, { recursive: true, force: true });
    } else {
      console.error(`restart-smoke: kept ${workDir} for inspection`);
    }
  }
  if (!passed) {
    process.exit(1);
  }
  log(`passed in ${Math.round((Date.now() - started) / 1000)}s`);
}

try {
  await main();
} catch (error) {
  console.error(`restart-smoke: FAIL: ${error instanceof SmokeFailure ? error.message : error}`);
  process.exit(1);
}
