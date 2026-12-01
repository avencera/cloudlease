import { catalogPageSchema } from '$lib/domain';
import { failure, response, upstream } from '$lib/server/queue-api';
import type { RequestHandler } from './$types';

export const GET: RequestHandler = async (event) => {
  try {
    const query = event.url.searchParams.toString();
    const result = await upstream(event, `/v1/queues${query ? `?${query}` : ''}`);
    return response(result.value, catalogPageSchema);
  } catch (error) {
    return failure(error);
  }
};
