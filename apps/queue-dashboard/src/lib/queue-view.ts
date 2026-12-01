import { z } from 'zod';
import { queueStateSchema, type QueueState } from '$lib/domain';
import { isTerminalQueueState, type QueueGroup, type TriagedQueue } from '$lib/queue-triage';

// the filter answers one operator question at a time: what still runs, what
// needs intervention, what is done, or everything
export const queueFilterSchema = z.enum(['active', 'attention', 'finished', 'all']);
export const queueSortSchema = z.enum(['recent', 'oldest', 'progress', 'name']);

export const queueViewSchema = z
  .object({
    filter: queueFilterSchema,
    state: queueStateSchema.nullable(),
    search: z.string().max(128),
    sort: queueSortSchema
  })
  .strict();

export type QueueFilter = z.infer<typeof queueFilterSchema>;
export type QueueSort = z.infer<typeof queueSortSchema>;
export type QueueView = z.infer<typeof queueViewSchema>;

// a console that opens on finished work buries the queues that need an
// operator, so the plain address shows the unfinished queues first
export const DEFAULT_QUEUE_VIEW: QueueView = {
  filter: 'active',
  state: null,
  search: '',
  sort: 'recent'
};

const FILTER_LABELS: Record<QueueFilter, string> = {
  active: 'Active only',
  attention: 'Needs attention',
  finished: 'Finished',
  all: 'All queues'
};

const FILTER_DESCRIPTIONS: Record<QueueFilter, string> = {
  active: 'Queues that are active or cancelling',
  attention: 'Queues that failed, lost workers, or lost their status',
  finished: 'Queues that reached a final state',
  all: 'Every registered queue'
};

const FILTER_EMPTY_MESSAGES: Record<QueueFilter, string> = {
  active: 'No queue is active or cancelling.',
  attention: 'No queue needs an operator.',
  finished: 'No queue reached a final state.',
  all: 'No queue matches this search.'
};

const SORT_LABELS: Record<QueueSort, string> = {
  recent: 'Recently updated',
  oldest: 'Least recently updated',
  progress: 'Least complete',
  name: 'Name'
};

export function queueFilterLabel(filter: QueueFilter): string {
  return FILTER_LABELS[filter];
}

export function queueFilterDescription(filter: QueueFilter): string {
  return FILTER_DESCRIPTIONS[filter];
}

export function queueFilterEmptyMessage(filter: QueueFilter): string {
  return FILTER_EMPTY_MESSAGES[filter];
}

export function queueSortLabel(sort: QueueSort): string {
  return SORT_LABELS[sort];
}

// an unreadable parameter falls back to the default so a shared link never
// leaves the operator with an empty page
export function parseQueueView(params: URLSearchParams): QueueView {
  const filter = queueFilterSchema.safeParse(params.get('filter') ?? undefined);
  const state = queueStateSchema.safeParse(params.get('state') ?? undefined);
  const sort = queueSortSchema.safeParse(params.get('sort') ?? undefined);

  return {
    filter: filter.success ? filter.data : DEFAULT_QUEUE_VIEW.filter,
    state: state.success ? state.data : DEFAULT_QUEUE_VIEW.state,
    search: (params.get('search') ?? '').slice(0, 128),
    sort: sort.success ? sort.data : DEFAULT_QUEUE_VIEW.sort
  };
}

// defaults stay out of the URL, so the plain dashboard address stays clean and
// still reads back as the default view
export function queueViewSearch(view: QueueView): string {
  const params = new URLSearchParams();
  if (view.filter !== DEFAULT_QUEUE_VIEW.filter) params.set('filter', view.filter);
  if (view.state !== null) params.set('state', view.state);
  if (view.search.trim() !== '') params.set('search', view.search.trim());
  if (view.sort !== DEFAULT_QUEUE_VIEW.sort) params.set('sort', view.sort);

  return params.toString();
}

function matchesSearch(queue: TriagedQueue, search: string): boolean {
  const term = search.trim().toLowerCase();
  if (term === '') return true;

  return (
    queue.entry.queue_id.toLowerCase().includes(term) ||
    (queue.entry.label?.toLowerCase().includes(term) ?? false)
  );
}

function matchesState(queue: TriagedQueue, state: QueueState | null): boolean {
  if (state === null) return true;

  return queue.status?.summary.state === state;
}

function matchesFilter(queue: TriagedQueue, filter: QueueFilter): boolean {
  switch (filter) {
    case 'all':
      return true;
    case 'active':
      return ['active', 'cancelling'].includes(queue.status?.summary.state ?? '');
    default:
      return queue.triage.group === filter;
  }
}

export function filterQueues(queues: TriagedQueue[], view: QueueView): TriagedQueue[] {
  return queues.filter(
    (queue) =>
      matchesFilter(queue, view.filter) &&
      matchesState(queue, view.state) &&
      matchesSearch(queue, view.search)
  );
}

// counts ignore the current filter so every option reports what it would show,
// and follow the search and state so the numbers match the visible list
export function queueFilterCounts(
  queues: TriagedQueue[],
  view: QueueView
): Record<QueueFilter, number> {
  const scoped = queues.filter(
    (queue) => matchesState(queue, view.state) && matchesSearch(queue, view.search)
  );

  return {
    active: scoped.filter((queue) => matchesFilter(queue, 'active')).length,
    attention: scoped.filter((queue) => matchesFilter(queue, 'attention')).length,
    finished: scoped.filter((queue) => matchesFilter(queue, 'finished')).length,
    all: scoped.length
  };
}

function completedFraction(queue: TriagedQueue): number {
  const summary = queue.status?.summary;
  // a queue without a status sorts last instead of pretending to be complete
  if (!summary) return Number.POSITIVE_INFINITY;

  return summary.total_units === 0 ? 1 : summary.completed_units / summary.total_units;
}

function displayName(queue: TriagedQueue): string {
  return queue.entry.label ?? queue.entry.queue_id;
}

export function sortQueues(queues: TriagedQueue[], sort: QueueSort): TriagedQueue[] {
  const sorted = [...queues];
  switch (sort) {
    case 'recent':
      return sorted.sort(
        (left, right) => right.entry.updated_at_unix_seconds - left.entry.updated_at_unix_seconds
      );
    case 'oldest':
      return sorted.sort(
        (left, right) => left.entry.updated_at_unix_seconds - right.entry.updated_at_unix_seconds
      );
    case 'progress':
      return sorted.sort((left, right) => completedFraction(left) - completedFraction(right));
    case 'name':
      return sorted.sort((left, right) =>
        displayName(left).localeCompare(displayName(right), undefined, { numeric: true })
      );
  }
}

export function selectQueues(queues: TriagedQueue[], view: QueueView): TriagedQueue[] {
  return sortQueues(filterQueues(queues, view), view.sort);
}

// the console clears registrations, not queue data, so a queue is removable
// only when it reached a final state and the last status request succeeded: a
// stale status can still report "completed" for a queue that runs again
function isRemovable(queue: TriagedQueue): boolean {
  const state = queue.status?.summary.state;

  return queue.statusError === null && state !== undefined && isTerminalQueueState(state);
}

// "finished" names a set that holds only the queues of the finished group, and
// "ended" names a set that also holds failed or deadline-exceeded queues
export type QueueClearScope = 'finished' | 'ended';

// the absence of this value is the absence of the control: a context without a
// removable queue offers no destructive action at all
export type QueueClear = { scope: QueueClearScope; queues: TriagedQueue[] };

// the bulk clear follows the whole view - filter, search, and state - so the
// operator never removes a registration that the current context hides
export function queueClear(queues: TriagedQueue[], view: QueueView): QueueClear | null {
  const removable = filterQueues(queues, view).filter(isRemovable);
  if (removable.length === 0) return null;

  const finishedOnly = removable.every((queue) => queue.triage.group === 'finished');

  return { scope: finishedOnly ? 'finished' : 'ended', queues: removable };
}

export function queueClearLabel(clear: QueueClear): string {
  return `Clear ${clear.scope} (${clear.queues.length})`;
}

export function queueClearTitle(clear: QueueClear): string {
  return `Clear the ${clear.scope} queues in this view?`;
}

export function queueClearDescription(clear: QueueClear): string {
  const count = clear.queues.length;
  const registrations = count === 1 ? 'registration' : 'registrations';

  return `This removes ${count} ${clear.scope} queue ${registrations} from this console. Queues that can still run stay in the list. Queue results remain in storage.`;
}

export function queueClearConfirmLabel(clear: QueueClear): string {
  const count = clear.queues.length;

  return `Clear ${count} ${count === 1 ? 'queue' : 'queues'}`;
}

// the page keeps the triage order whatever the sort is: broken queues first,
// running queues next, finished queues last
export function groupQueues(queues: TriagedQueue[]): Record<QueueGroup, TriagedQueue[]> {
  return {
    attention: queues.filter((queue) => queue.triage.group === 'attention'),
    active: queues.filter((queue) => queue.triage.group === 'active'),
    finished: queues.filter((queue) => queue.triage.group === 'finished')
  };
}
