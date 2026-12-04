import { describe, expect, it } from 'vitest';
import {
  createPendingMutation,
  failedMutationState,
  matchesMutationIntent,
  parsePendingMutation,
  pendingMutationBody,
  pendingMutationPath
} from './pending-mutation';

const mutationId = '01912345-6789-7abc-8def-0123456789ac';

describe('pending mutations', () => {
  it('keeps lease-limit retries bound to the exact requested value', () => {
    const pending = createPendingMutation(
      { action: 'set_max_active_leases', max_active_leases: 8 },
      mutationId
    );

    expect(matchesMutationIntent(pending, pending)).toBe(true);
    expect(
      matchesMutationIntent(pending, {
        action: 'set_max_active_leases',
        max_active_leases: 9
      })
    ).toBe(false);
    expect(pendingMutationPath(pending, 'queue-a')).toBe('/api/queues/queue-a/max-active-leases');
    expect(pendingMutationBody(pending)).toEqual({
      mutation_id: mutationId,
      max_active_leases: 8
    });
  });

  it('rejects invalid stored mutations', () => {
    expect(parsePendingMutation('{"action":"set_max_active_leases","max_active_leases":0}')).toBe(
      null
    );
    expect(parsePendingMutation('not json')).toBe(null);
  });

  it('settles a failed first attempt that sent nothing but not a failed retry', () => {
    expect(failedMutationState('first', 'not_sent')).toBe('settled');
    // an earlier attempt of the same id may have landed with its answer lost
    expect(failedMutationState('retry', 'not_sent')).toBe('unknown');
    expect(failedMutationState('first', 'unknown')).toBe('unknown');
    expect(failedMutationState('retry', 'settled')).toBe('settled');
  });
});
