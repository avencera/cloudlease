import { env } from "cloudflare:workers";
import { evictDurableObject, runInDurableObject, SELF } from "cloudflare:test";
import { describe, expect, it, vi } from "vitest";
import {
  ADMIN,
  BASE,
  call,
  CAPABILITIES,
  capabilityDigest,
  claim,
  completeEnvelope,
  createQueue,
  envelope,
  expectRouteError,
  expectWork,
  json,
  lease,
  OPERATOR,
  type ProtocolBody,
  queueFixture,
  register,
  sha256Hex,
  storeAsLegacyV2,
  uuidv7,
  work,
  workerToken,
} from "./support";

describe("cloudlease queue protocol in miniflare", () => {
  it("answers readiness only to the operator and admin tokens", async () => {
    expect(await json(await call("GET", "/v1/ready", OPERATOR))).toEqual({ ready: true });
    expect(await json(await call("GET", "/v1/ready", ADMIN))).toEqual({ ready: true });
    await expectRouteError(await call("GET", "/v1/ready", null), 401, "unauthorized");
    await expectRouteError(await call("GET", "/v1/ready", "some-other-token-0123456789abcdef"), 401, "unauthorized");
  });

  it("creates a queue once and only on the admin token", async () => {
    const queue = await createQueue();
    const body = { request: queue.request, units: queue.units, worker_token: queue.token };

    expect(await json(await call("POST", "/v1/queues", ADMIN, body))).toEqual({
      queue_id: queue.queueId,
      created: false,
      state: "active",
    });
    await expectRouteError(await call("POST", "/v1/queues", OPERATOR, body), 401, "unauthorized");
    // a worker token equal to a deployment secret would hand every worker that authority
    const secret = await createQueueBody(OPERATOR);
    await expectRouteError(await call("POST", "/v1/queues", ADMIN, secret), 400, "invalid_request");
    // only queues CloudDeck created before v3 still speak v2
    const legacy = await queueFixture({ version: 2 });
    const refused = await call("POST", "/v1/queues", ADMIN, {
      request: legacy.request,
      units: legacy.units,
      worker_token: workerToken(),
    });
    await expectRouteError(refused, 400, "invalid_request");
  });

  for (const version of [2, 3] as const) {
    it(`runs protocol v${version} from handshake to byte-exact completion`, async () => {
      const queue = await createQueue();
      if (version === 2) {
        await storeAsLegacyV2(queue.queueId);
      }
      const workerId = `suite-worker-v${version}`;
      // the compact route answers the version the queue was stored with
      expect(await json(await call("GET", `/v1/queues/${queue.queueId}/protocol-version`, OPERATOR))).toEqual({
        queue_id: queue.queueId,
        version,
      });

      if (version === 3) {
        const handshake = await json<{ version: number; result: string; payload: Record<string, unknown> }>(
          await call("POST", "/v1/work/handshake", queue.token, {
            version: 3,
            queue_id: queue.queueId,
            worker_id: workerId,
            capabilities: CAPABILITIES,
          }),
        );
        expect(handshake).toMatchObject({
          version: 3,
          result: "accepted",
          payload: { protocol_version: 3, capability_digest: await capabilityDigest(), capability_bound: false },
        });
      }
      // a v2 queue refuses v3 envelopes, and the reverse
      const other = version === 2 ? 3 : 2;
      const wrong = await work(
        queue.token,
        envelope(other, "register", { queue_id: queue.queueId, worker_id: workerId, mutation_id: uuidv7() }),
      );
      expect(wrong.status).toBe(400);
      expect(wrong.body.payload.code).toBe("unsupported_version");

      await register(queue.token, version, queue.queueId, workerId);
      const first = await claim(queue.token, version, queue.queueId, workerId);
      expect(first?.unit_id).toBe("unit-0");
      if (first === null) {
        return;
      }
      const identity = lease(queue.queueId, workerId, first);

      const renewed = await expectWork(
        queue.token,
        version,
        "renew",
        { lease: identity, mutation_id: uuidv7(), progress: null },
        "renewed",
      );
      expect(renewed.queue_cancelled).toBe(false);

      // whitespace and key order the Worker must keep byte for byte
      const resultText = `{"z": 1,  "a": {"nested": true}}`;
      const complete = await completeEnvelope(version, identity, resultText);
      const completed = await work(queue.token, complete);
      expect(completed.status).toBe(200);
      expect(completed.body).toMatchObject({
        result: "completed",
        payload: { result_digest: await sha256Hex(resultText), already_accepted: false },
      });
      const replayed = await work(queue.token, complete);
      expect(replayed.body.payload.already_accepted).toBe(true);
      // the same mutation with other result bytes and their own digest conflicts
      const changed = resultText.replace(`"z": 1`, `"z": 2`);
      const conflict = await work(
        queue.token,
        complete
          .replace(resultText, changed)
          .replace(await sha256Hex(resultText), await sha256Hex(changed)),
      );
      expect(conflict.status).toBe(409);
      expect(conflict.body.payload.code).toBe("mutation_conflict");

      const results = await expectWork(
        OPERATOR,
        version,
        "unit_results",
        { queue_id: queue.queueId, limit: 10 },
        "unit_results",
      );
      const retained = JSON.stringify(results);
      expect(retained).toContain(await sha256Hex(resultText));

      const inspection = await call(
        "POST",
        "/v1/work",
        OPERATOR,
        envelope(version, "unit_inspection", {
          queue_id: queue.queueId,
          unit_id: "unit-0",
          after_event_sequence: 0,
          event_limit: 32,
        }),
      );
      expect(await inspection.text()).toContain(resultText);

      // the second unit fails for good once its category is not retried
      const second = await claim(queue.token, version, queue.queueId, workerId);
      expect(second?.unit_id).toBe("unit-1");
      if (second === null) {
        return;
      }
      const failed = await expectWork(
        queue.token,
        version,
        "fail",
        {
          lease: lease(queue.queueId, workerId, second),
          mutation_id: uuidv7(),
          category: "application_rejected",
          reason: "the suite rejects this unit",
        },
        "failed",
      );
      expect(failed.unit_state).toBe("failed");
      expect(await claim(queue.token, version, queue.queueId, workerId)).toBeNull();

      // the operator requeues the failed unit, and a result whose digest is not its bytes is
      // refused
      const requeued = await expectWork(
        OPERATOR,
        version,
        "requeue",
        { queue_id: queue.queueId, mutation_id: uuidv7(), unit_ids: ["unit-1"] },
        "requeued",
      );
      expect(requeued.requeued_units).toBe(1);
      const retry = await claim(queue.token, version, queue.queueId, workerId);
      expect(retry?.unit_id).toBe("unit-1");
      if (retry === null) {
        return;
      }
      const retryLease = lease(queue.queueId, workerId, retry);
      const forged = (await completeEnvelope(version, retryLease, `{"ok":true}`)).replace(
        await sha256Hex(`{"ok":true}`),
        await sha256Hex(`{"ok":false}`),
      );
      const refused = await work(queue.token, forged);
      expect(refused.status).toBe(400);
      expect(refused.body.result).toBe("error");
      const done = await work(queue.token, await completeEnvelope(version, retryLease, `{"ok":true}`));
      expect(done.body.result).toBe("completed");

      const status = await json<{ summary: Record<string, unknown> }>(
        await call("GET", `/v1/status?queue_id=${queue.queueId}`, OPERATOR),
      );
      expect(status.summary).toMatchObject({ state: "completed", total_units: 2, completed_units: 2, failed_units: 0 });
    });
  }

  it("checks migrations once per instance and renews without reading either payload", async () => {
    const queue = await createQueue({ units: 1 });
    const workerId = "renew-worker";
    const assignment = await claim(queue.token, 3, queue.queueId, workerId);
    if (!assignment) throw new Error("missing assignment");
    const stub = env.QUEUES.get(env.QUEUES.idFromName(queue.queueId));
    await evictDurableObject(stub);
    const statements: string[] = [];
    await runInDurableObject(stub, (_, state) => {
      const sql = state.storage.sql;
      const execute = sql.exec.bind(sql);
      vi.spyOn(sql, "exec").mockImplementation((query, ...args) => {
        statements.push(query);
        return execute(query, ...args);
      });
    });
    try {
      for (const cold of [true, false]) {
        statements.length = 0;
        const result = await expectWork(queue.token, 3, "renew", {
          lease: lease(queue.queueId, workerId, assignment), mutation_id: uuidv7(), progress: null,
        }, "renewed");
        expect(result.queue_cancelled).toBe(false);
        const reads = statements.filter((sql) => /^SELECT/i.test(sql));
        expect(reads.filter((sql) => /FROM schema_migrations/i.test(sql))).toHaveLength(cold ? 1 : 0);
        if (!cold) expect(statements.join(" ")).not.toMatch(/sqlite_master|schema_migrations/i);
        expect(reads.filter((sql) => /FROM queue AS q/i.test(sql))).toHaveLength(2);
        expect(reads.join(" ")).toMatch(/active_lease_id.*progress_total.*FROM units/is);
        expect(reads.join(" ")).not.toMatch(/\b(request|payload|result|artifact_access_specs)\b|SELECT \*/i);
      }
      statements.length = 0;
      const summary = await expectWork(queue.token, 3, "queue_summary", { queue_id: queue.queueId }, "queue_summary");
      expect(summary.leased_units).toBe(1);
      expect(statements.some((sql) => /FROM units GROUP BY state/i.test(sql))).toBe(true);

      await expectWork(OPERATOR, 3, "cancel", { queue_id: queue.queueId, mutation_id: uuidv7() }, "cancelled");
      statements.length = 0;
      const cancelled = await expectWork(queue.token, 3, "renew", {
        lease: lease(queue.queueId, workerId, assignment), mutation_id: uuidv7(), progress: null,
      }, "renewed");
      expect(cancelled.queue_cancelled).toBe(true);
      expect(statements.join(" ")).not.toMatch(/\b(request|payload|result|artifact_access_specs)\b|SELECT \*/i);
      expect(await expectWork(queue.token, 3, "queue_summary", { queue_id: queue.queueId }, "queue_summary"))
        .toMatchObject({ state: "cancelled", cancelled_units: 1 });
    } finally {
      vi.restoreAllMocks();
    }
  });

  it("groups exact counts by state and subtracts only active progress from the estimate", async () => {
    const fixture = await queueFixture({ units: 7 });
    fixture.request.progress_unit = "items";
    const token = workerToken();
    await json(await call("POST", "/v1/queues", ADMIN, { request: fixture.request, units: fixture.units, worker_token: token }));
    const workerId = "progress-worker";
    const assignment = await claim(token, 3, fixture.queueId, workerId);
    if (!assignment) throw new Error("missing assignment");
    const stub = env.QUEUES.get(env.QUEUES.idFromName(fixture.queueId));
    await runInDurableObject(stub, (_, state) => {
      state.storage.sql.exec(`UPDATE units SET progress_total = 100,
        state = CASE ordinal WHEN 3 THEN 'completed' WHEN 4 THEN 'failed' WHEN 5 THEN 'cancelled' ELSE state END,
        attempt_count = CASE ordinal WHEN 0 THEN 1 WHEN 1 THEN 3 WHEN 3 THEN 2 WHEN 4 THEN 1 ELSE 0 END`);
      state.storage.sql.exec("UPDATE units SET progress_total = NULL WHERE ordinal = 6");
    });
    await expectWork(token, 3, "renew", {
      lease: lease(fixture.queueId, workerId, assignment), mutation_id: uuidv7(),
      progress: { completed_units: 30, total_units: 100, rate: 2 },
    }, "renewed");
    const summary = () => expectWork(token, 3, "queue_summary", { queue_id: fixture.queueId }, "queue_summary");
    expect(await summary()).toMatchObject({
      total_units: 7, pending_units: 3, leased_units: 1, completed_units: 1, failed_units: 1, cancelled_units: 1,
      attempt_count: 7, reschedule_count: 3, eta_seconds: 135,
    });
    // two individually safe totals cross the JS integer boundary before division
    await runInDurableObject(stub, (_, state) => {
      state.storage.sql.exec("UPDATE units SET progress_total = ? WHERE ordinal IN (1, 2)", Number.MAX_SAFE_INTEGER);
    });
    expect((await summary()).eta_seconds).toBe(Number.MAX_SAFE_INTEGER + 35);
  });

  it("keeps worker and operator authority apart", async () => {
    const queue = await createQueue();
    const workerId = "suite-worker-authority";
    await register(queue.token, 3, queue.queueId, workerId);

    const operatorClaim = await work(
      OPERATOR,
      envelope(3, "claim", { queue_id: queue.queueId, worker_id: workerId, mutation_id: uuidv7() }),
    );
    expect(operatorClaim.status).toBe(401);
    expect(operatorClaim.body.payload.code).toBe("unauthorized");

    const workerCancel = await work(queue.token, envelope(3, "cancel", { queue_id: queue.queueId, mutation_id: uuidv7() }));
    expect(workerCancel.status).toBe(401);

    const otherQueue = await createQueue();
    const crossed = await work(
      otherQueue.token,
      envelope(3, "claim", { queue_id: queue.queueId, worker_id: workerId, mutation_id: uuidv7() }),
    );
    expect(crossed.status).toBe(401);
  });

  it("applies operator controls: limits, claim mode, requeue and cancel", async () => {
    const queue = await createQueue({ units: 3 });
    const workerId = "suite-worker-controls";
    await register(queue.token, 3, queue.queueId, workerId);
    const requeueEligibility = async () =>
      json(await call("GET", `/v1/queues/${queue.queueId}/requeue-eligibility`, OPERATOR));
    expect(await requeueEligibility()).toEqual({ queue_id: queue.queueId, requeue: { state: "open" } });

    const limited = await expectWork(
      OPERATOR,
      3,
      "set_max_active_leases",
      { queue_id: queue.queueId, mutation_id: uuidv7(), max_active_leases: 1 },
      "max_active_leases_set",
    );
    expect(limited.max_active_leases).toBe(1);
    const first = await claim(queue.token, 3, queue.queueId, workerId);
    expect(first?.unit_id).toBe("unit-0");
    // the limit of one active lease holds the next unit back
    expect(await claim(queue.token, 3, queue.queueId, workerId)).toBeNull();

    // a leased unit is not the operator's to requeue
    const leased = await work(
      OPERATOR,
      envelope(3, "requeue", { queue_id: queue.queueId, mutation_id: uuidv7(), unit_ids: ["unit-0"] }),
    );
    expect(leased.status).toBe(409);
    expect(leased.body.payload.code).toBe("unit_not_requeueable");

    const paused = await expectWork(
      OPERATOR,
      3,
      "set_queue_claim_mode",
      { queue_id: queue.queueId, mutation_id: uuidv7(), claim_mode: "paused" },
      "queue_claim_mode_set",
    );
    expect(paused.claim_mode).toBe("paused");
    expect(await claim(queue.token, 3, queue.queueId, workerId)).toBeNull();
    await expectWork(
      OPERATOR,
      3,
      "set_queue_claim_mode",
      { queue_id: queue.queueId, mutation_id: uuidv7(), claim_mode: "open" },
      "queue_claim_mode_set",
    );
    await expectWork(
      OPERATOR,
      3,
      "set_max_active_leases",
      { queue_id: queue.queueId, mutation_id: uuidv7(), max_active_leases: 2 },
      "max_active_leases_set",
    );
    expect((await claim(queue.token, 3, queue.queueId, workerId))?.unit_id).toBe("unit-1");

    await expectWork(OPERATOR, 3, "cancel", { queue_id: queue.queueId, mutation_id: uuidv7() }, "cancelled");
    const status = await json<{ summary: { state: string } }>(
      await call("GET", `/v1/status?queue_id=${queue.queueId}`, OPERATOR),
    );
    expect(["cancelling", "cancelled"]).toContain(status.summary.state);
    // the dashboard reads this before it offers requeue, and the mutation agrees
    expect(await requeueEligibility()).toEqual({
      queue_id: queue.queueId,
      requeue: { state: "closed", reason: "cancelled" },
    });
    const closed = await work(
      OPERATOR,
      envelope(3, "requeue", { queue_id: queue.queueId, mutation_id: uuidv7(), unit_ids: ["unit-2"] }),
    );
    expect(closed.status).toBe(409);
    expect(closed.body.payload.code).toBe("queue_closed");
    await expectRouteError(
      await call("GET", `/v1/queues/${queue.queueId}/requeue-eligibility`, queue.token),
      401,
      "unauthorized",
    );
  });

  it("serves the catalog and overview routes the dashboard reads", async () => {
    const queue = await createQueue();

    const label = await json<{ queue_id: string; label: string | null }>(
      await call("PUT", `/v1/queues/${queue.queueId}`, OPERATOR, { label: "suite label" }),
    );
    expect(label).toMatchObject({ queue_id: queue.queueId, label: "suite label" });
    const entry = await json<{ queue_id: string; label: string | null }>(
      await call("GET", `/v1/queues/${queue.queueId}`, OPERATOR),
    );
    expect(entry).toMatchObject({ queue_id: queue.queueId, label: "suite label" });

    const catalog = await json<{ queues: Array<{ queue_id: string }> }>(await call("GET", "/v1/queues?limit=100", OPERATOR));
    expect(catalog.queues.map((entry) => entry.queue_id)).toContain(queue.queueId);

    const overviews = await json<{ queues: Array<{ entry: { queue_id: string }; status: unknown }> }>(
      await call("GET", "/v1/queue-overviews?limit=100", OPERATOR),
    );
    const overview = overviews.queues.find((row) => JSON.stringify(row).includes(queue.queueId));
    expect(overview).toBeDefined();
    expect(JSON.stringify(overview)).toContain("suite label");

    const definition = await json<{ request: { queue_id: string }; request_digest: string }>(
      await call("GET", `/v1/queues/${queue.queueId}/definition`, OPERATOR),
    );
    expect(definition.request.queue_id).toBe(queue.queueId);
    expect(definition.request_digest).toMatch(/^[0-9a-f]{64}$/);
    await expectRouteError(
      await call("GET", `/v1/queues/${queue.queueId}/protocol-version`, queue.token),
      401,
      "unauthorized",
    );

    await expectRouteError(await call("GET", "/v1/queues", ADMIN), 401, "unauthorized");
    await expectRouteError(await call("GET", "/v1/queue-overviews", queue.token), 401, "unauthorized");
    // an active queue cannot leave the catalog
    await expectRouteError(await call("DELETE", `/v1/queues/${queue.queueId}`, OPERATOR), 409, "queue_active");
  });

  it("refuses an unsized body past each public route's limit before the stream ends", async () => {
    // a streamed body carries no content-length, so only the streaming bound can refuse it;
    // the stream sends `bytes` and then stays open until released, so a route that buffered
    // the whole body would never answer
    const heldOpen = (path: string, bytes: number) => {
      const chunk = new TextEncoder().encode("x".repeat(64 * 1024));
      let sent = 0;
      let release = () => {};
      const released = new Promise<void>((resolve) => {
        release = resolve;
      });
      let ended = false;
      const body = new ReadableStream<Uint8Array>({
        async pull(controller) {
          if (sent >= bytes) {
            await released;
            ended = true;
            controller.close();
            return;
          }
          const next = chunk.subarray(0, Math.min(chunk.length, bytes - sent));
          sent += next.length;
          controller.enqueue(next);
        },
        cancel() {
          release();
        },
      });
      const response = SELF.fetch(`${BASE}${path}`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body,
        duplex: "half",
      } as RequestInit);
      return { response, release, ended: () => ended };
    };
    const answerWhileOpen = async (path: string, bytes: number) => {
      const request = heldOpen(path, bytes);
      let timer: ReturnType<typeof setTimeout> | undefined;
      const stalled = new Promise<"stalled">((resolve) => {
        timer = setTimeout(() => resolve("stalled"), 5_000);
      });
      const answer = await Promise.race([request.response, stalled]);
      clearTimeout(timer);
      const endedBeforeAnswer = request.ended();
      // let a stalled request finish so the suite does not leak it
      request.release();
      if (answer === "stalled") {
        await request.response.then((late) => late.body?.cancel());
        throw new Error(`${path} did not answer while its body was still streaming`);
      }
      expect(endedBeforeAnswer).toBe(false);
      return answer;
    };
    const protocolCode = async (response: Response) => {
      const text = await response.text();
      return { status: response.status, code: (JSON.parse(text) as ProtocolBody).payload.code };
    };
    // one 64 KiB chunk past each route's bound
    const past = (limit: number) => limit + 64 * 1024;

    expect(await protocolCode(await answerWhileOpen("/v1/work", past(2 * 1024 * 1024)))).toEqual({
      status: 413,
      code: "request_too_large",
    });
    expect(await protocolCode(await answerWhileOpen("/v1/work/handshake", past(16 * 1024)))).toEqual({
      status: 413,
      code: "request_too_large",
    });
    await expectRouteError(await answerWhileOpen("/v1/work/bootstrap", past(64 * 1024)), 413, "request_too_large");

    // a valid body split across several chunks is read whole and served
    const queue = await createQueue();
    const encoded = new TextEncoder().encode(envelope(3, "queue_controls", { queue_id: queue.queueId }));
    const pieces = [encoded.subarray(0, 7), encoded.subarray(7, 40), encoded.subarray(40)];
    const chunked = await SELF.fetch(`${BASE}/v1/work`, {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${OPERATOR}` },
      body: new ReadableStream<Uint8Array>({
        pull(controller) {
          const next = pieces.shift();
          if (next === undefined) controller.close();
          else controller.enqueue(next);
        },
      }),
      duplex: "half",
    } as RequestInit);
    expect(chunked.status).toBe(200);
    expect(await chunked.json()).toMatchObject({
      version: 3,
      result: "queue_controls",
      payload: { queue_id: queue.queueId },
    });
  });
});

async function createQueueBody(token: string) {
  const fixture = await queueFixture();
  return { request: fixture.request, units: fixture.units, worker_token: token };
}
