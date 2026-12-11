// a stateful fake of the GCP OAuth2 token endpoint and Compute Engine v1 API cloudlease uses,
// installed over the isolate's global fetch so the Rust Worker and its Durable Objects call it

import { vi } from "vitest";

export const GCP_PROJECT = "cl-test-project";
export const GCP_WORKER_SA = `cloudlease-worker@${GCP_PROJECT}.iam.gserviceaccount.com`;
export const GCP_VM_SA = `cloudlease-vm@${GCP_PROJECT}.iam.gserviceaccount.com`;
export const GCP_API_ORIGIN = "https://compute.gcp.test";
export const GCP_TOKEN_URL = "https://oauth2.gcp.test/token";

export interface GcpInstance {
  id: string;
  zone: string;
  name: string;
  status: string;
  machineType: string;
  provisioningModel: string;
  labels: Record<string, string>;
  startupScript: string;
  body: Record<string, unknown>;
}

interface FakeOperation {
  zone: string;
  name: string;
  pollsLeft: number;
  done: boolean;
  errorCode: string | null;
  pendingInstance: GcpInstance | null;
}

export function gcpLabels(runId: string, generation: number, until?: number): Record<string, string> {
  const labels: Record<string, string> = {
    "clm-managed": "true",
    "clm-owner": runId,
    "clm-gen": String(generation),
    "clm-kind": "instance",
  };
  if (until !== undefined) {
    labels["clm-until"] = String(until);
  }
  return labels;
}

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function gcpError(status: number, reason: string, message: string): Response {
  return json(status, {
    error: {
      code: status,
      message,
      errors: [{ domain: "global", reason, message }],
    },
  });
}

function metadataValue(body: Record<string, unknown>, key: string): string {
  const metadata = body.metadata as { items?: Array<{ key: string; value: string }> } | undefined;
  return metadata?.items?.find((item) => item.key === key)?.value ?? "";
}

function lastSegment(value: string): string {
  return value.split("/").at(-1) ?? value;
}

export class FakeGcp {
  readonly project: string;
  readonly instances = new Map<string, GcpInstance>();
  readonly inserts: Array<{ zone: string; body: Record<string, unknown> }> = [];
  readonly log: string[] = [];
  // zones that fail insert immediately with HTTP 503 ZONE_RESOURCE_POOL_EXHAUSTED
  readonly outOfStockZones = new Set<string>();
  // zones whose async insert operation fails with ZONE_RESOURCE_POOL_EXHAUSTED on poll
  readonly asyncStockoutZones = new Set<string>();
  // zones that simulate a queued Flex-start VM: instance is visible as PENDING and operation stays RUNNING
  readonly queuedZones = new Set<string>();
  // zones reported as unreachable on aggregatedList, which must fail the sweep closed
  unreachables: string[] = [];
  // creates the instance in the store, then answers HTTP 503 as if the response were lost
  loseCreates = false;
  private readonly operations = new Map<string, FakeOperation>();
  private readonly requestIds = new Map<string, string>();
  private readonly tokens = new Set<string>();
  private nextOp = 1;
  private nextToken = 1;

  constructor(project = GCP_PROJECT) {
    this.project = project;
  }

  addInstance(
    zone: string,
    name: string,
    labels: Record<string, string>,
    status = "RUNNING",
    machineType = "n2-standard-4",
    provisioningModel = "SPOT",
  ): string {
    const id = `${zone}__${name}`;
    this.instances.set(id, {
      id,
      zone,
      name,
      status,
      machineType,
      provisioningModel,
      labels,
      startupScript: "",
      body: {},
    });
    return id;
  }

  stop(id: string): void {
    const instance = this.instances.get(id);
    if (instance) {
      instance.status = "TERMINATED";
    }
  }

  install(): void {
    const realFetch = globalThis.fetch;
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      const request = input instanceof Request ? input : new Request(input, init);
      const url = new URL(request.url);
      if (request.url === GCP_TOKEN_URL) {
        return this.token(request);
      }
      if (url.origin === GCP_API_ORIGIN) {
        return this.compute(request, url);
      }
      return realFetch(input, init);
    });
  }

  private async token(request: Request): Promise<Response> {
    if (request.method !== "POST") {
      return json(405, { error: "method_not_allowed" });
    }
    const form = new URLSearchParams(await request.text());
    if (form.get("grant_type") !== "urn:ietf:params:oauth:grant-type:jwt-bearer") {
      return json(400, { error: "unsupported_grant_type" });
    }
    const assertion = form.get("assertion") ?? "";
    const parts = assertion.split(".");
    if (parts.length !== 3) {
      return json(400, { error: "invalid_grant" });
    }
    const claims = JSON.parse(Buffer.from(parts[1] ?? "", "base64url").toString("utf8")) as {
      aud?: string;
      scope?: string;
    };
    if (claims.aud !== GCP_TOKEN_URL || claims.scope !== "https://www.googleapis.com/auth/compute") {
      return json(400, { error: "invalid_grant", error_description: "unexpected claims" });
    }
    const token = `ya29.fake-token-${this.nextToken++}`;
    this.tokens.add(token);
    this.log.push("POST oauth2/token");
    return json(200, { access_token: token, expires_in: 3599, token_type: "Bearer" });
  }

  private async compute(request: Request, url: URL): Promise<Response> {
    const auth = request.headers.get("authorization") ?? "";
    const bearer = auth.startsWith("Bearer ") ? auth.slice(7) : "";
    if (!this.tokens.has(bearer)) {
      return gcpError(401, "authError", "Invalid Credentials");
    }

    const prefix = `/compute/v1/projects/${this.project}/`;
    if (!url.pathname.startsWith(prefix)) {
      return gcpError(403, "forbidden", `unexpected project path ${url.pathname}`);
    }
    const rest = url.pathname.slice(prefix.length);
    const segments = rest.split("/");
    const method = request.method;
    this.log.push(`${method} ${rest}`);

    if (method === "POST" && segments.length === 3 && segments[0] === "zones" && segments[2] === "instances") {
      return this.insert(request, url, segments[1] ?? "");
    }
    if (method === "GET" && segments.length === 4 && segments[0] === "zones" && segments[2] === "operations") {
      return this.getOperation(segments[1] ?? "", segments[3] ?? "");
    }
    if (method === "GET" && segments.length === 4 && segments[0] === "zones" && segments[2] === "instances") {
      return this.getInstance(segments[1] ?? "", segments[3] ?? "");
    }
    if (method === "DELETE" && segments.length === 4 && segments[0] === "zones" && segments[2] === "instances") {
      return this.deleteInstance(segments[1] ?? "", segments[3] ?? "");
    }
    if (method === "GET" && segments.length === 2 && segments[0] === "aggregated" && segments[1] === "instances") {
      return this.aggregatedList();
    }

    return gcpError(404, "notFound", `unknown route ${method} ${rest}`);
  }

  private async insert(request: Request, url: URL, zone: string): Promise<Response> {
    const requestId = url.searchParams.get("requestId");
    if (!requestId) {
      return gcpError(400, "invalid", "missing requestId");
    }
    const existingOp = this.requestIds.get(requestId);
    if (existingOp) {
      return json(200, this.operationJson(existingOp));
    }

    const body = (await request.json()) as Record<string, unknown>;
    this.inserts.push({ zone, body });

    if (this.outOfStockZones.has(zone)) {
      return gcpError(503, "ZONE_RESOURCE_POOL_EXHAUSTED", `no capacity in ${zone}`);
    }

    const name = String(body.name ?? "");
    const id = `${zone}__${name}`;
    if (this.instances.has(id)) {
      return gcpError(409, "alreadyExists", "The resource already exists");
    }

    const scheduling = (body.scheduling ?? {}) as { provisioningModel?: string };
    const instance: GcpInstance = {
      id,
      zone,
      name,
      status: this.queuedZones.has(zone) ? "PENDING" : "RUNNING",
      machineType: lastSegment(String(body.machineType ?? "")),
      provisioningModel: String(scheduling.provisioningModel ?? "STANDARD"),
      labels: (body.labels ?? {}) as Record<string, string>,
      startupScript: metadataValue(body, "startup-script"),
      body,
    };

    const opName = `operation-${this.nextOp++}-${zone}`;
    this.requestIds.set(requestId, opName);

    if (this.asyncStockoutZones.has(zone)) {
      this.operations.set(opName, {
        zone,
        name: opName,
        pollsLeft: 1,
        done: false,
        errorCode: "ZONE_RESOURCE_POOL_EXHAUSTED",
        pendingInstance: null,
      });
      return json(200, this.operationJson(opName));
    }

    if (this.queuedZones.has(zone)) {
      this.instances.set(id, instance);
      this.operations.set(opName, {
        zone,
        name: opName,
        pollsLeft: Number.MAX_SAFE_INTEGER,
        done: false,
        errorCode: null,
        pendingInstance: null,
      });
      return json(200, this.operationJson(opName));
    }

    this.instances.set(id, instance);
    this.operations.set(opName, {
      zone,
      name: opName,
      pollsLeft: 0,
      done: true,
      errorCode: null,
      pendingInstance: null,
    });
    if (this.loseCreates) {
      return gcpError(503, "backendError", "lost response");
    }
    return json(200, this.operationJson(opName));
  }

  private getOperation(zone: string, name: string): Response {
    const op = this.operations.get(name);
    if (!op || op.zone !== zone) {
      return gcpError(404, "notFound", "operation not found");
    }
    if (!op.done && op.pollsLeft < Number.MAX_SAFE_INTEGER) {
      op.pollsLeft = Math.max(0, op.pollsLeft - 1);
      if (op.pollsLeft === 0) {
        op.done = true;
        if (op.pendingInstance) {
          this.instances.set(op.pendingInstance.id, op.pendingInstance);
          op.pendingInstance = null;
        }
      }
    }
    return json(200, this.operationJson(name));
  }

  private operationJson(name: string): Record<string, unknown> {
    const op = this.operations.get(name);
    if (!op) {
      throw new Error(`missing operation ${name}`);
    }
    const payload: Record<string, unknown> = {
      kind: "compute#operation",
      name: op.name,
      zone: `${GCP_API_ORIGIN}/compute/v1/projects/${this.project}/zones/${op.zone}`,
      operationType: "insert",
      status: op.done ? "DONE" : "RUNNING",
    };
    if (op.done && op.errorCode) {
      payload.error = {
        errors: [{ code: op.errorCode, message: `${op.errorCode} in ${op.zone}` }],
      };
      payload.httpErrorStatusCode = 503;
    }
    return payload;
  }

  private getInstance(zone: string, name: string): Response {
    const instance = this.instances.get(`${zone}__${name}`);
    if (!instance) {
      return gcpError(404, "notFound", "instance not found");
    }
    return json(200, this.instanceJson(instance));
  }

  private deleteInstance(zone: string, name: string): Response {
    const key = `${zone}__${name}`;
    if (!this.instances.delete(key)) {
      return gcpError(404, "notFound", "instance not found");
    }
    return json(200, { name: `operation-delete-${this.nextOp++}`, status: "RUNNING" });
  }

  private aggregatedList(): Response {
    const items: Record<string, { instances?: unknown[]; warning?: { code: string; message: string } }> = {};
    for (const instance of this.instances.values()) {
      const scope = `zones/${instance.zone}`;
      items[scope] ??= { instances: [] };
      items[scope].instances?.push(this.instanceJson(instance));
    }
    items["zones/europe-west4-c"] ??= {
      warning: { code: "NO_RESULTS_ON_PAGE", message: "There are no results for scope." },
    };
    const body: Record<string, unknown> = {
      kind: "compute#instanceAggregatedList",
      items,
    };
    if (this.unreachables.length > 0) {
      body.unreachables = [...this.unreachables];
    }
    return json(200, body);
  }

  private instanceJson(instance: GcpInstance): Record<string, unknown> {
    return {
      kind: "compute#instance",
      name: instance.name,
      zone: `${GCP_API_ORIGIN}/compute/v1/projects/${this.project}/zones/${instance.zone}`,
      status: instance.status,
      machineType: `${GCP_API_ORIGIN}/compute/v1/projects/${this.project}/zones/${instance.zone}/machineTypes/${instance.machineType}`,
      labels: instance.labels,
      scheduling: { provisioningModel: instance.provisioningModel },
    };
  }
}
