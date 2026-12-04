import {
  operatorStatusSchema,
  queueClaimControlSchema,
  queueControlsSchema,
  queueRequeueEligibilitySchema,
  upstreamOperatorStatusSchema
} from '$lib/domain';
import {
  failure,
  protocolPayload,
  protocolVersion,
  response,
  upstream,
  UpstreamFailure,
  work
} from '$lib/server/queue-api';
import type { RequestHandler } from './$types';

export const GET: RequestHandler = async (event) => {
  try {
    const version = await protocolVersion(event, event.params.queueId);
    const queueId = encodeURIComponent(event.params.queueId);
    const [statusResult, controlsResult, claimControlResult, requeueResult] = await Promise.all([
      upstream(event, `/v1/status?queue_id=${queueId}`),
      work(event, version, 'queue_controls', { queue_id: event.params.queueId }),
      work(event, version, 'queue_claim_control', { queue_id: event.params.queueId }),
      upstream(event, `/v1/queues/${queueId}/requeue-eligibility`)
    ]);
    const status = upstreamOperatorStatusSchema.parse(statusResult.value);
    const controls = protocolPayload(controlsResult.value, 'queue_controls', queueControlsSchema);
    const claimControl = protocolPayload(
      claimControlResult.value,
      'queue_claim_control',
      queueClaimControlSchema
    );
    const requeue = queueRequeueEligibilitySchema.safeParse(requeueResult.value);
    if (!requeue.success || requeue.data.queue_id !== event.params.queueId) {
      throw new UpstreamFailure(
        502,
        'invalid_response',
        'The queue service returned a requeue answer this dashboard cannot read.'
      );
    }

    return response(
      {
        ...status,
        max_active_leases: controls.max_active_leases,
        claim_mode: claimControl.claim_mode,
        requeue: requeue.data.requeue
      },
      operatorStatusSchema
    );
  } catch (error) {
    return failure(error);
  }
};
