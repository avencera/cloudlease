import { maxActiveLeasesSetOutcomeSchema, maximumActiveLeasesSchema } from '$lib/domain';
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
    max_active_leases: maximumActiveLeasesSchema
  })
  .strict();

export const POST: RequestHandler = async (event) => {
  try {
    const version = await mutationProtocolVersion(event, event.params.queueId);
    const body = bodySchema.parse(await event.request.json());
    const result = await work(event, version, 'set_max_active_leases', {
      queue_id: event.params.queueId,
      ...body
    });
    const outcome = protocolPayload(
      result.value,
      'max_active_leases_set',
      maxActiveLeasesSetOutcomeSchema
    );

    return response(outcome, maxActiveLeasesSetOutcomeSchema);
  } catch (error) {
    return failure(error);
  }
};
