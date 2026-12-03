import { describe, expect, test, vi } from 'vitest';
import { POST } from './+server';

const mutationId = '01930000-0000-7000-8000-000000000000';

function requeue(fetch: (request: Request) => Promise<Response>): Promise<Response> {
  const event = {
    params: { queueId: 'q' },
    request: new Request('https://cd.test/api/queues/q/requeue', {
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
  test('keeps a lost requeue unknown when the retry cannot read the queue version', async () => {
    const sent: unknown[] = [];
    const first = vi.fn<(request: Request) => Promise<Response>>(async (request) => {
      if (new URL(request.url).pathname.endsWith('/definition')) {
        return Response.json({ request: { protocol: { version: 3 } } });
      }
      sent.push(await request.json());
      throw new TypeError('connection reset');
    });
    const lost = await requeue(first);
    expect(lost.status).toBe(502);
    expect(await lost.json()).toMatchObject({ outcome_unknown: true });
    expect(sent).toEqual([
      {
        version: 3,
        action: 'requeue',
        payload: { queue_id: 'q', mutation_id: mutationId, unit_ids: ['u1'] }
      }
    ]);

    // the retry never reaches the queue, so the first send's outcome is still unknown
    const retry = vi.fn<(request: Request) => Promise<Response>>(async () => {
      throw new TypeError('connection reset');
    });
    const unreadable = await requeue(retry);
    expect(unreadable.status).toBe(502);
    expect(await unreadable.json()).toMatchObject({ retryable: true, outcome_unknown: true });
    expect(retry).toHaveBeenCalledTimes(1);
  });

  test('keeps the outcome unknown when the definition body breaks after its headers', async () => {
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
    const broken = await requeue(fetch);
    expect(broken.status).toBe(502);
    expect(await broken.json()).toMatchObject({ retryable: true, outcome_unknown: true });
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  test('settles the mutation when the queue does not exist', async () => {
    const fetch = vi.fn<(request: Request) => Promise<Response>>(async () =>
      Response.json({ error: 'not_found', message: 'queue not found' }, { status: 404 })
    );
    const missing = await requeue(fetch);
    expect(missing.status).toBe(404);
    expect(await missing.json()).toMatchObject({ retryable: false, outcome_unknown: false });
    expect(fetch).toHaveBeenCalledTimes(1);
  });
});
