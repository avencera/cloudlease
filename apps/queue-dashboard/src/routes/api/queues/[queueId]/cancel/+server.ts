import { mutationReceiptSchema } from '$lib/domain';
import { failure, protocolPayload, response, upstream, workBody } from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const bodySchema = z.object({ mutation_id: z.uuid() }).strict();

export const POST: RequestHandler = async (event) => {
  try {
    const body = bodySchema.parse(await event.request.json());
    const result = await upstream(event, '/v1/work', {
      method: 'POST',
      body: workBody('cancel', { queue_id: event.params.queueId, ...body })
    });
    const receipt = protocolPayload(result.value, 'cancelled', mutationReceiptSchema);
    return response(receipt, mutationReceiptSchema);
  } catch (error) {
    return failure(error);
  }
};
