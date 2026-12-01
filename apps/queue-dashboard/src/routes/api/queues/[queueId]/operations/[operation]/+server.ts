import { catalogEntrySchema, queueOperationUpdateSchema } from '$lib/domain';
import { failure, response, upstream } from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const operationSchema = z.enum(['result_export', 'provider_cleanup']);

export const PUT: RequestHandler = async (event) => {
  try {
    const operation = operationSchema.parse(event.params.operation);
    const body = queueOperationUpdateSchema.parse(await event.request.json());
    const result = await upstream(
      event,
      `/v1/queues/${encodeURIComponent(event.params.queueId)}/operations/${operation}`,
      { method: 'PUT', body: JSON.stringify(body) }
    );
    return response(result.value, catalogEntrySchema);
  } catch (error) {
    return failure(error);
  }
};
