// the Worker and its run objects have a token but DigitalOcean is disabled
import { createExecutionContext, createScheduledController, waitOnExecutionContext } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, expect, it, vi } from "vitest";
// @ts-expect-error worker-build emits no declaration for its JavaScript shim
import RustWorker from "../build/index.js";
import { FakeDigitalOcean } from "../../../tests/worker/test/fake-digitalocean";
import { FakeEc2 } from "./fake-ec2";
import { FakeGcp } from "./fake-gcp";
import { FakeLatitude } from "./fake-latitude";
import { FakeNtfy } from "./fake-ntfy";
import { FakePhoenixNap } from "./fake-phoenixnap";
import { BASE, call, CLIENT, runBody, scheduled } from "./support";

afterEach(() => {
  vi.unstubAllGlobals();
});

it("refuses a disabled class and skips the droplet sweep", async () => {
  const fake = new FakeDigitalOcean();
  fake.install();
  new FakePhoenixNap().install();
  new FakeLatitude().install();
  new FakeEc2().install();
  new FakeGcp().install();
  const ntfy = new FakeNtfy();
  ntfy.install();

  const response = await call("POST", "/v1/runs", CLIENT, runBody());
  expect(response.status).toBe(400);
  expect(await response.json()).toMatchObject({
    error: { code: "unknown_class", message: expect.stringContaining("DigitalOcean, which is disabled") },
  });
  await scheduled();
  expect(fake.log).toEqual([]);
  expect(ntfy.sent).toEqual([]);
});

it("fails health if a class still needs DigitalOcean", async () => {
  const response = await call("GET", "/v1/health", null);
  expect(response.status).toBe(503);
  expect(await response.json()).toMatchObject({ config: true, ok: false, digitalocean: false });
});

it("stays healthy with no DigitalOcean classes", async () => {
  const ctx = createExecutionContext();
  const worker = new RustWorker(ctx, {
    ...env,
    MACHINES_CONFIG: {
      api_base: BASE,
      max_run_hours: 12,
      max_machines_per_run: 1,
      run_spend_cap_usd: "0.05",
      classes: {
        metal: {
          provider: "phoenixnap",
          server_type: "s2.c2.large",
          locations: ["SEA"],
          os: "ubuntu/jammy",
          ssh_key_ids: ["5fa54d1e91867c03a0a7b4a4"],
          price_per_hour_usd: "0.02",
          max_hours: 12,
        },
      },
      apps: { homebased: { classes: ["metal"] } },
    },
  });
  const response: Response = await worker.fetch(new Request(`${BASE}/v1/health`));
  await waitOnExecutionContext(ctx);
  expect(response.status).toBe(200);
  expect(await response.json()).toMatchObject({ config: true, ok: true, digitalocean: null, phoenixnap: true });
});

it.each(["yes", true])("keeps sweeping when the switch is invalid: %s", async (value) => {
  const fake = new FakeDigitalOcean();
  fake.install();
  new FakePhoenixNap().install();
  new FakeLatitude().install();
  new FakeEc2().install();
  new FakeGcp().install();
  new FakeNtfy().install();
  const ctx = createExecutionContext();
  const worker = new RustWorker(ctx, { ...env, DIGITALOCEAN_DISABLED: value });
  await worker.scheduled(createScheduledController({ cron: "*/5 * * * *", scheduledTime: new Date() }));
  await waitOnExecutionContext(ctx);
  expect(fake.log).toContain("GET droplets");
});
