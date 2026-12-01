import { workerLogPageSchema } from '$lib/domain';
import { failure, protocolPayload, response, upstream, workBody } from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const querySchema = z
  .object({
    after_sequence: z.number().int().nonnegative().safe(),
    limit: z.number().int().min(1).max(256)
  })
  .strict();

export const GET: RequestHandler = async (event) => {
  try {
    const afterValue = event.url.searchParams.get('after_sequence');
    const query = querySchema.parse({
      after_sequence: afterValue === null ? 0 : Number(afterValue),
      limit: Number(event.url.searchParams.get('limit') ?? 256)
    });
    const result = await upstream(event, '/v1/work', {
      method: 'POST',
      body: workBody('worker_logs', {
        queue_id: event.params.queueId,
        worker_id: event.params.workerId,
        after_sequence: query.after_sequence,
        limit: query.limit
      })
    });
    const page = protocolPayload(result.value, 'worker_logs', workerLogPageSchema);
    return response(page, workerLogPageSchema);
  } catch (error) {
    return failure(error);
  }
};
