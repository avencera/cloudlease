import { claimModeSchema, claimModeSetOutcomeSchema } from '$lib/domain';
import {
  failure,
  mutationProtocolVersion,
  protocolPayload,
  response,
  work
} from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const bodySchema = z.object({ mutation_id: z.uuid(), claim_mode: claimModeSchema }).strict();

export const POST: RequestHandler = async (event) => {
  try {
    const version = await mutationProtocolVersion(event, event.params.queueId);
    const body = bodySchema.parse(await event.request.json());
    const result = await work(event, version, 'set_queue_claim_mode', {
      queue_id: event.params.queueId,
      ...body
    });
    const outcome = protocolPayload(
      result.value,
      'queue_claim_mode_set',
      claimModeSetOutcomeSchema
    );

    return response(outcome, claimModeSetOutcomeSchema);
  } catch (error) {
    return failure(error);
  }
};
