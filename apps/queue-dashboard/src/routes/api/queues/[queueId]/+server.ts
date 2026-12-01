import { catalogEntrySchema, catalogRemovalSchema } from '$lib/domain';
import { failure, response, upstream } from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const bodySchema = z.object({ label: z.string().max(80).nullable() }).strict();

export const GET: RequestHandler = async (event) => {
  try {
    const result = await upstream(event, `/v1/queues/${encodeURIComponent(event.params.queueId)}`);
    return response(result.value, catalogEntrySchema);
  } catch (error) {
    return failure(error);
  }
};

export const PUT: RequestHandler = async (event) => {
  try {
    const body = bodySchema.parse(await event.request.json());
    const result = await upstream(event, `/v1/queues/${encodeURIComponent(event.params.queueId)}`, {
      method: 'PUT',
      body: JSON.stringify(body)
    });
    return response(result.value, catalogEntrySchema);
  } catch (error) {
    return failure(error);
  }
};

export const DELETE: RequestHandler = async (event) => {
  try {
    const result = await upstream(event, `/v1/queues/${encodeURIComponent(event.params.queueId)}`, {
      method: 'DELETE'
    });
    return response(result.value, catalogRemovalSchema);
  } catch (error) {
    return failure(error);
  }
};
