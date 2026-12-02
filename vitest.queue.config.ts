// the queue Worker in miniflare against fake Vast.ai, Modal adapter and ntfy endpoints
import { cloudflareTest } from "@cloudflare/vitest-pool-workers";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [
    cloudflareTest({
      wrangler: {
        configPath: "apps/queue/wrangler.jsonc",
      },
      miniflare: {
        bindings: {
          CLOUDLEASE_ADMIN_TOKEN: "test-admin-token-0123456789abcdef0123456789",
          CLOUDLEASE_OPERATOR_TOKEN: "test-operator-token-0123456789abcdef01234567",
          CLOUDLEASE_BOOTSTRAP_SIGNING_KEY: "test-bootstrap-signing-key-0123456789abcdef",
          CLOUDLEASE_PUBLIC_URL: "https://queue.test",
          CLOUDLEASE_MODAL_PROVIDER_URL: "https://modal.test",
          CLOUDLEASE_MODAL_PROVIDER_TOKEN: "test-modal-adapter-token",
          VAST_API_KEY: "test-vast-key",
          VAST_API_URL: "https://vast.test/",
          // the pull-only login of profiles whose registry_auth_secret is GHCR
          CLOUDLEASE_SECRET_GHCR: "puller:ghcr-pull-token",
          // a worker secret no Vast.ai launch may ever carry
          CLOUDLEASE_SECRET_HF_TOKEN: "hf-secret-never-sent",
          CLOUDLEASE_TAG_PREFIX: "clq",
          // one 75 cent/hour worker fits, a second does not
          HOURLY_SPEND_CAP_CENTS: "100",
          QUEUE_RUN_SPEND_CAP_CENTS: "1000",
          NTFY_URL: "https://ntfy.test/cloudlease-alerts",
          NTFY_TOKEN: "test-ntfy-token",
        },
      },
    }),
  ],
  test: {
    include: ["apps/queue/test/**/*.worker.test.ts"],
    testTimeout: 30_000,
  },
});
