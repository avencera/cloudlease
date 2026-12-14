// serve GitHub HTTP requests in the same isolate as the fake compute providers
import { vi } from "vitest";

export const API = "https://github.test";
export const REPO = "praveenperera/warpspec";
export const SHA = "a".repeat(40);
export const ACTOR = "praveenperera";
export const TOKEN = "test-actions-token";
export const JIT = btoa("single-use-runner");
export const ROOT = `/repos/${REPO}`;
export const RUN = `${ROOT}/actions/runs/42`;
export const PR = `${ROOT}/pulls/7`;
export const REGISTER = `${ROOT}/actions/runners/generate-jitconfig`;
export const INSTALL = "/app/installations/12/access_tokens";

export class FakeGithub {
  loseRegistrationResponse = false;
  beforeRegistration?: () => Promise<void>;
  readonly requests: { url: string; headers: Headers; body: unknown }[] = [];
  readonly responses = new Map<string, { status: number; body: unknown; headers?: Record<string, string> }>();
  readonly runners = new Map<number, string>();
  readonly busy = new Set<number>();
  private nextRunner = 11;
  readonly run = {
    id: 42, event: "pull_request", status: "in_progress", head_sha: SHA,
    repository: { full_name: REPO }, head_repository: { full_name: REPO },
    actor: { login: ACTOR }, triggering_actor: { login: ACTOR },
    pull_requests: [{ number: 7, head: { sha: SHA } }],
  };
  readonly pr = {
    number: 7, state: "open", user: { login: ACTOR },
    head: { sha: SHA, repo: { full_name: REPO } },
    labels: [{ name: "cloudlease-ci" }],
  };

  get paths() {
    return this.requests.map((request) => new URL(request.url).pathname);
  }

  install() {
    const next = globalThis.fetch;
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      const request = input instanceof Request ? input : new Request(input, init);
      const { origin, pathname } = new URL(request.url);
      if (origin === "https://api.github.com") throw new Error("live GitHub disabled");
      if (origin !== API) return next(input, init);
      const body: unknown = request.body ? await request.json() : null;
      this.requests.push({ url: request.url, headers: request.headers, body });
      const custom = this.responses.get(pathname);
      if (custom) return Response.json(custom.body, { status: custom.status, ...custom.headers && { headers: custom.headers } });
      if (pathname === INSTALL && request.method === "POST") {
        return Response.json({ token: "installation-token" }, { status: 201 });
      }
      if (pathname === REGISTER && request.method === "POST") {
        await this.beforeRegistration?.();
        if (!body || typeof body !== "object" || !("name" in body) || typeof body.name !== "string") return Response.json({}, { status: 400 });
        if ([...this.runners.values()].includes(body.name)) return Response.json({}, { status: 409 });
        const id = this.nextRunner++;
        this.runners.set(id, body.name);
        if (this.loseRegistrationResponse) return Response.json({}, { status: 503 });
        return Response.json({ runner: { id, name: body.name }, encoded_jit_config: JIT }, { status: 201 });
      }
      if (pathname.startsWith(`${ROOT}/actions/runners/`) && request.method === "DELETE") {
        const id = Number(pathname.split("/").at(-1));
        if (this.busy.has(id)) return Response.json({}, { status: 422 });
        return new Response(null, { status: this.runners.delete(id) ? 204 : 404 });
      }
      if (request.method === "GET") {
        if (pathname === `${ROOT}/actions/runners`) {
          const name = new URL(request.url).searchParams.get("name");
          return Response.json({ runners: [...this.runners].filter(([, n]) => n === name).map(([id, name]) => ({ id, name })) });
        }
        if (pathname === RUN) return Response.json(this.run);
        if (pathname === PR) return Response.json(this.pr);
        if (pathname.startsWith(`${ROOT}/actions/jobs/`)) {
          return Response.json({
            id: Number(pathname.split("/").at(-1)),
            status: "queued",
            runner_id: 0,
            runner_name: "",
          });
        }
      }
      return Response.json({}, { status: 404 });
    });
  }
}
