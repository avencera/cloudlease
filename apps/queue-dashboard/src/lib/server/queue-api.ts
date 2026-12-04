import { env } from '$env/dynamic/private';
import { json, type RequestEvent } from '@sveltejs/kit';
import { z, type ZodType } from 'zod';
import type { MutationOutcome } from '$lib/domain';

type Event = Pick<RequestEvent, 'fetch' | 'platform'>;

type ServiceTarget = { kind: 'service'; fetcher: { fetch(request: Request): Promise<Response> } };
type UrlTarget = { kind: 'url'; baseUrl: string };
type UpstreamTarget = ServiceTarget | UrlTarget;

const DEFAULT_QUEUE_BASE_URL = 'https://cloudlease-queue.avencera.workers.dev';
// plain HTTP would send the operator token in the clear, except to a local `wrangler dev`
const LOOPBACK_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]']);

export class UpstreamFailure extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
    readonly retryable = false,
    readonly outcome: MutationOutcome = 'settled'
  ) {
    super(message);
  }
}

// a read changes nothing, and a mutation the queue answered with a final error is settled,
// so only a mutation whose answer was lost or was a retryable server failure is unknown
function failedOutcome(init: RequestInit, unknown: boolean): MutationOutcome {
  return unknown && init.method !== undefined && init.method !== 'GET' ? 'unknown' : 'settled';
}

function configuration(event: Event): { target: UpstreamTarget; token: string } {
  const service = event.platform?.env?.CLOUDLEASE_QUEUE;
  const baseUrl =
    event.platform?.env?.CLOUDLEASE_QUEUE_BASE_URL ??
    env.CLOUDLEASE_QUEUE_BASE_URL ??
    (import.meta.env.DEV ? DEFAULT_QUEUE_BASE_URL : undefined);
  const token = event.platform?.env?.CLOUDLEASE_OPERATOR_TOKEN ?? env.CLOUDLEASE_OPERATOR_TOKEN;
  if ((!service && !baseUrl) || !token) {
    throw new UpstreamFailure(
      503,
      'not_configured',
      'Configure the queue service or URL and operator token before you start the dashboard.'
    );
  }
  if (token.length < 32 || token.length > 256 || /[^\x21-\x7e]/.test(token)) {
    throw new UpstreamFailure(503, 'not_configured', 'CLOUDLEASE_OPERATOR_TOKEN is not valid.');
  }
  if (service) return { target: { kind: 'service', fetcher: service }, token };
  if (!baseUrl) {
    throw new UpstreamFailure(
      503,
      'not_configured',
      'CLOUDLEASE_QUEUE_BASE_URL is not configured.'
    );
  }

  let url: URL;
  try {
    url = new URL(baseUrl);
  } catch {
    throw new UpstreamFailure(
      503,
      'not_configured',
      'CLOUDLEASE_QUEUE_BASE_URL is not a valid URL.'
    );
  }
  const secure =
    url.protocol === 'https:' || (url.protocol === 'http:' && LOOPBACK_HOSTS.has(url.hostname));
  if (!secure || url.username || url.password) {
    throw new UpstreamFailure(
      503,
      'not_configured',
      'CLOUDLEASE_QUEUE_BASE_URL must be an HTTPS URL, or HTTP on localhost.'
    );
  }
  return { target: { kind: 'url', baseUrl: url.toString() }, token };
}

export async function upstream(
  event: Event,
  path: string,
  init: RequestInit = {}
): Promise<{ status: number; value: unknown }> {
  const { target, token } = configuration(event);
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 8_000);
  const headers = new Headers(init.headers);
  headers.set('authorization', `Bearer ${token}`);
  if (init.body && !headers.has('content-type')) headers.set('content-type', 'application/json');

  try {
    const request = new Request(
      new URL(
        path,
        target.kind === 'service' ? 'https://cloudlease-queue.internal' : target.baseUrl
      ),
      {
        ...init,
        headers,
        // a redirect must not carry the operator token to another origin
        redirect: 'manual',
        signal: controller.signal
      }
    );
    const response = await (target.kind === 'service'
      ? target.fetcher.fetch(request)
      : event.fetch(request));
    const value: unknown = await response.json().catch(() => null);
    if (!response.ok) {
      const error = routeErrorSchema.safeParse(value);
      const protocol = protocolErrorSchema.safeParse(value);
      if (error.success) {
        throw new UpstreamFailure(
          response.status,
          error.data.error,
          error.data.message,
          response.status >= 500,
          failedOutcome(init, response.status >= 500)
        );
      }
      if (protocol.success) {
        throw new UpstreamFailure(
          response.status,
          protocol.data.payload.code,
          protocol.data.payload.message,
          protocol.data.payload.retryable,
          failedOutcome(init, protocol.data.payload.retryable)
        );
      }
      throw new UpstreamFailure(
        response.status,
        'invalid_response',
        'The queue service returned an unreadable error.',
        response.status >= 500,
        failedOutcome(init, response.status >= 500)
      );
    }
    return { status: response.status, value };
  } catch (error) {
    if (error instanceof UpstreamFailure) throw error;
    throw new UpstreamFailure(
      502,
      'upstream_unavailable',
      'The queue service is not available.',
      true,
      failedOutcome(init, true)
    );
  } finally {
    clearTimeout(timeout);
  }
}

const routeErrorSchema = z.object({ error: z.string(), message: z.string() }).strict();
// the queue answers only at the version a queue was created with: 2 for legacy queues, 3 for
// every queue created since
const protocolVersionSchema = z.union([z.literal(2), z.literal(3)]);
export type ProtocolVersion = z.infer<typeof protocolVersionSchema>;
const protocolErrorSchema = z
  .object({
    version: protocolVersionSchema,
    result: z.literal('error'),
    payload: z.object({ code: z.string(), message: z.string(), retryable: z.boolean() }).strict()
  })
  .strict();

export function protocolPayload<T>(
  value: unknown,
  expectedResult: string,
  payloadSchema: ZodType<T>
): T {
  const envelope = z
    .object({ version: protocolVersionSchema, result: z.string(), payload: z.unknown() })
    .strict()
    .safeParse(value);
  if (!envelope.success || envelope.data.result !== expectedResult) {
    throw new UpstreamFailure(
      502,
      'invalid_response',
      'The queue service returned an unexpected protocol result.'
    );
  }
  const payload = payloadSchema.safeParse(envelope.data.payload);
  if (!payload.success) {
    throw new UpstreamFailure(
      502,
      'invalid_response',
      'The queue service returned data that does not match this dashboard.'
    );
  }
  return payload.data;
}

export function response<T>(value: unknown, schema: ZodType<T>): Response {
  const parsed = schema.safeParse(value);
  if (!parsed.success) {
    throw new UpstreamFailure(
      502,
      'invalid_response',
      'The queue service returned data that does not match this dashboard.'
    );
  }
  return json(parsed.data, { headers: { 'cache-control': 'no-store' } });
}

export function failure(error: unknown): Response {
  if (error instanceof z.ZodError) {
    return json(
      {
        error: 'invalid_request',
        message: 'The dashboard request is not valid.',
        retryable: false,
        outcome: 'settled' satisfies MutationOutcome
      },
      { status: 400, headers: { 'cache-control': 'no-store' } }
    );
  }
  const detail =
    error instanceof UpstreamFailure
      ? error
      : new UpstreamFailure(500, 'internal', 'The dashboard could not complete the request.');
  return json(
    {
      error: detail.code,
      message: detail.message,
      retryable: detail.retryable,
      outcome: detail.outcome
    },
    { status: detail.status, headers: { 'cache-control': 'no-store' } }
  );
}

const queueProtocolVersionSchema = z
  .object({ queue_id: z.string(), version: protocolVersionSchema })
  .strict();

// enough for every queue an operator looks at during one isolate's life
const MAX_CACHED_PROTOCOL_VERSIONS = 1_024;

/**
 * Protocol versions already read, by queue id
 *
 * A queue answers at the version it was created with for as long as it exists, so an entry
 * never goes stale; the bound only keeps a long-lived isolate small.
 */
export class ProtocolVersionCache {
  readonly #versions = new Map<string, ProtocolVersion>();

  /** Returns the version already read for one queue */
  get(queueId: string): ProtocolVersion | undefined {
    return this.#versions.get(queueId);
  }

  /** Remembers one queue's version, dropping the oldest entry past the bound */
  set(queueId: string, version: ProtocolVersion): void {
    this.#versions.delete(queueId);
    this.#versions.set(queueId, version);
    if (this.#versions.size > MAX_CACHED_PROTOCOL_VERSIONS) {
      const oldest = this.#versions.keys().next();
      if (!oldest.done) this.#versions.delete(oldest.value);
    }
  }
}

const protocolVersions = new ProtocolVersionCache();

/** Reads the work protocol version the queue was created with, once per queue per isolate */
export async function protocolVersion(
  event: Event,
  queueId: string,
  cache: ProtocolVersionCache = protocolVersions
): Promise<ProtocolVersion> {
  const cached = cache.get(queueId);
  if (cached !== undefined) return cached;

  const result = await upstream(
    event,
    `/v1/queues/${encodeURIComponent(queueId)}/protocol-version`
  );
  const answer = queueProtocolVersionSchema.safeParse(result.value);
  if (!answer.success || answer.data.queue_id !== queueId) {
    throw new UpstreamFailure(
      502,
      'invalid_response',
      'The queue service returned a protocol version this dashboard cannot read.'
    );
  }
  cache.set(queueId, answer.data.version);
  return answer.data.version;
}

/**
 * Reads the queue's protocol version before a mutation
 *
 * A failed lookup means this attempt sent nothing, so it answers `not_sent` and the page,
 * which knows whether an earlier attempt of the same mutation may have landed, decides
 * whether the mutation is settled. Only a queue the service reports missing settles it.
 */
export async function mutationProtocolVersion(
  event: Event,
  queueId: string,
  cache: ProtocolVersionCache = protocolVersions
): Promise<ProtocolVersion> {
  try {
    return await protocolVersion(event, queueId, cache);
  } catch (error) {
    // only the queue's own answer that it does not exist settles the mutation; a 404 for
    // the route itself, as from a queue Worker rolled back past it, says nothing about it
    if (
      error instanceof UpstreamFailure &&
      error.status === 404 &&
      error.code === 'queue_not_found'
    ) {
      throw error;
    }
    const detail =
      error instanceof UpstreamFailure
        ? error
        : new UpstreamFailure(500, 'internal', 'The dashboard could not complete the request.');
    throw new UpstreamFailure(detail.status, detail.code, detail.message, true, 'not_sent');
  }
}

/** Sends one work action to `/v1/work` at the queue's protocol version */
export function work(
  event: Event,
  version: ProtocolVersion,
  action: string,
  payload: Record<string, unknown>
): Promise<{ status: number; value: unknown }> {
  return upstream(event, '/v1/work', {
    method: 'POST',
    body: JSON.stringify({ version, action, payload })
  });
}
