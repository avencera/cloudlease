// the operator's spend report: GET /v1/spend over the run index

import { runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeDigitalOcean } from "../../../tests/worker/test/fake-digitalocean";
import { FakeEc2 } from "./fake-ec2";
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
  expectError,
  gateStub,
  HOUR,
  type LeaseView,
  micros,
  MINUTE,
  permits,
  readLease,
  retryPricingNow,
  runStub,
  settle,
} from "./support";

const OPERATOR = "operator-test";

interface RunSpend {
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
}

interface ProviderSpend {
  provider: string;
  accrued_usd: string;
  per_hour_usd: string;
  actual_accrued_usd?: string;
  actual_per_hour_usd?: string;
  runs: number;
  unanswered: number;
  complete: boolean;
}

interface SpendReport {
  since: string;
  until: string;
  complete: boolean;
  providers: ProviderSpend[];
  runs: RunSpend[];
  unanswered: { run_id: string; provider: string; error: string }[];
}

async function report(since: Date): Promise<SpendReport> {
  const response = await call("GET", `/v1/spend?since=${encodeURIComponent(since.toISOString())}`, OPERATOR);
  expect(response.status).toBe(200);
  return response.json();
}

function runIn(spend: SpendReport, runId: string): RunSpend | undefined {
  return spend.runs.find((run) => run.run_id === runId);
}

function indexStub(): DurableObjectStub {
  return env.RUN_INDEX.get(env.RUN_INDEX.idFromName("global"));
}

describe("the operator's spend report", () => {
  let ec2: FakeEc2;
  beforeEach(async () => {
    const digitalocean = new FakeDigitalOcean();
    digitalocean.dropletReadsAfterDelete = 0;
    digitalocean.install();
    new FakePhoenixNap().install();
    new FakeLatitude().install();
    ec2 = new FakeEc2();
    ec2.install();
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

  it("answers only the operator token, for a window that starts in the past", async () => {
    const since = new Date(Date.now() - HOUR).toISOString();
    await expectError(await call("GET", `/v1/spend?since=${since}`, null), 401, "unauthorized");
    await expectError(await call("GET", `/v1/spend?since=${since}`, "cll_not-a-lease"), 401, "unauthorized");
    await expectError(await call("GET", `/v1/spend?since=${since}`, CLIENT), 403, "forbidden");
    // the operator token reads the report and nothing else
    await expectError(await call("POST", "/v1/runs", OPERATOR, {}), 401, "unauthorized");

    await expectError(await call("GET", "/v1/spend", OPERATOR), 400, "invalid_request");
    await expectError(await call("GET", "/v1/spend?since=yesterday", OPERATOR), 400, "invalid_request");
    const future = new Date(Date.now() + HOUR).toISOString();
    await expectError(await call("GET", `/v1/spend?since=${future}`, OPERATOR), 400, "invalid_request");
  });

  it("reports each run's spend within the window and its live hourly rate, per provider", async () => {
    // a droplet at $0.01 an hour, three hours old: the last hour of it falls in the window
    const droplets = await createRun({ name: "pool-spend-do" });
    const droplet = await createMachine(droplets, "hb-spend-do-1");
    await backdateMachine(droplet, 3 * HOUR);
    // a phoenixNAP server at $0.02 an hour, 90 minutes old: billed by the started hour, so the
    // window holds only the hour that started 30 minutes ago
    const metal = await createRun({ class: "metal", name: "pool-spend-metal" });
    const server = await createMachine(metal, "hb-spend-metal-1");
    await backdateMachine(server, 90 * MINUTE);
    // a run that made no machine is reported, at nothing
    const idle = await createRun({ name: "pool-spend-idle" });

    const spend = await report(new Date(Date.now() - HOUR));

    const dropletRun = runIn(spend, droplets.run_id);
    expect(dropletRun).toMatchObject({
      app: "homebased",
      name: "pool-spend-do",
      class: "small",
      provider: "digitalocean",
      state: "open",
      created_at: droplets.created_at,
      ended_at: null,
      per_hour_usd: "0.010000",
    });
    // an hour of $0.01, give or take the seconds the test takes
    expect(Math.abs(micros(dropletRun?.accrued_usd ?? "0") - 10_000)).toBeLessThan(100);

    expect(runIn(spend, metal.run_id)).toMatchObject({
      provider: "phoenixnap",
      state: "open",
      accrued_usd: "0.020000",
      per_hour_usd: "0.020000",
    });
    expect(runIn(spend, idle.run_id)).toMatchObject({
      provider: "digitalocean",
      accrued_usd: "0.000000",
      per_hour_usd: "0.000000",
    });

    // each provider's total is the sum of its runs
    for (const total of spend.providers) {
      const runs = spend.runs.filter((run) => run.provider === total.provider);
      expect(total.runs).toBe(runs.length);
      expect(micros(total.accrued_usd)).toBe(runs.reduce((sum, run) => sum + micros(run.accrued_usd), 0));
      expect(micros(total.per_hour_usd)).toBe(runs.reduce((sum, run) => sum + micros(run.per_hour_usd), 0));
    }
    expect(spend.complete).toBe(true);

    // a window that starts after the server's hour began bills nothing new for it
    expect(runIn(await report(new Date(Date.now() - 20 * MINUTE)), metal.run_id)?.accrued_usd).toBe("0.000000");
  });

  it("reports what AWS Spot runs actually cost, and no actual cost for other providers", async () => {
    const spot = await createRun({ class: "spot", name: "pool-spend-spot" });
    const lease = await createMachine(spot, "hb-spend-spot-1");
    // the alarm reads the pool's price, which a create does not wait for
    await runDurableObjectAlarm(runStub(spot.run_id));
    await backdateMachine(lease, 30 * MINUTE);
    const droplets = await createRun({ name: "pool-spend-do-actual" });
    await createMachine(droplets, "hb-spend-do-actual-1");

    const spend = await report(new Date(Date.now() - HOUR));

    const spotRun = runIn(spend, spot.run_id);
    expect(spotRun).toMatchObject({ provider: "aws", per_hour_usd: "0.030000", actual_per_hour_usd: "0.022381" });
    // half an hour of the pool's 1.5 cent price and the volume and address, give or take the
    // seconds the test takes
    expect(Math.abs(micros(spotRun?.actual_accrued_usd ?? "0") - 11_190)).toBeLessThan(100);
    // EC2 bills what it bills, never more than the ceiling the caps hold
    expect(micros(spotRun?.actual_accrued_usd ?? "0")).toBeLessThan(micros(spotRun?.accrued_usd ?? "0"));
    // the provider's actual cost is the sum of its runs'
    const aws = spend.providers.find((total) => total.provider === "aws");
    const awsRuns = spend.runs.filter((run) => run.provider === "aws");
    expect(micros(aws?.actual_accrued_usd ?? "")).toBe(awsRuns.reduce((sum, run) => sum + micros(run.actual_accrued_usd ?? ""), 0));
    expect(micros(aws?.actual_per_hour_usd ?? "")).toBe(awsRuns.reduce((sum, run) => sum + micros(run.actual_per_hour_usd ?? ""), 0));

    // only AWS reports a bill to compare against
    expect(runIn(spend, droplets.run_id)).not.toHaveProperty("actual_accrued_usd");
    expect(spend.providers.find((total) => total.provider === "digitalocean")).not.toHaveProperty("actual_accrued_usd");
  });

  it("keeps a released run's spend and drops it from windows after it ended", async () => {
    const run = await createRun({ name: "pool-spend-released" });
    const lease: LeaseView = await createMachine(run, "hb-spend-released-1");
    await backdateMachine(lease, 2 * HOUR);
    const released = await call("POST", `/v1/runs/${run.run_id}/release`, CLIENT, { reason: "requested" });
    expect(released.status).toBe(202);
    const gone = await settle(lease);
    expect(gone.state).toBe("released");

    const before = new Date(Date.now() - 3 * HOUR);
    const spend = runIn(await report(before), run.run_id);
    expect(spend).toMatchObject({ state: "released", ended_at: gone.gone_at, per_hour_usd: "0.000000" });
    // two hours of $0.01, and the seconds since
    expect(Math.abs(micros(spend?.accrued_usd ?? "0") - 20_000)).toBeLessThan(100);

    // that report marked the run released in the index, so a later window skips it
    const ended = await runInDurableObject(indexStub(), (_instance, state) =>
      state.storage.sql.exec("SELECT ended_at FROM machines_index WHERE run_id = ?", run.run_id).one(),
    );
    expect(ended.ended_at).toBe(Date.parse(gone.gone_at ?? ""));
    // simulate an older index that knows the release time but has no bill
    await runInDurableObject(indexStub(), (_, state) => {
      state.storage.sql.exec("DELETE FROM machines_spend WHERE run_id = ?", run.run_id);
    });
    const hour = new Date(Date.now() - HOUR);
    const clipped = runIn(await report(hour), run.run_id);
    expect(Math.abs(micros(clipped?.accrued_usd ?? "0") - 10_000)).toBeLessThan(100);
    // the first narrow query must also supply a later, wider query without a live read
    await runInDurableObject(runStub(run.run_id), (_, state) => {
      state.storage.sql.exec("DELETE FROM machines_run");
    });
    expect(runIn(await report(before), run.run_id)).toEqual(spend);
    expect(runIn(await report(hour), run.run_id)).toEqual(clipped);
    // a missing live answer must not remove the settled charge from the same provider
    const missing = await createRun({ name: "pool-spend-missing" });
    await runInDurableObject(runStub(missing.run_id), (_, state) => {
      state.storage.sql.exec("DELETE FROM machines_run");
    });
    const partial = await report(before);
    expect(partial.complete).toBe(false);
    expect(partial.unanswered.map((entry) => entry.run_id)).toEqual([missing.run_id]);
    expect(runIn(partial, run.run_id)).toEqual(spend);
    const total = partial.providers.find((provider) => provider.provider === "digitalocean");
    expect(total).toMatchObject({ complete: false, unanswered: 1 });
    expect(micros(total?.accrued_usd ?? "0")).toBe(
      partial.runs.filter((entry) => entry.provider === "digitalocean").reduce((sum, entry) => sum + micros(entry.accrued_usd), 0),
    );
    await runInDurableObject(indexStub(), (_, state) => {
      state.storage.sql.exec("DELETE FROM machines_index WHERE run_id = ?", missing.run_id);
    });
    await new Promise((resolve) => setTimeout(resolve, 5));
    expect(runIn(await report(new Date()), run.run_id)).toBeUndefined();
  });

  it("reads released Spot runs until prices settle, then reuses the full price history", async () => {
    const run = await createRun({ class: "spot", name: "pool-spend-settle" });
    const lease = await createMachine(run, "hb-spend-settle");
    await runDurableObjectAlarm(runStub(run.run_id));
    await backdateMachine(lease, 90 * MINUTE);
    const from = Date.parse((await readLease(lease.lease_id)).created_at);
    ec2.failSpotPrices = true;
    expect((await call("POST", `/v1/runs/${run.run_id}/release`, CLIENT, { reason: "requested" })).status).toBe(202);
    expect((await settle(lease)).state).toBe("released");
    const full = new Date(from - HOUR);
    const estimate = runIn(await report(full), run.run_id);
    expect(estimate?.state).toBe("released");
    expect(estimate?.actual_accrued_usd).toBeDefined();
    ec2.failSpotPrices = false;
    ec2.spotPrices.push(
      { instanceType: "c7g.4xlarge", zone: "us-east-1a", at: from - HOUR, price: "0.010000" },
      { instanceType: "c7g.4xlarge", zone: "us-east-1a", at: from + 30 * MINUTE, price: "0.025000" },
    );
    await retryPricingNow(lease);
    await runDurableObjectAlarm(runStub(run.run_id));
    const final = await readLease(lease.lease_id);
    expect(final.spot?.finalized).toBe(true);
    const settled = runIn(await report(full), run.run_id);
    expect(settled?.actual_accrued_usd).toBe(final.spot?.actual_cost_usd);
    expect(settled?.actual_accrued_usd).not.toBe(estimate?.actual_accrued_usd);
    await runInDurableObject(runStub(run.run_id), (_, state) => {
      state.storage.sql.exec("DELETE FROM machines_run");
    });
    expect(runIn(await report(full), run.run_id)).toEqual(settled);
    const clipped = runIn(await report(new Date(from + HOUR + 1)), run.run_id);
    expect(clipped?.actual_per_hour_usd).toBe("0.000000");
    expect(Math.abs(micros(clipped?.actual_accrued_usd ?? "0") - 16_191)).toBeLessThan(100);
  });

  it("lists a run that gives no answer and marks its provider incomplete", async () => {
    const run = await createRun({ name: "pool-spend-silent" });
    // an index entry whose run object holds no run cannot answer
    const silent = "run_000000000000000000000000";
    await runInDurableObject(indexStub(), (_instance, state) => {
      const indexed = JSON.parse(
        state.storage.sql.exec("SELECT run FROM machines_index WHERE run_id = ?", run.run_id).one().run as string,
      );
      state.storage.sql.exec(
        "INSERT INTO machines_index (run_id, run, created_at) VALUES (?, ?, ?)",
        silent,
        JSON.stringify({ ...indexed, run_id: silent, provider: "latitude" }),
        indexed.created_at,
      );
    });

    try {
      const spend = await report(new Date(Date.now() - HOUR));
      expect(spend.complete).toBe(false);
      expect(spend.unanswered).toEqual([
        expect.objectContaining({ run_id: silent, provider: "latitude", error: expect.stringContaining("404") }),
      ]);
      expect(spend.providers.find((total) => total.provider === "latitude")).toEqual({
        provider: "latitude",
        accrued_usd: "0.000000",
        per_hour_usd: "0.000000",
        runs: 0,
        unanswered: 1,
        complete: false,
      });
      expect(spend.providers.find((total) => total.provider === "digitalocean")?.complete).toBe(true);
    } finally {
      await runInDurableObject(indexStub(), (_instance, state) => {
        state.storage.sql.exec("DELETE FROM machines_index WHERE run_id = ?", silent);
      });
    }
  });
});
