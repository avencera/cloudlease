import { queueOverviewPageSchema } from '$lib/domain';
import { failure, response, upstream } from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const queueIdPattern = /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const querySchema = z
  .object({
    limit: z.number().int().min(1).max(100),
    before_queue_id: z.string().regex(queueIdPattern).optional()
  })
  .strict();

export const GET: RequestHandler = async (event) => {
  try {
    const query = querySchema.parse({
      limit: Number(event.url.searchParams.get('limit') ?? 100),
      before_queue_id: event.url.searchParams.get('before_queue_id') ?? undefined
    });
    const params = new URLSearchParams({ limit: String(query.limit) });
    if (query.before_queue_id !== undefined) {
      params.set('before_queue_id', query.before_queue_id);
    }

    const result = await upstream(event, `/v1/queue-overviews?${params.toString()}`);
    return response(result.value, queueOverviewPageSchema);
  } catch (error) {
    return failure(error);
  }
};
