// a fake of the command-only Modal adapter's four operations, installed over the isolate's
// global fetch

import { vi } from "vitest";

export const MODAL_ORIGIN = "https://modal.test";

export interface ModalCall {
  operation: string;
  authorization: string | null;
  body: Record<string, unknown>;
}

interface Sandbox {
  id: string;
  launchId: string;
  state: "active" | "exited" | "absent";
}

export class FakeModal {
  readonly calls: ModalCall[] = [];
  readonly sandboxes = new Map<string, Sandbox>();
  // statuses the next ensures answer with after creating their sandbox anyway, as when the
  // answer is lost or the adapter refuses after Modal accepted the create
  ensureFailures: number[] = [];
  // statuses the next ensures answer with without creating, as when the create fails before
  // Modal accepts it and the adapter has fenced the launch
  ensureRefusals: number[] = [];
  // launches whose refused create lands only once their absence proof is asked for, as when
  // the create settles after the pool's inspection missed it
  readonly lateCreates = new Set<string>();

  operations(): string[] {
    return this.calls.map((call) => call.operation);
  }

  install(): void {
    const inner = globalThis.fetch;

    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      const request = input instanceof Request ? input : new Request(input, init);
      const url = new URL(request.url);
      if (url.origin !== MODAL_ORIGIN) {
        return inner(input, init);
      }
      return this.handle(request, url);
    });
  }

  private async handle(request: Request, url: URL): Promise<Response> {
    const operation = url.pathname.replace(/^\/v1\//, "");
    const body = (await request.json()) as Record<string, unknown>;
    this.calls.push({ operation, authorization: request.headers.get("authorization"), body });
    if (request.headers.get("authorization") !== "Bearer test-modal-adapter-token") {
      return Response.json({ error: "unauthorized" }, { status: 401 });
    }

    switch (operation) {
      case "ensure_worker": {
        const claims = body.bootstrap_claims as { launch_id: string };
        const refusal = this.ensureRefusals.shift();
        if (refusal !== undefined) {
          return Response.json({ error: "uncertain" }, { status: refusal });
        }
        const existing = [...this.sandboxes.values()].find((sandbox) => sandbox.launchId === claims.launch_id);
        const sandbox = existing ?? { id: `sb-${claims.launch_id}`, launchId: claims.launch_id, state: "active" };
        this.sandboxes.set(sandbox.id, sandbox);
        const failure = this.ensureFailures.shift();
        if (failure !== undefined) {
          return Response.json({ error: "failed" }, { status: failure });
        }
        return Response.json({ provider_resource_id: sandbox.id, created: existing === undefined });
      }
      case "inspect_worker": {
        const sandbox = this.find(body.target as Target);
        return Response.json({
          provider_resource_id: sandbox?.id ?? null,
          state: sandbox?.state ?? "absent",
          exit_code: null,
          service_endpoint: null,
        });
      }
      case "terminate_worker": {
        const id = body.provider_resource_id as string;
        const sandbox = this.sandboxes.get(id);
        if (sandbox !== undefined) {
          sandbox.state = "absent";
        }
        return Response.json({ provider_resource_id: id, acknowledged: true });
      }
      case "prove_absence": {
        const target = body.target as Target;
        if (this.lateCreates.delete(target.launch_id)) {
          const id = `sb-${target.launch_id}`;
          this.sandboxes.set(id, { id, launchId: target.launch_id, state: "active" });
        }
        const sandbox = this.find(target);
        if (sandbox !== undefined && sandbox.state !== "absent") {
          return Response.json({ error: "still_present" }, { status: 503 });
        }
        return Response.json({
          proof: {
            launch_id: target.launch_id,
            provider_resource_id: target.provider_resource_id,
            observed_at_unix_seconds: Math.floor(Date.now() / 1000),
            evidence_digest: "e".repeat(64),
          },
        });
      }
      default:
        return Response.json({ error: "unknown_operation" }, { status: 404 });
    }
  }

  private find(target: Target): Sandbox | undefined {
    if (target.provider_resource_id !== null) {
      return this.sandboxes.get(target.provider_resource_id);
    }
    return [...this.sandboxes.values()].find((sandbox) => sandbox.launchId === target.launch_id);
  }
}

interface Target {
  launch_id: string;
  provider_resource_id: string | null;
}
