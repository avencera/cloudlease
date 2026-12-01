import { describe, expect, it } from 'vitest';
import type { QueueOperation } from '$lib/domain';
import {
  OPERATION_STALE_AFTER_SECONDS,
  operationIdleSeconds,
  queueOperationDisplayState
} from '$lib/queue-operation';

const updatedAt = 1_700_000_000;

function runningOperation(): QueueOperation {
  return {
    state: 'running',
    completed_items: 25,
    total_items: 100,
    updated_at_unix_seconds: updatedAt
  };
}

describe('queue operation display state', () => {
  it('marks a running operation stale when progress stops', () => {
    expect(
      queueOperationDisplayState(runningOperation(), updatedAt + OPERATION_STALE_AFTER_SECONDS)
    ).toBe('stale');
  });

  it('keeps recent and terminal operations unchanged', () => {
    expect(
      queueOperationDisplayState(runningOperation(), updatedAt + OPERATION_STALE_AFTER_SECONDS - 1)
    ).toBe('running');
    expect(
      queueOperationDisplayState(
        {
          state: 'completed',
          total_items: 100,
          updated_at_unix_seconds: updatedAt
        },
        updatedAt + OPERATION_STALE_AFTER_SECONDS
      )
    ).toBe('completed');
  });

  it('does not show a negative idle time when clocks differ', () => {
    expect(operationIdleSeconds(runningOperation(), updatedAt - 10)).toBe(0);
  });
});
