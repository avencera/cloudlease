import { describe, expect, test, vi } from 'vitest';
import { POST } from './+server';

const mutationId = '01930000-0000-7000-8000-000000000000';

// each test names its own queue, since the route caches every version it reads
function requeue(
  queueId: string,
  fetch: (request: Request) => Promise<Response>
): Promise<Response> {
  const event = {
    params: { queueId },
    request: new Request(`https://cd.test/api/queues/${queueId}/requeue`, {
      method: 'POST',
      body: JSON.stringify({ mutation_id: mutationId, unit_ids: ['u1'] })
    }),
    fetch,
    platform: {
      env: { CLOUDLEASE_OPERATOR_TOKEN: 'o'.repeat(32), CLOUDLEASE_QUEUE: { fetch } }
    }
  };
  return POST(event as never) as Promise<Response>;
}

describe('requeue route', () => {
  test('reports a requeue whose answer was lost as unknown', async () => {
    const sent: unknown[] = [];
    const lost = await requeue('lost', async (request) => {
      if (new URL(request.url).pathname.endsWith('/protocol-version')) {
        return Response.json({ queue_id: 'lost', version: 3 });
      }
      sent.push(await request.json());
      throw new TypeError('connection reset');
    });
    expect(lost.status).toBe(502);
    expect(await lost.json()).toMatchObject({ retryable: true, outcome: 'unknown' });
    expect(sent).toEqual([
      {
        version: 3,
        action: 'requeue',
        payload: { queue_id: 'lost', mutation_id: mutationId, unit_ids: ['u1'] }
      }
    ]);
  });

  test('reports a failed version lookup as not sent', async () => {
    const fetch = vi.fn<(request: Request) => Promise<Response>>(async () => {
      throw new TypeError('connection reset');
    });
    const unsent = await requeue('unreachable', fetch);
    expect(unsent.status).toBe(502);
    expect(await unsent.json()).toMatchObject({ retryable: true, outcome: 'not_sent' });
    // only the lookup was tried, so the requeue never reached the queue
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(new URL(fetch.mock.calls[0]![0].url).pathname).toBe(
      '/v1/queues/unreachable/protocol-version'
    );
  });

  test('reports a version answer that breaks after its headers as not sent', async () => {
    const fetch = vi.fn<(request: Request) => Promise<Response>>(
      async () =>
        new Response(
          new ReadableStream({
            start(controller) {
              controller.error(new TypeError('connection reset'));
            }
          }),
          { status: 200, headers: { 'content-type': 'application/json' } }
        )
    );
    const broken = await requeue('broken', fetch);
    expect(broken.status).toBe(502);
    expect(await broken.json()).toMatchObject({ retryable: true, outcome: 'not_sent' });
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  test('settles the mutation when the queue does not exist', async () => {
    const fetch = vi.fn<(request: Request) => Promise<Response>>(async () =>
      Response.json({ error: 'queue_not_found', message: 'queue does not exist' }, { status: 404 })
    );
    const missing = await requeue('missing', fetch);
    expect(missing.status).toBe(404);
    expect(await missing.json()).toMatchObject({ retryable: false, outcome: 'settled' });
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  test('keeps the mutation pending when the version route itself is missing', async () => {
    const fetch = vi.fn<(request: Request) => Promise<Response>>(async () =>
      Response.json({ error: 'not_found', message: 'unknown route' }, { status: 404 })
    );
    const unrouted = await requeue('unrouted', fetch);
    expect(unrouted.status).toBe(404);
    expect(await unrouted.json()).toMatchObject({ outcome: 'not_sent' });
    expect(fetch).toHaveBeenCalledTimes(1);
  });
});
