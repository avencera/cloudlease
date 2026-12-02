// a stateful fake of the Vast.ai endpoints the queue Worker calls, installed over the isolate's
// global fetch so the Rust Worker and its Durable Objects reach it

import { vi } from "vitest";

export const VAST_ORIGIN = "https://vast.test";

export interface VastInstance {
  id: number;
  label: string | null;
  status: string | null;
}

export interface VastCreate {
  offerId: number;
  authorization: string | null;
  body: Record<string, unknown>;
}

// how the next rent of an offer answers
export type RentMode =
  // creates the instance and answers its contract ID
  | "created"
  // answers 410, as for an offer taken before the rent, and creates nothing
  | "unavailable"
  // creates the instance but answers 500, so the Worker cannot know it exists
  | "created-but-500";

export class FakeVast {
  readonly instances = new Map<number, VastInstance>();
  readonly creates: VastCreate[] = [];
  readonly searches: Record<string, unknown>[] = [];
  readonly log: string[] = [];
  // the offers the next searches find, cheapest first
  offers: number[] = [7001];
  // how each rent answers, in order; once used up every rent creates
  rents: RentMode[] = [];
  private nextId = 50_000;

  addInstance(id: number, label: string | null, status: string | null = "running"): void {
    this.instances.set(id, { id, label, status });
  }

  // the deletes of these instances, since other tests' pools may still be cleaning up
  deletesOf(...ids: number[]): string[] {
    const wanted = new Set(ids.map((id) => `DELETE /api/v0/instances/${id}/`));
    return this.log.filter((entry) => wanted.has(entry));
  }

  install(): void {
    const inner = globalThis.fetch;

    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      const request = input instanceof Request ? input : new Request(input, init);
      const url = new URL(request.url);
      if (url.origin !== VAST_ORIGIN) {
        return inner(input, init);
      }
      return this.handle(request, url);
    });
  }

  private async handle(request: Request, url: URL): Promise<Response> {
    const method = request.method;
    const path = url.pathname;
    this.log.push(`${method} ${path}`);
    if (request.headers.get("authorization") !== "Bearer test-vast-key") {
      return Response.json({ success: false, error: "auth_error" }, { status: 401 });
    }

    if (method === "POST" && path === "/api/v0/bundles/") {
      this.searches.push((await request.json()) as Record<string, unknown>);
      return Response.json({ offers: this.offers.map((id) => ({ id, dph_total: 0.5 })) });
    }

    const ask = /^\/api\/v0\/asks\/(\d+)\/$/.exec(path);
    if (method === "PUT" && ask !== null) {
      const body = (await request.json()) as Record<string, unknown>;
      const offerId = Number(ask[1]);
      this.creates.push({ offerId, authorization: request.headers.get("authorization"), body });
      const mode = this.rents.shift() ?? "created";
      if (mode === "unavailable") {
        return Response.json({ success: false, error: "no_such_ask" }, { status: 410 });
      }
      const id = this.nextId++;
      this.instances.set(id, { id, label: (body.label as string) ?? null, status: "loading" });
      if (mode === "created-but-500") {
        return Response.json({ success: false, error: "server_error" }, { status: 500 });
      }
      return Response.json({ success: true, new_contract: id });
    }

    if (method === "GET" && path === "/api/v0/instances/") {
      const instances = [...this.instances.values()].map(instanceJson);
      return Response.json({ instances, instances_found: instances.length });
    }

    const one = /^\/api\/v0\/instances\/(\d+)\/$/.exec(path);
    if (one !== null) {
      const id = Number(one[1]);
      const instance = this.instances.get(id);
      if (method === "GET") {
        // Vast.ai answers a destroyed instance with a null instance
        return Response.json({ instances: instance === undefined ? null : instanceJson(instance) });
      }
      if (method === "DELETE") {
        this.instances.delete(id);
        return Response.json({ success: true });
      }
    }

    return Response.json({ success: false, error: "unexpected_call" }, { status: 500 });
  }
}

function instanceJson(instance: VastInstance) {
  return {
    id: instance.id,
    label: instance.label,
    actual_status: instance.status,
    // the Worker must never copy these into logs or errors
    instance_api_key: "fake-instance-secret",
    extra_env: [["CLOUDECK_BOOTSTRAP_TOKEN", "redacted-by-vast"]],
  };
}

// the five tags a pool's worker instance carries in its label
export function vastLabel(owner: string, generation: number, untilSeconds: number, prefix = "clq"): string {
  return [
    `${prefix}-managed`,
    `${prefix}-owner-${owner}`,
    `${prefix}-gen-${generation}`,
    `${prefix}-kind-instance`,
    `${prefix}-until-${untilSeconds}`,
  ].join(" ");
}
