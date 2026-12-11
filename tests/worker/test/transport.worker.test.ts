import { SELF } from "cloudflare:test";
import { afterEach, describe, expect, it, vi } from "vitest";

// the endpoint the test Worker abandons a request to (tests/worker/src/app.rs)
const STALLED_ORIGIN = "https://stalled.test";

describe("the Worker's provider transport", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("aborts a request's fetch when the request is dropped before it settles", async () => {
    // the stalled endpoint answers nothing and, like a real fetch, fails once aborted; the
    // signal belongs to the Worker's request, so the test only reads what its listener saw
    const requests: Array<{ aborted: boolean }> = [];
    const inner = globalThis.fetch;
    vi.stubGlobal("fetch", (input: RequestInfo | URL, init?: RequestInit) => {
      const request = input instanceof Request ? input : new Request(input, init);
      if (new URL(request.url).origin !== STALLED_ORIGIN) {
        return inner(input, init);
      }
      const signal = init?.signal ?? request.signal;
      const seen = { aborted: false };
      requests.push(seen);

      return new Promise<Response>((_resolve, reject) => {
        signal.addEventListener(
          "abort",
          () => {
            seen.aborted = true;
            reject(signal.reason);
          },
          { once: true },
        );
      });
    });

    const response = await SELF.fetch("https://worker.test/test/abandon", { method: "POST" });

    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({ answered: false });
    expect(requests).toEqual([{ aborted: true }]);
  });
});
