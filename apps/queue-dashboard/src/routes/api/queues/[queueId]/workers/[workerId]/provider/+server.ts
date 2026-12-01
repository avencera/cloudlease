import { env } from '$env/dynamic/private';
import { providerInstanceStateSchema } from '$lib/domain';
import { failure, response, UpstreamFailure } from '$lib/server/queue-api';
import { z } from 'zod';
import type { RequestHandler } from './$types';

const VAST_API_ROOT = 'https://console.vast.ai/api/v0';

const querySchema = z.object({ instance_id: z.string().min(1).max(64) }).strict();

// Vast returns a wide instance record; only the liveness fields are read
const vastInstanceSchema = z
  .object({
    instances: z
      .object({
        actual_status: z.string().min(1).max(64).nullish(),
        cur_state: z.string().min(1).max(64).nullish(),
        gpu_name: z.string().min(1).max(128).nullish()
      })
      .nullable()
  })
  .passthrough();

export const GET: RequestHandler = async (event) => {
  try {
    const query = querySchema.parse({
      instance_id: event.url.searchParams.get('instance_id') ?? ''
    });
    const apiKey = event.platform?.env?.VAST_API_KEY ?? env.VAST_API_KEY;
    if (!apiKey) {
      throw new UpstreamFailure(
        503,
        'not_configured',
        'Configure VAST_API_KEY before you read provider state.'
      );
    }

    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 8_000);
    let upstreamResponse: Response;
    try {
      upstreamResponse = await event.fetch(
        `${VAST_API_ROOT}/instances/${encodeURIComponent(query.instance_id)}/?owner=me`,
        { headers: { authorization: `Bearer ${apiKey}` }, signal: controller.signal }
      );
    } catch {
      // never echo the URL or key in the error
      throw new UpstreamFailure(502, 'provider_unavailable', 'Vast.ai is not available.', true);
    } finally {
      clearTimeout(timeout);
    }

    if (upstreamResponse.status === 404) {
      return response(
        { instance_id: query.instance_id, state: null, gpu_name: null },
        providerInstanceStateSchema
      );
    }
    if (!upstreamResponse.ok) {
      throw new UpstreamFailure(
        502,
        'provider_unavailable',
        'Vast.ai returned an error.',
        upstreamResponse.status >= 500
      );
    }

    const body: unknown = await upstreamResponse.json().catch(() => null);
    const parsed = vastInstanceSchema.safeParse(body);
    if (!parsed.success) {
      throw new UpstreamFailure(502, 'invalid_response', 'Vast.ai returned an unreadable record.');
    }
    const instance = parsed.data.instances;
    return response(
      {
        instance_id: query.instance_id,
        state: instance?.actual_status ?? instance?.cur_state ?? null,
        gpu_name: instance?.gpu_name ?? null
      },
      providerInstanceStateSchema
    );
  } catch (error) {
    return failure(error);
  }
};
