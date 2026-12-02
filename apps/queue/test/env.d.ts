// the bindings of apps/queue/wrangler.jsonc and vitest.queue.config.ts, which the suite
// reads through `env` from "cloudflare:workers"

declare namespace Cloudflare {
  interface Env {
    QUEUES: DurableObjectNamespace;
    QUEUE_CATALOG: DurableObjectNamespace;
    WORKER_PROFILES: DurableObjectNamespace;
    MANAGED_POOLS: DurableObjectNamespace;
    GATE: DurableObjectNamespace;
    MONITOR: DurableObjectNamespace;
    CLOUDLEASE_ADMIN_TOKEN: string;
    CLOUDLEASE_OPERATOR_TOKEN: string;
    CLOUDLEASE_TAG_PREFIX: string;
  }
}
