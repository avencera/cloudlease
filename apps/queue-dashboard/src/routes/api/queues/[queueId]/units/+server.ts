import { unitStateSchema, unitSummaryPageSchema } from '$lib/domain';
import { failure, protocolPayload, protocolVersion, response, work } from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const querySchema = z
  .object({
    states: z.array(unitStateSchema).optional(),
    after_ordinal: z.number().int().nonnegative().safe().optional(),
    limit: z.number().int().min(1).max(256)
  })
  .strict();

export const GET: RequestHandler = async (event) => {
  try {
    const version = await protocolVersion(event, event.params.queueId);
    const statesValue = event.url.searchParams.get('states');
    const afterValue = event.url.searchParams.get('after_ordinal');
    const query = querySchema.parse({
      states: statesValue ? statesValue.split(',') : undefined,
      after_ordinal: afterValue === null ? undefined : Number(afterValue),
      limit: Number(event.url.searchParams.get('limit') ?? 50)
    });
    const payload: Record<string, unknown> = {
      queue_id: event.params.queueId,
      limit: query.limit
    };
    if (query.states) payload.states = query.states;
    if (query.after_ordinal !== undefined) payload.after_ordinal = query.after_ordinal;
    const result = await work(event, version, 'unit_summaries', payload);
    const page = protocolPayload(result.value, 'unit_summaries', unitSummaryPageSchema);
    return response(page, unitSummaryPageSchema);
  } catch (error) {
    return failure(error);
  }
};
