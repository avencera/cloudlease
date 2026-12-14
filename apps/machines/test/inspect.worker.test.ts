// the read-only inspection routes: GET /v1/classes and GET /v1/runs, scoped by the bearer

import { runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, assert, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeDigitalOcean } from "../../../tests/worker/test/fake-digitalocean";
import { FakeEc2 } from "./fake-ec2";
import { FakeGcp } from "./fake-gcp";
import { FakeLatitude } from "./fake-latitude";
import { FakeNtfy } from "./fake-ntfy";
import { FakePhoenixNap } from "./fake-phoenixnap";
import {
  call,
  CLIENT,
  createMachine,
  createRun,
  expectError,
  gateStub,
  HOUR,
  OTHER_CLIENT,
  permits,
  runBody,
  runStub,
  type RunView,
} from "./support";

const OPERATOR = "operator-test";
const VERSION = /^\d+\.\d+\.\d+(\+[0-9a-f]{12}(-dirty)?)?$/;

interface ClassView {
  name: string;
  provider: string;
  specs: Record<string, unknown>;
  price_per_hour_usd: string;
  max_hours: number;
  needs_raised_cap: boolean;
  boot_grace_secs: number;
  apps: string[];
}

interface ClassesReport {
  version: string;
  api_base: string;
  scope: { role: "operator" } | { role: "client"; app: string };
  caps: {
    hourly_spend_cap_cents: number;
    run_spend_cap_usd: string;
    max_run_hours: number;
    max_machines_per_run: number;
    heartbeat_ttl_secs: number;
  };
  classes: ClassView[];
}

interface RunSummary {
  run_id: string;
  app: string;
  name: string;
  class: string;
  provider: string;
  state: "open" | "releasing" | "released";
  created_at: string;
  ended_at: string | null;
  accrued_usd: string;
  per_hour_usd: string;
  actual_accrued_usd?: string;
  actual_per_hour_usd?: string;
  deadline_at: string;
  max_machines: number;
  live_machines: number;
  spend_cap_usd: string;
}

interface RunsReport {
  version: string;
  scope: { role: "operator" } | { role: "client"; app: string };
  filter: { state: "active" } | { state: "all"; since: string };
  as_of: string;
  complete: boolean;
  runs: RunSummary[];
  unanswered: { run_id: string; app: string; error: string }[];
}

function indexStub(): DurableObjectStub {
  return env.RUN_INDEX.get(env.RUN_INDEX.idFromName("global"));
}

async function classes(token: string): Promise<ClassesReport> {
  const response = await call("GET", "/v1/classes", token);
  expect(response.status).toBe(200);
  return response.json();
}

async function runs(token: string, query = ""): Promise<RunsReport> {
  const response = await call("GET", `/v1/runs${query}`, token);
  expect(response.status).toBe(200);
  return response.json();
}

function ids(report: RunsReport): string[] {
  return report.runs.map((run) => run.run_id);
}

async function createOtherRun(name: string): Promise<RunView> {
  const response = await call("POST", "/v1/runs", OTHER_CLIENT, runBody({ name }));
  expect(response.status).toBe(201);
  return response.json();
}

describe("the inspection routes", () => {
  beforeEach(async () => {
    const digitalocean = new FakeDigitalOcean();
    digitalocean.dropletReadsAfterDelete = 0;
    digitalocean.install();
    new FakePhoenixNap().install();
    new FakeLatitude().install();
    new FakeEc2().install();
    new FakeGcp().install();
    new FakeNtfy().install();

    // permits of earlier tests' machines would count against the hourly cap
    await permits();
    await runInDurableObject(gateStub(), (_instance, state) => {
      state.storage.sql.exec("DELETE FROM cloudlease_permits");
    });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("refuses a missing or unknown bearer on both routes", async () => {
    for (const path of ["/v1/classes", "/v1/runs", "/v1/runs?state=all"]) {
      await expectError(await call("GET", path, null), 401, "unauthorized");
      await expectError(await call("GET", path, "cll_not-a-token"), 401, "unauthorized");
    }
  });

  it("shows the operator every class, with the caps and the apps that may use each", async () => {
    const report = await classes(OPERATOR);

    expect(report.version).toMatch(VERSION);
    expect(report.api_base).toBe("https://machines.test");
    expect(report.scope).toEqual({ role: "operator" });
    expect(report.caps).toEqual({
      hourly_spend_cap_cents: 100,
      run_spend_cap_usd: "0.050000",
      max_run_hours: 24,
      max_machines_per_run: 8,
      heartbeat_ttl_secs: 180,
    });
    expect(report.classes.map((view) => view.name)).toEqual([
      "gcp-flex",
      "gcp-flex-q",
      "gcp-od",
      "gcp-spot",
      "huge",
      "lat",
      "metal",
      "small",
      "spot",
    ]);

    const byName = Object.fromEntries(report.classes.map((view) => [view.name, view]));
    expect(byName.small).toEqual({
      name: "small",
      provider: "digitalocean",
      specs: { region: "nyc3", size: "s-1vcpu-1gb", image: "ubuntu-24-04-x64" },
      price_per_hour_usd: "0.010000",
      max_hours: 12,
      needs_raised_cap: false,
      boot_grace_secs: 480,
      apps: ["homebased", "other"],
    });
    expect(byName.huge).toMatchObject({ needs_raised_cap: true, apps: ["homebased"] });
    expect(byName.metal).toMatchObject({
      provider: "phoenixnap",
      specs: { server_type: "s2.c2.large", locations: ["SEA", "NLD"], os: "ubuntu/jammy" },
      boot_grace_secs: 1200,
    });
    expect(byName.lat).toMatchObject({ provider: "latitude", boot_grace_secs: 900 });
    expect(byName["gcp-spot"]).toMatchObject({
      provider: "gcp",
      boot_grace_secs: 480,
      specs: {
        project: "cl-test-project",
        machine_type: "n2-standard-4",
        zones: ["us-central1-a", "us-east1-b"],
        provisioning: "spot",
        boot_disk_gib: 50,
        boot_disk_type: "pd-balanced",
        local_ssd_count: 0,
        gvnic: false,
      },
    });
    expect(byName["gcp-flex-q"]).toMatchObject({
      provider: "gcp",
      boot_grace_secs: 1080,
      specs: {
        provisioning: "flex_start",
        flex_queue_secs: 600,
      },
    });
    expect(byName.spot).toMatchObject({
      provider: "aws",
      price_per_hour_usd: "0.030000",
      specs: {
        region: "us-east-1",
        architectures: ["x86_64", "arm64"],
        vcpus: { min: 16, max: 16 },
        memory_gib: { min: 32, max: 32 },
        local_storage: { mode: "excluded" },
        min_network_gbps: 7,
        instance_types: ["c7g.4xlarge", "c8a.4xlarge"],
        zones: ["us-east-1a", "us-east-1b"],
        root_volume_gib: 20,
        spot_max_price_usd: "0.022",
      },
    });
  });

  it("shows a client only the classes its app may use", async () => {
    const other = await classes(OTHER_CLIENT);
    expect(other.scope).toEqual({ role: "client", app: "other" });
    expect(other.classes.map((view) => [view.name, view.apps])).toEqual([["small", ["other"]]]);
    // the caps are the same for everyone
    expect(other.caps.hourly_spend_cap_cents).toBe(100);

    const homebased = await classes(CLIENT);
    expect(homebased.scope).toEqual({ role: "client", app: "homebased" });
    expect(homebased.classes.map((view) => view.name)).toEqual([
      "gcp-flex",
      "gcp-flex-q",
      "gcp-od",
      "gcp-spot",
      "huge",
      "lat",
      "metal",
      "small",
      "spot",
    ]);
    expect(homebased.classes.every((view) => view.apps.length === 1 && view.apps[0] === "homebased")).toBe(true);
  });

  it("lists active runs to the operator and only a client's own runs to the client", async () => {
    const run = await createRun({ name: "pool-inspect-active" });
    const lease = await createMachine(run, "hb-inspect-active-1");
    const foreign = await createOtherRun("pool-inspect-foreign");

    const operator = await runs(OPERATOR);
    expect(operator.version).toMatch(VERSION);
    expect(operator.scope).toEqual({ role: "operator" });
    expect(operator.filter).toEqual({ state: "active" });
    expect(operator.complete).toBe(true);
    expect(ids(operator)).toEqual(expect.arrayContaining([run.run_id, foreign.run_id]));
    const summary = operator.runs.find((candidate) => candidate.run_id === run.run_id);
    expect(summary).toEqual({
      run_id: run.run_id,
      app: "homebased",
      name: "pool-inspect-active",
      class: "small",
      provider: "digitalocean",
      state: "open",
      created_at: run.created_at,
      ended_at: null,
      accrued_usd: expect.stringMatching(/^0\.\d{6}$/),
      per_hour_usd: "0.010000",
      deadline_at: run.deadline_at,
      max_machines: 4,
      live_machines: 1,
      spend_cap_usd: "0.050000",
      machines: [
        {
          created_at: lease.created_at,
          out_of_stock: false,
          elapsed_secs: expect.any(Number),
        },
      ],
    });
    expect(lease.run_id).toBe(run.run_id);
    // newest first
    const created = operator.runs.map((candidate) => Date.parse(candidate.created_at));
    expect(created).toEqual([...created].sort((left, right) => right - left));

    const homebased = await runs(CLIENT);
    expect(homebased.scope).toEqual({ role: "client", app: "homebased" });
    expect(ids(homebased)).toContain(run.run_id);
    expect(ids(homebased)).not.toContain(foreign.run_id);
    expect(homebased.runs.every((candidate) => candidate.app === "homebased")).toBe(true);

    const other = await runs(OTHER_CLIENT, "?state=all");
    expect(ids(other)).toContain(foreign.run_id);
    expect(ids(other)).not.toContain(run.run_id);
    expect(other.runs.every((candidate) => candidate.app === "other")).toBe(true);
  });

  it("shows what an AWS Spot run actually costs beside the ceiling it is held to", async () => {
    const run = await createRun({ class: "spot", name: "pool-inspect-spot" });
    await createMachine(run, "hb-inspect-spot-1");
    // the alarm reads the pool's price, which a create does not wait for
    await runDurableObjectAlarm(runStub(run.run_id));

    const summary = (await runs(OPERATOR)).runs.find((candidate) => candidate.run_id === run.run_id);
    expect(summary).toMatchObject({
      provider: "aws",
      // the ceiling the caps hold, against the pool's live price and the volume and address
      per_hour_usd: "0.030000",
      actual_per_hour_usd: "0.022381",
    });
    // a summary counts from the run's creation: the first minute at each rate
    expect(summary?.accrued_usd).toBe("0.000500");
    expect(summary?.actual_accrued_usd).toBe("0.000374");
  });

  it("drops a released run from the active list and keeps it under state=all", async () => {
    const run = await createRun({ name: "pool-inspect-released" });
    const released = await call("POST", `/v1/runs/${run.run_id}/release`, CLIENT, { reason: "requested" });
    expect(released.status).toBe(202);

    expect(ids(await runs(OPERATOR, "?state=active"))).not.toContain(run.run_id);

    const since = new Date(Date.now() - HOUR);
    for (const milliseconds of [0, 123]) {
      since.setUTCMilliseconds(milliseconds);
      const all = await runs(OPERATOR, `?state=all&since=${encodeURIComponent(since.toISOString())}`);
      assert(all.filter.state === "all");
      expect(Date.parse(all.filter.since)).toBe(since.getTime());
      expect(all.runs.find((candidate) => candidate.run_id === run.run_id)).toMatchObject({
        state: "released",
        live_machines: 0,
        ended_at: expect.any(String),
      });
    }
    // state=all without since looks back a day
    expect(ids(await runs(CLIENT, "?state=all"))).toContain(run.run_id);
  });

  it("lists a client's silent run as unanswered, and never another app's", async () => {
    const run = await createRun({ name: "pool-inspect-silent" });
    // index entries whose run objects hold no run cannot answer, one per app
    const silent = { homebased: "run_000000000000000000000001", other: "run_000000000000000000000002" };
    await runInDurableObject(indexStub(), (_instance, state) => {
      const indexed = JSON.parse(
        state.storage.sql.exec("SELECT run FROM machines_index WHERE run_id = ?", run.run_id).one().run as string,
      );
      for (const [app, runId] of Object.entries(silent)) {
        state.storage.sql.exec(
          "INSERT INTO machines_index (run_id, run, created_at) VALUES (?, ?, ?)",
          runId,
          JSON.stringify({ ...indexed, run_id: runId, app }),
          indexed.created_at,
        );
      }
    });

    try {
      const operator = await runs(OPERATOR);
      expect(operator.complete).toBe(false);
      expect(operator.unanswered.map((entry) => entry.run_id).sort()).toEqual([silent.homebased, silent.other]);
      expect(operator.unanswered[0]?.error).toContain("404");

      const homebased = await runs(CLIENT);
      expect(homebased.complete).toBe(false);
      expect(homebased.unanswered).toEqual([
        expect.objectContaining({ run_id: silent.homebased, app: "homebased" }),
      ]);

      const other = await runs(OTHER_CLIENT);
      expect(other.unanswered).toEqual([expect.objectContaining({ run_id: silent.other, app: "other" })]);
      expect(ids(other)).not.toContain(run.run_id);
    } finally {
      await runInDurableObject(indexStub(), (_instance, state) => {
        for (const runId of Object.values(silent)) {
          state.storage.sql.exec("DELETE FROM machines_index WHERE run_id = ?", runId);
        }
      });
    }
  });

  it("refuses an unknown state and a since without state=all", async () => {
    await expectError(await call("GET", "/v1/runs?state=open", OPERATOR), 400, "invalid_request");
    await expectError(await call("GET", "/v1/runs?state=open", CLIENT), 400, "invalid_request");
    const since = new Date(Date.now() - HOUR).toISOString();
    await expectError(await call("GET", `/v1/runs?since=${since}`, OPERATOR), 400, "invalid_request");
    await expectError(await call("GET", "/v1/runs?state=all&since=yesterday", OPERATOR), 400, "invalid_request");
    const future = new Date(Date.now() + HOUR).toISOString();
    await expectError(await call("GET", `/v1/runs?state=all&since=${future}`, OPERATOR), 400, "invalid_request");
  });

  it("keeps the operator token read-only", async () => {
    await expectError(await call("POST", "/v1/runs", OPERATOR, runBody()), 401, "unauthorized");
  });
});
