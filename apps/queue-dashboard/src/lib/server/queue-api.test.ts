import { describe, expect, test, vi } from 'vitest';
import { z } from 'zod';
import {
  ProtocolVersionCache,
  protocolPayload,
  protocolVersion,
  upstream,
  work
} from './queue-api';

const token = 'o'.repeat(32);

function platform(
  overrides: NonNullable<App.Platform['env']>
): NonNullable<Parameters<typeof upstream>[0]['platform']> {
  return { env: { CLOUDLEASE_OPERATOR_TOKEN: token, ...overrides } } as unknown as NonNullable<
    Parameters<typeof upstream>[0]['platform']
  >;
}

describe('queue upstream transport', () => {
  test('uses the production service binding with operator authorization', async () => {
    const serviceFetch = vi.fn<(request: Request) => Promise<Response>>(async () =>
      Response.json({ ok: true })
    );
    const publicFetch = vi.fn<(request: Request) => Promise<Response>>(async () =>
      Response.json({ ok: false })
    );
    const result = await upstream(
      {
        fetch: publicFetch as unknown as typeof fetch,
        platform: platform({
          CLOUDLEASE_QUEUE: { fetch: serviceFetch },
          CLOUDLEASE_QUEUE_BASE_URL: 'https://public.example.com'
        })
      },
      '/v1/queues'
    );

    expect(result).toEqual({ status: 200, value: { ok: true } });
    expect(publicFetch).not.toHaveBeenCalled();
    const request = serviceFetch.mock.calls[0]![0];
    expect(request.url).toBe('https://cloudlease-queue.internal/v1/queues');
    expect(request.headers.get('authorization')).toBe(`Bearer ${token}`);
  });

  test('uses the configured URL when no service binding exists', async () => {
    const publicFetch = vi.fn<(request: Request) => Promise<Response>>(async () =>
      Response.json({ ok: true })
    );
    const result = await upstream(
      {
        fetch: publicFetch as unknown as typeof fetch,
        platform: platform({ CLOUDLEASE_QUEUE_BASE_URL: 'https://public.example.com/root/' })
      },
      '/v1/queues'
    );

    expect(result).toEqual({ status: 200, value: { ok: true } });
    const request = publicFetch.mock.calls[0]![0];
    expect(request.url).toBe('https://public.example.com/v1/queues');
    expect(request.headers.get('authorization')).toBe(`Bearer ${token}`);
    expect(request.redirect).toBe('manual');
  });

  test.each([
    'http://public.example.com',
    'ftp://public.example.com',
    'https://user:pw@public.example.com'
  ])('refuses %s, which would expose the operator token', async (url) => {
    const publicFetch = vi.fn<(request: Request) => Promise<Response>>();
    await expect(
      upstream(
        {
          fetch: publicFetch as unknown as typeof fetch,
          platform: platform({ CLOUDLEASE_QUEUE_BASE_URL: url })
        },
        '/v1/queues'
      )
    ).rejects.toMatchObject({ status: 503, code: 'not_configured' });
    expect(publicFetch).not.toHaveBeenCalled();
  });

  test('allows plain HTTP to a local wrangler dev', async () => {
    const publicFetch = vi.fn<(request: Request) => Promise<Response>>(async () =>
      Response.json({ ok: true })
    );
    await upstream(
      {
        fetch: publicFetch as unknown as typeof fetch,
        platform: platform({ CLOUDLEASE_QUEUE_BASE_URL: 'http://127.0.0.1:8787' })
      },
      '/v1/queues'
    );
    expect(publicFetch.mock.calls[0]![0].url).toBe('http://127.0.0.1:8787/v1/queues');
  });
});

describe('work protocol version', () => {
  function queueService(answer: unknown) {
    const requests: Request[] = [];
    const fetch = vi.fn<(request: Request) => Promise<Response>>(async (request) => {
      requests.push(request);
      if (new URL(request.url).pathname.endsWith('/protocol-version')) {
        return Response.json(answer);
      }
      const body = (await request.clone().json()) as { version: number };
      return Response.json({
        version: body.version,
        result: 'queue_controls',
        payload: { max_active_leases: 4 }
      });
    });
    return { requests, event: { fetch, platform: platform({ CLOUDLEASE_QUEUE: { fetch } }) } };
  }

  test.each([2, 3] as const)('reads v%i once per queue and sends work at it', async (expected) => {
    const cache = new ProtocolVersionCache();
    const { requests, event } = queueService({ queue_id: 'queue a/b', version: expected });
    const version = await protocolVersion(event as never, 'queue a/b', cache);
    expect(version).toBe(expected);
    expect(new URL(requests[0]!.url).pathname).toBe('/v1/queues/queue%20a%2Fb/protocol-version');
    // every later poll of the same queue reuses the answer
    expect(await protocolVersion(event as never, 'queue a/b', cache)).toBe(expected);
    expect(requests).toHaveLength(1);

    const result = await work(event as never, version, 'queue_controls', { queue_id: 'q' });
    expect(await requests[1]!.json()).toEqual({
      version: expected,
      action: 'queue_controls',
      payload: { queue_id: 'q' }
    });
    expect(
      protocolPayload(result.value, 'queue_controls', z.object({ max_active_leases: z.number() }))
    ).toEqual({ max_active_leases: 4 });
  });

  test.each([
    { queue_id: 'q', version: 1 },
    { queue_id: 'another', version: 3 },
    { queue_id: 'q', version: 3, request: {} }
  ])('refuses and does not cache an unreadable answer %j', async (answer) => {
    const cache = new ProtocolVersionCache();
    const { requests, event } = queueService(answer);
    await expect(protocolVersion(event as never, 'q', cache)).rejects.toMatchObject({
      status: 502,
      code: 'invalid_response'
    });
    expect(cache.get('q')).toBeUndefined();
    await expect(protocolVersion(event as never, 'q', cache)).rejects.toThrow();
    expect(requests).toHaveLength(2);
  });

  test('keeps the cache bounded by dropping the oldest queue', () => {
    const cache = new ProtocolVersionCache();
    for (let index = 0; index <= 1_024; index += 1) cache.set(`queue-${index}`, 3);
    expect(cache.get('queue-0')).toBeUndefined();
    expect(cache.get('queue-1')).toBe(3);
    expect(cache.get('queue-1024')).toBe(3);
  });
});
