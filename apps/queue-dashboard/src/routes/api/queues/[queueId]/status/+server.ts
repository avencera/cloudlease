import {
  operatorStatusSchema,
  queueClaimControlSchema,
  queueControlsSchema,
  upstreamOperatorStatusSchema
} from '$lib/domain';
import {
  failure,
  protocolPayload,
  protocolVersion,
  response,
  upstream,
  work
} from '$lib/server/queue-api';
import type { RequestHandler } from './$types';

export const GET: RequestHandler = async (event) => {
  try {
    const version = await protocolVersion(event, event.params.queueId);
    const queueId = encodeURIComponent(event.params.queueId);
    const [statusResult, controlsResult, claimControlResult] = await Promise.all([
      upstream(event, `/v1/status?queue_id=${queueId}`),
      work(event, version, 'queue_controls', { queue_id: event.params.queueId }),
      work(event, version, 'queue_claim_control', { queue_id: event.params.queueId })
    ]);
    const status = upstreamOperatorStatusSchema.parse(statusResult.value);
    const controls = protocolPayload(controlsResult.value, 'queue_controls', queueControlsSchema);
    const claimControl = protocolPayload(
      claimControlResult.value,
      'queue_claim_control',
      queueClaimControlSchema
    );

    return response(
      {
        ...status,
        max_active_leases: controls.max_active_leases,
        claim_mode: claimControl.claim_mode
      },
      operatorStatusSchema
    );
  } catch (error) {
    return failure(error);
  }
};
