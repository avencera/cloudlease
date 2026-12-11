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
  // max rows per GET /api/v1/instances/ page
  pageSize = 25;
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
      return Response.json(
        {
          success: false,
          error: "deprecated_endpoint",
          msg: "/api/v0/instances/ is deprecated. Use /api/v1/instances/ instead.",
        },
        { status: 410 },
      );
    }

    if (method === "GET" && path === "/api/v1/instances/") {
      const filtersRaw = url.searchParams.get("select_filters");
      const labelFilter =
        filtersRaw !== null
          ? ((JSON.parse(filtersRaw) as { label?: { eq?: string } }).label?.eq ?? null)
          : null;
      const requestedLimit = Number(url.searchParams.get("limit") ?? this.pageSize);
      const limit = Math.max(1, Math.min(Number.isFinite(requestedLimit) ? requestedLimit : this.pageSize, this.pageSize));
      const afterToken = url.searchParams.get("after_token");
      let afterId: number | null = null;
      if (afterToken !== null) {
        const match = /^after-(\d+)$/.exec(afterToken);
        if (match === null) {
          return Response.json({ success: false, error: "invalid_token", msg: "invalid after_token" }, { status: 400 });
        }
        afterId = Number(match[1]);
      }

      const matching = [...this.instances.values()]
        .sort((a, b) => a.id - b.id)
        .filter((instance) => labelFilter === null || instance.label === labelFilter);
      const remaining = afterId === null ? matching : matching.filter((instance) => instance.id > afterId);
      const slice = remaining.slice(0, limit);
      const hasMore = remaining.length > limit;
      const last = slice.at(-1);
      const nextToken = hasMore && last !== undefined ? `after-${last.id}` : null;
      const instances = slice.map(instanceJson);
      return Response.json({
        success: true,
        total_instances: matching.length,
        instances_found: instances.length,
        label_counts: {},
        instances,
        next_token: nextToken,
      });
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
