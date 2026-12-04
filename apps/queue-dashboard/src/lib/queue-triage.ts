import type {
  CatalogEntry,
  QueueOverviewStatus,
  QueueState,
  RequeueClosedReason
} from '$lib/domain';

// a terminal queue cannot issue a lease, whatever the claim mode is
const TERMINAL_QUEUE_STATES = new Set<QueueState>([
  'completed',
  'failed',
  'cancelled',
  'deadline_exceeded'
]);

export function isTerminalQueueState(state: QueueState): boolean {
  return TERMINAL_QUEUE_STATES.has(state);
}

// requeue moves a failed queue back to active, so the queue service still accepts its
// claim-mode and lease-limit changes
export function acceptsClaimModeChange(state: QueueState): boolean {
  return state === 'active' || state === 'failed';
}

/** Explains to an operator why a queue no longer accepts a requeue */
export function requeueClosedMessage(reason: RequeueClosedReason): string {
  switch (reason) {
    case 'cancelled':
      return 'A cancelled queue cannot be requeued.';
    case 'deadline_passed':
      return 'The queue deadline has passed, so requeued units would only fail again.';
    case 'managed_pool_drained':
      return 'Its managed pool has stopped for good, so no worker could claim requeued units.';
  }
}

export type QueueRow = {
  entry: CatalogEntry;
  status: QueueOverviewStatus | null;
  statusError: string | null;
};

export type AttentionReason =
  'status_unavailable' | 'queue_failed' | 'deadline_exceeded' | 'stale_workers' | 'failed_units';

export type QueueGroup = 'attention' | 'active' | 'finished';

export type QueueTriage = { group: QueueGroup; reasons: AttentionReason[] };

export type TriagedQueue = QueueRow & { triage: QueueTriage };

const GROUP_LABELS: Record<QueueGroup, string> = {
  attention: 'Needs attention',
  active: 'Active',
  finished: 'Finished'
};

export function queueGroupLabel(group: QueueGroup): string {
  return GROUP_LABELS[group];
}

export function triageQueue(row: QueueRow): QueueTriage {
  const reasons: AttentionReason[] = [];
  if (row.statusError !== null) reasons.push('status_unavailable');

  const summary = row.status?.summary ?? null;
  if (summary) {
    if (summary.state === 'failed') reasons.push('queue_failed');
    if (summary.state === 'deadline_exceeded') reasons.push('deadline_exceeded');
    // worker health only matters while the queue can still lease work
    if (!isTerminalQueueState(summary.state)) {
      if (summary.stale_workers > 0) reasons.push('stale_workers');
      if (summary.failed_units > 0) reasons.push('failed_units');
    }
  }

  if (reasons.length > 0) return { group: 'attention', reasons };
  // an unread status keeps the rich card until the next status arrives
  if (!summary) return { group: 'active', reasons };

  return { group: isTerminalQueueState(summary.state) ? 'finished' : 'active', reasons };
}

export function triageQueues(rows: QueueRow[]): TriagedQueue[] {
  return rows.map((row) => ({ ...row, triage: triageQueue(row) }));
}

const ATTENTION_LABELS: Record<AttentionReason, string> = {
  status_unavailable: 'Status unavailable',
  queue_failed: 'Queue failed',
  deadline_exceeded: 'Deadline exceeded',
  stale_workers: 'Stale workers',
  failed_units: 'Failed units'
};

export function attentionLabel(reason: AttentionReason): string {
  return ATTENTION_LABELS[reason];
}

export function attentionDetail(reason: AttentionReason, row: QueueRow): string {
  const summary = row.status?.summary ?? null;
  switch (reason) {
    case 'status_unavailable':
      return row.statusError ?? 'The queue service did not return a status for this queue.';
    case 'queue_failed':
      return 'Requeue the failed units to make this queue active again.';
    case 'deadline_exceeded':
      return 'The queue deadline passed before all units completed.';
    case 'stale_workers':
      return `${summary?.stale_workers ?? 0} worker heartbeats are late.`;
    case 'failed_units':
      return `${summary?.failed_units ?? 0} units failed while the queue runs.`;
  }
}
