import { requeueOutcomeSchema } from '$lib/domain';
import {
  failure,
  mutationProtocolVersion,
  protocolPayload,
  response,
  work
} from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const bodySchema = z
  .object({
    mutation_id: z.uuid(),
    unit_ids: z.array(z.string().min(1).max(128)).min(1).max(10_000)
  })
  .strict();

export const POST: RequestHandler = async (event) => {
  try {
    const version = await mutationProtocolVersion(event, event.params.queueId);
    const body = bodySchema.parse(await event.request.json());
    const result = await work(event, version, 'requeue', {
      queue_id: event.params.queueId,
      ...body
    });
    const outcome = protocolPayload(result.value, 'requeued', requeueOutcomeSchema);
    return response(outcome, requeueOutcomeSchema);
  } catch (error) {
    return failure(error);
  }
};
