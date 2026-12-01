import { describe, expect, it } from 'vitest';
import type { CatalogEntry, QueueOverviewStatus, QueueState } from './domain';
import {
  acceptsClaimModeChange,
  attentionDetail,
  isTerminalQueueState,
  triageQueue,
  type QueueRow
} from './queue-triage';

const queueId = '018f3f8a-7e4b-7cc8-9d5f-8a7b6c5d4e3f';

function entry(overrides: Partial<CatalogEntry> = {}): CatalogEntry {
  return {
    queue_id: queueId,
    label: 'Nightly export',
    registered_at_unix_seconds: 1_700_000_000,
    updated_at_unix_seconds: 1_700_000_000,
    operations: { result_export: null, provider_cleanup: null },
    ...overrides
  };
}

function status(
  state: QueueState,
  overrides: Partial<QueueOverviewStatus['summary']> = {}
): QueueOverviewStatus {
  return {
    claim_mode: 'open',
    max_active_leases: 12,
    summary: {
      queue_id: queueId,
      state,
      total_units: 10,
      pending_units: 0,
      leased_units: 0,
      completed_units: 10,
      failed_units: 0,
      cancelled_units: 0,
      reschedule_count: 0,
      attempt_count: 10,
      active_workers: 0,
      stale_workers: 0,
      aggregate_rate: null,
      eta_seconds: null,
      ...overrides
    }
  };
}

function row(overrides: Partial<QueueRow> = {}): QueueRow {
  return { entry: entry(), status: status('active'), statusError: null, ...overrides };
}

describe('queue triage', () => {
  it('keeps a queue with an unreadable status out of the finished group', () => {
    const triage = triageQueue(
      row({ status: status('completed'), statusError: 'The queue service is not available.' })
    );

    expect(triage.group).toBe('attention');
    expect(triage.reasons).toContain('status_unavailable');
    expect(
      attentionDetail('status_unavailable', row({ statusError: 'The queue service timed out.' }))
    ).toBe('The queue service timed out.');
  });

  it('treats a failed queue as work for the operator, not as finished', () => {
    const triage = triageQueue(row({ status: status('failed', { failed_units: 3 }) }));

    expect(triage.group).toBe('attention');
    expect(triage.reasons).toEqual(['queue_failed']);
  });

  it('reports worker and unit trouble only while the queue can still lease work', () => {
    const running = triageQueue(
      row({ status: status('active', { stale_workers: 1, failed_units: 2 }) })
    );
    const completed = triageQueue(
      row({ status: status('completed', { stale_workers: 1, failed_units: 2 }) })
    );

    expect(running.group).toBe('attention');
    expect(running.reasons).toEqual(['stale_workers', 'failed_units']);
    expect(completed.group).toBe('finished');
    expect(completed.reasons).toEqual([]);
  });

  it('holds a queue without a status in the active group until a status arrives', () => {
    expect(triageQueue(row({ status: null })).group).toBe('active');
  });

  it('groups every terminal state that needs no operator as finished', () => {
    expect(triageQueue(row({ status: status('completed') })).group).toBe('finished');
    expect(triageQueue(row({ status: status('cancelled') })).group).toBe('finished');
    expect(triageQueue(row({ status: status('cancelling') })).group).toBe('active');
    expect(triageQueue(row({ status: status('deadline_exceeded') })).group).toBe('attention');
  });
});

describe('claim control rules', () => {
  it('matches the states that the queue service accepts a claim-mode change for', () => {
    expect(acceptsClaimModeChange('active')).toBe(true);
    expect(acceptsClaimModeChange('failed')).toBe(true);
    expect(acceptsClaimModeChange('cancelling')).toBe(false);
    expect(acceptsClaimModeChange('completed')).toBe(false);
    expect(acceptsClaimModeChange('cancelled')).toBe(false);
    expect(acceptsClaimModeChange('deadline_exceeded')).toBe(false);
  });

  it('counts a queue that cannot lease work as terminal', () => {
    expect(isTerminalQueueState('failed')).toBe(true);
    expect(isTerminalQueueState('active')).toBe(false);
    expect(isTerminalQueueState('cancelling')).toBe(false);
  });
});
