import { mutationReceiptSchema } from '$lib/domain';
import {
  failure,
  mutationProtocolVersion,
  protocolPayload,
  response,
  work
} from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const bodySchema = z.object({ mutation_id: z.uuid() }).strict();

export const POST: RequestHandler = async (event) => {
  try {
    const version = await mutationProtocolVersion(event, event.params.queueId);
    const body = bodySchema.parse(await event.request.json());
    const result = await work(event, version, 'cancel', {
      queue_id: event.params.queueId,
      ...body
    });
    const receipt = protocolPayload(result.value, 'cancelled', mutationReceiptSchema);
    return response(receipt, mutationReceiptSchema);
  } catch (error) {
    return failure(error);
  }
};
