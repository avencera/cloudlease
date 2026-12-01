import { describe, expect, test, vi } from 'vitest';
import { upstream } from './queue-api';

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
  });
});
