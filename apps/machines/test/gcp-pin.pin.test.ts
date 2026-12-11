// the machines Worker with a valid GCP key whose project disagrees with gcp_launch.project
// (vitest.machines-gcp-pin.config.ts)

import { createExecutionContext, waitOnExecutionContext } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
// @ts-expect-error worker-build emits no declaration for its JavaScript shim
import RustWorker from "../build/index.js";
import { FakeDigitalOcean } from "../../../tests/worker/test/fake-digitalocean";
import { FakeEc2 } from "./fake-ec2";
import { FakeGcp } from "./fake-gcp";
import { FakeLatitude } from "./fake-latitude";
import { FakeNtfy } from "./fake-ntfy";
import { FakePhoenixNap } from "./fake-phoenixnap";
import { BASE, call, CLIENT, createRun, runBody, scheduled } from "./support";

let gcp: FakeGcp;

describe("GCP single-project and service-account pinning", () => {
  beforeEach(() => {
    new FakeDigitalOcean().install();
    new FakePhoenixNap().install();
    new FakeLatitude().install();
    new FakeEc2().install();
    gcp = new FakeGcp("other-gcp-project");
    gcp.install();
    new FakeNtfy().install();
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("fails health with 503 and refuses GCP runs when GCP_PROJECT disagrees with gcp_launch.project", async () => {
    const health = await call("GET", "/v1/health", null);
    expect(health.status).toBe(503);
    expect(await health.json()).toMatchObject({
      ok: false,
      digitalocean: true,
      phoenixnap: true,
      latitude: true,
      aws: true,
      gcp: false,
    });

    const refused = await call("POST", "/v1/runs", CLIENT, runBody({ class: "gcp-spot" }));
    expect(refused.status).toBe(400);
    const body = (await refused.json()) as { error: { code: string; message: string } };
    expect(body.error.code).toBe("unknown_class");
    expect(body.error.message).toContain("settings on this Worker are broken");
    expect(body.error.message).toContain("gcp_launch.project");

    // other providers stay unaffected
    const doRun = await createRun({ class: "small", name: "pool-do-ok" });
    expect(doRun.class).toBe("small");

    // the sweep also enforces the pin and never queries the mismatched GCP project
    await scheduled();
    expect(gcp.log).toEqual([]);
  });

  it("fails health with 503 when gcp_launch.service_account_email disagrees with the Worker key", async () => {
    const ctx = createExecutionContext();
    const rawEnv = env as unknown as Record<string, unknown>;
    const baseConfig = rawEnv.MACHINES_CONFIG as Record<string, unknown>;
    const customEnv = {
      ...rawEnv,
      MACHINES_CONFIG: {
        ...baseConfig,
        gcp_launch: {
          ...(baseConfig.gcp_launch as Record<string, unknown>),
          project: "other-gcp-project",
          service_account_email: "different-sa@other-gcp-project.iam.gserviceaccount.com",
          vm_service_account: "cloudlease-vm@other-gcp-project.iam.gserviceaccount.com",
        },
      },
    };
    const worker = new RustWorker(ctx, customEnv);
    const response: Response = await worker.fetch(new Request(`${BASE}/v1/health`));
    await waitOnExecutionContext(ctx);
    expect(response.status).toBe(503);
    expect(await response.json()).toMatchObject({ ok: false, config: true, gcp: false });
  });

  it("reports gcp as null on health when no GCP credentials or GCP classes are configured", async () => {
    const ctx = createExecutionContext();
    const rawEnv = env as unknown as Record<string, unknown>;
    const baseConfig = rawEnv.MACHINES_CONFIG as Record<string, unknown>;
    const customEnv = {
      ...rawEnv,
      GCP_SERVICE_ACCOUNT_KEY: "",
      GCP_PROJECT: "",
      GCP_SERVICE_ACCOUNT_EMAIL: "",
      MACHINES_CONFIG: {
        ...baseConfig,
        gcp_launch: undefined,
        class_vars: ["MACHINES_CLASSES_SPOT"],
        apps: {
          homebased: { classes: ["small", "huge", "metal", "lat", "spot"] },
          other: { classes: ["small"] },
        },
      },
    };
    const worker = new RustWorker(ctx, customEnv);
    const response: Response = await worker.fetch(new Request(`${BASE}/v1/health`));
    await waitOnExecutionContext(ctx);
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({ ok: true, gcp: null });
  });
});
