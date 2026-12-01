import { describe, expect, it } from 'vitest';
import type { CatalogEntry, QueueOverviewStatus, QueueState } from './domain';
import { triageQueues, type QueueRow, type TriagedQueue } from './queue-triage';
import {
  DEFAULT_QUEUE_VIEW,
  parseQueueView,
  queueClear,
  queueClearConfirmLabel,
  queueClearDescription,
  queueClearLabel,
  queueFilterCounts,
  queueViewSearch,
  selectQueues,
  type QueueView
} from './queue-view';

const queueIds = {
  active: '018f3f8a-7e4b-7cc8-9d5f-8a7b6c5d4e01',
  failed: '018f3f8a-7e4b-7cc8-9d5f-8a7b6c5d4e02',
  completed: '018f3f8a-7e4b-7cc8-9d5f-8a7b6c5d4e03',
  unreadable: '018f3f8a-7e4b-7cc8-9d5f-8a7b6c5d4e04'
};

function row(
  queueId: string,
  label: string | null,
  state: QueueState,
  overrides: {
    updatedAt?: number;
    completedUnits?: number;
    statusError?: string | null;
  } = {}
): QueueRow {
  const entry: CatalogEntry = {
    queue_id: queueId,
    label,
    registered_at_unix_seconds: 1_700_000_000,
    updated_at_unix_seconds: overrides.updatedAt ?? 1_700_000_000,
    operations: { result_export: null, provider_cleanup: null }
  };
  const status: QueueOverviewStatus = {
    claim_mode: 'open',
    max_active_leases: 12,
    summary: {
      queue_id: queueId,
      state,
      total_units: 10,
      pending_units: 0,
      leased_units: 0,
      completed_units: overrides.completedUnits ?? 10,
      failed_units: 0,
      cancelled_units: 0,
      reschedule_count: 0,
      attempt_count: 10,
      active_workers: 0,
      stale_workers: 0,
      aggregate_rate: null,
      eta_seconds: null
    }
  };

  return { entry, status, statusError: overrides.statusError ?? null };
}

const queues: TriagedQueue[] = triageQueues([
  row(queueIds.active, 'Nightly export', 'active', { updatedAt: 1_700_000_300, completedUnits: 2 }),
  row(queueIds.failed, 'Import backfill', 'failed', { updatedAt: 1_700_000_200 }),
  row(queueIds.completed, null, 'completed', { updatedAt: 1_700_000_100 })
]);

function ids(selected: TriagedQueue[]): string[] {
  return selected.map((queue) => queue.entry.queue_id);
}

function view(overrides: Partial<QueueView> = {}): QueueView {
  return { ...DEFAULT_QUEUE_VIEW, ...overrides };
}

describe('queue view parameters', () => {
  it('shows the active queues when the address carries no filter state', () => {
    const parsed = parseQueueView(new URLSearchParams(''));

    expect(parsed).toEqual(DEFAULT_QUEUE_VIEW);
    expect(parsed.filter).toBe('active');
  });

  it('keeps an explicit filter and falls back for an unreadable one', () => {
    expect(parseQueueView(new URLSearchParams('filter=finished')).filter).toBe('finished');
    expect(parseQueueView(new URLSearchParams('filter=broken')).filter).toBe('active');
    expect(parseQueueView(new URLSearchParams('state=failed')).state).toBe('failed');
    expect(parseQueueView(new URLSearchParams('state=stopped')).state).toBe(null);
    expect(parseQueueView(new URLSearchParams('sort=name')).sort).toBe('name');
  });

  it('round-trips a view through the address and leaves defaults out', () => {
    const explicit = view({ filter: 'finished', state: 'completed', search: ' export ' });
    const search = queueViewSearch(explicit);

    expect(queueViewSearch(DEFAULT_QUEUE_VIEW)).toBe('');
    expect(parseQueueView(new URLSearchParams(search))).toEqual({
      ...explicit,
      search: 'export'
    });
  });
});

describe('queue selection', () => {
  it('keeps failed queues in attention and out of the active and finished filters', () => {
    expect(ids(selectQueues(queues, view()))).toEqual([queueIds.active]);
    expect(ids(selectQueues(queues, view({ filter: 'finished' })))).toEqual([queueIds.completed]);
    expect(ids(selectQueues(queues, view({ filter: 'attention' })))).toEqual([queueIds.failed]);
    expect(ids(selectQueues(queues, view({ filter: 'all' })))).toHaveLength(3);
  });

  it('searches the label and the queue ID', () => {
    expect(ids(selectQueues(queues, view({ filter: 'all', search: 'backfill' })))).toEqual([
      queueIds.failed
    ]);
    expect(
      ids(selectQueues(queues, view({ filter: 'all', search: queueIds.completed.slice(-4) })))
    ).toEqual([queueIds.completed]);
    expect(ids(selectQueues(queues, view({ filter: 'all', search: 'nothing' })))).toEqual([]);
  });

  it('sorts by update time, progress, and name', () => {
    expect(ids(selectQueues(queues, view({ filter: 'all', sort: 'recent' })))).toEqual([
      queueIds.active,
      queueIds.failed,
      queueIds.completed
    ]);
    expect(ids(selectQueues(queues, view({ filter: 'all', sort: 'oldest' })))).toEqual([
      queueIds.completed,
      queueIds.failed,
      queueIds.active
    ]);
    expect(ids(selectQueues(queues, view({ filter: 'all', sort: 'progress' })))[0]).toBe(
      queueIds.active
    );
    // a queue without a label sorts by its ID, which keeps the order stable
    expect(ids(selectQueues(queues, view({ filter: 'all', sort: 'name' })))).toEqual([
      queueIds.completed,
      queueIds.failed,
      queueIds.active
    ]);
  });

  it('counts every filter under the current search and state', () => {
    expect(queueFilterCounts(queues, view())).toEqual({
      active: 1,
      attention: 1,
      finished: 1,
      all: 3
    });
    expect(queueFilterCounts(queues, view({ search: 'export' }))).toEqual({
      active: 1,
      attention: 0,
      finished: 0,
      all: 1
    });
    expect(queueFilterCounts(queues, view({ state: 'completed' }))).toEqual({
      active: 0,
      attention: 0,
      finished: 1,
      all: 1
    });
  });
});

describe('bulk clear', () => {
  // a status request that failed leaves the last known state on the card, and
  // that state is too old to authorize a removal
  const stale = triageQueues([
    ...queues,
    row(queueIds.unreadable, 'Stale export', 'completed', {
      statusError: 'Status is not available.'
    })
  ]);

  it('offers no destructive action while the view holds no ended queue', () => {
    expect(queueClear(queues, view())).toBe(null);
    expect(queueClear(queues, view({ filter: 'all', search: 'nightly' }))).toBe(null);
    expect(queueClear([], view({ filter: 'all' }))).toBe(null);
  });

  it('clears the finished queues under the finished filter', () => {
    const clear = queueClear(queues, view({ filter: 'finished' }));

    expect(clear && ids(clear.queues)).toEqual([queueIds.completed]);
    expect(clear && queueClearLabel(clear)).toBe('Clear finished (1)');
    expect(clear && queueClearConfirmLabel(clear)).toBe('Clear 1 queue');
  });

  it('clears only the ended queues under the attention filter', () => {
    const clear = queueClear(queues, view({ filter: 'attention' }));

    // the failed queue ends; a queue that needs an operator but still runs stays
    expect(clear && ids(clear.queues)).toEqual([queueIds.failed]);
    expect(clear && queueClearLabel(clear)).toBe('Clear ended (1)');
  });

  it('names the mixed set of ended queues under the all filter', () => {
    const clear = queueClear(queues, view({ filter: 'all' }));

    expect(clear && ids(clear.queues)).toEqual([queueIds.failed, queueIds.completed]);
    expect(clear && queueClearLabel(clear)).toBe('Clear ended (2)');
    expect(clear && queueClearConfirmLabel(clear)).toBe('Clear 2 queues');
    expect(clear && queueClearDescription(clear)).toContain('2 ended queue registrations');
  });

  it('follows the search and the state scope of the current view', () => {
    const searched = queueClear(queues, view({ filter: 'all', search: 'backfill' }));
    const scoped = queueClear(queues, view({ filter: 'all', state: 'completed' }));

    expect(searched && ids(searched.queues)).toEqual([queueIds.failed]);
    expect(scoped && ids(scoped.queues)).toEqual([queueIds.completed]);
    expect(scoped && queueClearLabel(scoped)).toBe('Clear finished (1)');
    expect(queueClear(queues, view({ filter: 'all', state: 'active' }))).toBe(null);
  });

  it('keeps a queue whose last status request failed', () => {
    const clear = queueClear(stale, view({ filter: 'all' }));

    expect(clear && ids(clear.queues)).not.toContain(queueIds.unreadable);
    expect(queueClear(stale, view({ filter: 'all', search: 'stale' }))).toBe(null);
  });
});
