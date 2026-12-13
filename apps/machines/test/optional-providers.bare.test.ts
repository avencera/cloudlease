// the Worker without phoenixNAP or Latitude.sh credentials and with broken AWS settings
// (vitest.machines-bare.config.ts)

import { runInDurableObject } from "cloudflare:test";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeDigitalOcean } from "../../../tests/worker/test/fake-digitalocean";
import { FakeNtfy } from "./fake-ntfy";
import { call, CLIENT, createMachine, createRun, expectError, gateStub, permits, runBody, scheduled } from "./support";

describe("a Worker without phoenixNAP or Latitude.sh credentials and with broken AWS settings", () => {
  let digitalocean: FakeDigitalOcean;
  let ntfy: FakeNtfy;

  beforeEach(async () => {
    digitalocean = new FakeDigitalOcean();
    digitalocean.install();
    ntfy = new FakeNtfy();
    ntfy.install();
    await permits();
    await runInDurableObject(gateStub(), (_instance, state) => {
      state.storage.sql.exec("DELETE FROM cloudlease_permits");
    });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("refuses a phoenixNAP class with a clear error and keeps serving DigitalOcean classes", async () => {
    const response = await call("POST", "/v1/runs", CLIENT, runBody({ class: "metal" }));
    expect(response.status).toBe(400);
    const body = (await response.json()) as { error: { code: string; message: string } };
    expect(body.error.code).toBe("unknown_class");
    expect(body.error.message).toContain("PNAP_CLIENT_ID");

    const run = await createRun();
    await createMachine(run, "hb-bare-1");
    expect(digitalocean.droplets.size).toBe(1);
  });

  it("refuses a Latitude.sh class with a clear error", async () => {
    const response = await call("POST", "/v1/runs", CLIENT, runBody({ class: "lat" }));
    expect(response.status).toBe(400);
    const body = (await response.json()) as { error: { code: string; message: string } };
    expect(body.error.code).toBe("unknown_class");
    expect(body.error.message).toContain("LATITUDE_API_KEY");
  });

  it("refuses an AWS class whose settings are broken with a clear error", async () => {
    const response = await call("POST", "/v1/runs", CLIENT, runBody({ class: "spot" }));
    expect(response.status).toBe(400);
    const body = (await response.json()) as { error: { code: string; message: string } };
    expect(body.error.code).toBe("unknown_class");
    expect(body.error.message).toContain("settings on this Worker are broken");
    expect(body.error.message).toContain("AWS_SECRET_ACCESS_KEY");
  });

  it("refuses a GCP class without credentials with a clear error", async () => {
    const response = await call("POST", "/v1/runs", CLIENT, runBody({ class: "gcp-spot" }));
    expect(response.status).toBe(400);
    const body = (await response.json()) as { error: { code: string; message: string } };
    expect(body.error.code).toBe("unknown_class");
    expect(body.error.message).toContain("GCP_SERVICE_ACCOUNT_KEY");
    expect(body.error.message).toContain("GCP_PROJECT");
  });

  it("reports the missing credentials on health, since a class needs them", async () => {
    const response = await call("GET", "/v1/health", null);
    expect(response.status).toBe(503);
    expect(await response.json()).toMatchObject({
      ok: false,
      digitalocean: true,
      phoenixnap: false,
      latitude: false,
      aws: false,
      gcp: false,
      // the spend report is optional, so an unset operator token is no failure
      operator: null,
      github_actions: null,
    });
    await expectError(await call("POST", "/v1/runs", CLIENT, runBody({ class: "metal" })), 400, "unknown_class");
  });

  it("refuses every bearer on the spend report while no operator token is set", async () => {
    const since = new Date(Date.now() - 60_000).toISOString();
    await expectError(await call("GET", `/v1/spend?since=${since}`, "operator-test"), 401, "unauthorized");
    await expectError(await call("GET", `/v1/spend?since=${since}`, CLIENT), 403, "forbidden");
  });

  it("sweeps broken AWS settings as a provider it cannot list, and alerts only while a machine holds a permit", async () => {
    // idle sweeps with nothing running do not alert on unlisted providers
    await scheduled();
    await scheduled();
    await scheduled();
    expect(ntfy.titles()).toEqual([]);

    // once a machine holds a permit, the Worker may have resources it can no longer see, so
    // broken AWS settings alert after three sweeps; unset phoenixNAP and Latitude.sh stay out
    const run = await createRun();
    await createMachine(run, "hb-bare-sweep");
    await scheduled();
    await scheduled();
    expect(ntfy.titles()).toEqual([]);
    await scheduled();

    expect(ntfy.titles()).toEqual(["cloudlease: the sweep cannot list aws"]);
    expect(ntfy.sent[0]?.body).toContain("AWS_SECRET_ACCESS_KEY");
  });
});
