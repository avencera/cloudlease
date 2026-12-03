import { unitInspectionSchema } from '$lib/domain';
import { failure, protocolPayload, protocolVersion, response, work } from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const querySchema = z
  .object({
    after_event_sequence: z.number().int().nonnegative().safe(),
    event_limit: z.number().int().min(1).max(256)
  })
  .strict();

export const GET: RequestHandler = async (event) => {
  try {
    const version = await protocolVersion(event, event.params.queueId);
    const query = querySchema.parse({
      after_event_sequence: Number(event.url.searchParams.get('after_event_sequence') ?? 0),
      event_limit: Number(event.url.searchParams.get('event_limit') ?? 64)
    });
    const result = await work(event, version, 'unit_inspection', {
      queue_id: event.params.queueId,
      unit_id: event.params.unitId,
      ...query
    });
    const inspection = protocolPayload(result.value, 'unit_inspection', unitInspectionSchema);
    return response(inspection, unitInspectionSchema);
  } catch (error) {
    return failure(error);
  }
};
