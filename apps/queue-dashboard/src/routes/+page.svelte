<script lang="ts">
  import { onMount, untrack } from 'svelte';
  import { goto } from '$app/navigation';
  import { resolve } from '$app/paths';
  import { page } from '$app/state';
  import Check from '@lucide/svelte/icons/check';
  import Plus from '@lucide/svelte/icons/plus';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Search from '@lucide/svelte/icons/search';
  import ServerCog from '@lucide/svelte/icons/server-cog';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import { apiRequest } from '$lib/api';
  import {
    catalogEntrySchema,
    catalogRemovalSchema,
    queueOverviewPageSchema,
    queueStateSchema,
    type CatalogPage,
    type QueueOverviewStatus,
    type QueueState
  } from '$lib/domain';
  import { titleCase } from '$lib/format';
  import { queueGroupLabel, triageQueues, type QueueGroup } from '$lib/queue-triage';
  import {
    DEFAULT_QUEUE_VIEW,
    groupQueues,
    parseQueueView,
    queueClear,
    queueClearConfirmLabel,
    queueClearDescription,
    queueClearLabel,
    queueClearTitle,
    queueFilterCounts,
    queueFilterDescription,
    queueFilterEmptyMessage,
    queueFilterLabel,
    queueFilterSchema,
    queueSortLabel,
    queueSortSchema,
    queueViewSearch,
    selectQueues,
    type QueueClear,
    type QueueView
  } from '$lib/queue-view';
  import { cn } from '$lib/utils';
  import { Alert, AlertDescription, AlertTitle } from '$lib/components/ui/alert';
  import * as AlertDialog from '$lib/components/ui/alert-dialog';
  import { Button } from '$lib/components/ui/button';
  import * as Card from '$lib/components/ui/card';
  import * as Dialog from '$lib/components/ui/dialog';
  import { Input } from '$lib/components/ui/input';
  import * as Select from '$lib/components/ui/select';
  import { Skeleton } from '$lib/components/ui/skeleton';
  import FinishedQueueTable from '$lib/components/finished-queue-table.svelte';
  import QueueCard from '$lib/components/queue-card.svelte';
  import RelativeTime from '$lib/components/relative-time.svelte';

  const ANY_STATE = 'any';
  const SEARCH_DEBOUNCE_MS = 250;

  let catalog = $state<CatalogPage | null>(null);
  let statuses = $state<Record<string, QueueOverviewStatus>>({});
  let statusErrors = $state<Record<string, string>>({});
  let loadError = $state<string | null>(null);
  let loading = $state(true);
  let refreshing = $state(false);
  let lastUpdatedUnixSeconds = $state<number | null>(null);
  let registerOpen = $state(false);
  let registerQueueId = $state('');
  let registerLabel = $state('');
  let registerError = $state<string | null>(null);
  let registering = $state(false);
  let removingQueueIds = $state<string[]>([]);
  let clearing = $state(false);
  let clearError = $state<string | null>(null);
  let searchDraft = $state('');
  let searchTimer: number | undefined;

  const view = $derived(parseQueueView(page.url.searchParams));
  const triaged = $derived(
    triageQueues(
      (catalog?.queues ?? []).map((entry) => ({
        entry,
        status: statuses[entry.queue_id] ?? null,
        statusError: statusErrors[entry.queue_id] ?? null
      }))
    )
  );
  const counts = $derived(queueFilterCounts(triaged, view));
  const sections = $derived(groupQueues(selectQueues(triaged, view)));
  const visibleCount = $derived(
    sections.attention.length + sections.active.length + sections.finished.length
  );
  const clear = $derived(queueClear(triaged, view));
  const cardSections: QueueGroup[] = ['attention', 'active'];

  function viewHref(next: QueueView): string {
    const search = queueViewSearch(next);
    const path = resolve('/');

    return search === '' ? path : `${path}?${search}`;
  }

  function applyView(next: QueueView, replaceState = false): void {
    void goto(viewHref(next), { replaceState, keepFocus: true, noScroll: true });
  }

  function updateSearch(value: string): void {
    searchDraft = value;
    if (searchTimer !== undefined) window.clearTimeout(searchTimer);
    // typing replaces the entry instead of filling the history with keystrokes
    searchTimer = window.setTimeout(() => {
      searchTimer = undefined;
      applyView({ ...view, search: value }, true);
    }, SEARCH_DEBOUNCE_MS);
  }

  function selectState(value: string): void {
    const parsed = queueStateSchema.safeParse(value);
    applyView({ ...view, state: parsed.success ? parsed.data : null });
  }

  function selectSort(value: string): void {
    const parsed = queueSortSchema.safeParse(value);
    applyView({ ...view, sort: parsed.success ? parsed.data : DEFAULT_QUEUE_VIEW.sort });
  }

  function stateLabel(state: QueueState | null): string {
    return state === null ? 'Any state' : titleCase(state);
  }

  function queueName(queueId: string): string {
    const entry = catalog?.queues.find((queue) => queue.queue_id === queueId);

    return entry?.label ?? queueId;
  }

  function dropQueues(queueIds: string[]): void {
    if (!catalog || queueIds.length === 0) return;

    catalog = {
      ...catalog,
      queues: catalog.queues.filter((queue) => !queueIds.includes(queue.queue_id))
    };
    statuses = Object.fromEntries(
      Object.entries(statuses).filter(([queueId]) => !queueIds.includes(queueId))
    );
    statusErrors = Object.fromEntries(
      Object.entries(statusErrors).filter(([queueId]) => !queueIds.includes(queueId))
    );
  }

  async function load(): Promise<void> {
    refreshing = true;
    try {
      const nextOverview = await apiRequest(
        '/api/queue-overviews?limit=100',
        queueOverviewPageSchema
      );
      const nextStatuses: Record<string, QueueOverviewStatus> = {};
      const nextErrors: Record<string, string> = {};
      nextOverview.queues.forEach((queue) => {
        const queueId = queue.entry.queue_id;
        if (queue.status !== null) {
          nextStatuses[queueId] = queue.status;
        } else if (statuses[queueId]) {
          // retain the last good status while the batch endpoint reports an error
          nextStatuses[queueId] = statuses[queueId];
        }
        if (queue.status_error !== null) nextErrors[queueId] = queue.status_error;
      });
      catalog = {
        queues: nextOverview.queues.map((queue) => queue.entry),
        next_before_queue_id: nextOverview.next_before_queue_id ?? null
      };
      statuses = nextStatuses;
      statusErrors = nextErrors;
      loadError = null;
      lastUpdatedUnixSeconds = Math.floor(Date.now() / 1000);
    } catch (error) {
      loadError = error instanceof Error ? error.message : 'Queue data is not available.';
    } finally {
      loading = false;
      refreshing = false;
    }
  }

  async function registerQueue(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    registering = true;
    registerError = null;
    try {
      const entry = await apiRequest(
        `/api/queues/${encodeURIComponent(registerQueueId.trim())}`,
        catalogEntrySchema,
        {
          method: 'PUT',
          body: JSON.stringify({ label: registerLabel.trim() || null })
        }
      );
      const queues = catalog?.queues.filter((queue) => queue.queue_id !== entry.queue_id) ?? [];
      catalog = {
        queues: [entry, ...queues],
        next_before_queue_id: catalog?.next_before_queue_id ?? null
      };
      registerOpen = false;
      registerQueueId = '';
      registerLabel = '';
      await load();
    } catch (error) {
      registerError = error instanceof Error ? error.message : 'The queue could not be added.';
    } finally {
      registering = false;
    }
  }

  async function removeQueue(queueId: string): Promise<void> {
    removingQueueIds = [...removingQueueIds, queueId];
    clearError = null;
    try {
      await apiRequest(`/api/queues/${encodeURIComponent(queueId)}`, catalogRemovalSchema, {
        method: 'DELETE'
      });
      dropQueues([queueId]);
    } catch (error) {
      clearError = `${queueName(queueId)} was not removed. ${
        error instanceof Error ? error.message : 'The queue could not be removed.'
      }`;
    } finally {
      removingQueueIds = removingQueueIds.filter((current) => current !== queueId);
      await load();
    }
  }

  async function clearQueues(target: QueueClear): Promise<void> {
    const queueIds = target.queues.map((queue) => queue.entry.queue_id);
    if (clearing || queueIds.length === 0) return;

    clearing = true;
    clearError = null;
    const removed: string[] = [];
    const failures: string[] = [];
    for (const queueId of queueIds) {
      try {
        await apiRequest(`/api/queues/${encodeURIComponent(queueId)}`, catalogRemovalSchema, {
          method: 'DELETE'
        });
        removed.push(queueId);
      } catch (error) {
        failures.push(error instanceof Error ? error.message : 'A queue could not be cleared.');
      }
    }

    dropQueues(removed);
    if (failures.length > 0) {
      clearError = `${failures.length} ${target.scope} ${failures.length === 1 ? 'queue was' : 'queues were'} not cleared. ${failures[0]}`;
    }
    clearing = false;
    await load();
  }

  // a back or forward step owns the search box again, but only when the
  // operator is not in the middle of typing
  $effect(() => {
    const search = page.url.searchParams.get('search') ?? '';
    untrack(() => {
      if (searchTimer === undefined && search !== searchDraft) searchDraft = search;
    });
  });

  onMount(() => {
    void load();
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') void load();
    }, 5_000);
    const refreshVisible = () => {
      if (document.visibilityState === 'visible') void load();
    };
    document.addEventListener('visibilitychange', refreshVisible);
    return () => {
      window.clearInterval(timer);
      if (searchTimer !== undefined) window.clearTimeout(searchTimer);
      document.removeEventListener('visibilitychange', refreshVisible);
    };
  });
</script>

<svelte:head>
  <title>Queues · Cloudlease Queue</title>
  <meta name="description" content="Monitor Cloudlease Queue and active workers." />
</svelte:head>

<main class="mx-auto min-h-screen max-w-7xl px-4 py-8 sm:px-6 lg:px-8">
  <header class="mb-6 flex flex-col gap-5 sm:flex-row sm:items-end sm:justify-between">
    <div>
      <div class="text-muted-foreground mb-2 flex items-center gap-2 text-sm font-medium">
        <ServerCog class="size-4" aria-hidden="true" />
        Local operator console
      </div>
      <h1 class="text-3xl font-semibold tracking-tight">Cloudlease Queue</h1>
      <p class="text-muted-foreground mt-2 text-sm">
        {#if lastUpdatedUnixSeconds !== null}
          <RelativeTime prefix="Updated" unixSeconds={lastUpdatedUnixSeconds} />
        {:else}
          Waiting for queue data
        {/if}
      </p>
    </div>
    <div class="flex gap-2">
      <Button variant="outline" onclick={() => void load()} disabled={refreshing}>
        <RefreshCw class={refreshing ? 'animate-spin' : undefined} aria-hidden="true" /> Refresh
      </Button>
      <Dialog.Root bind:open={registerOpen}>
        <Dialog.Trigger>
          {#snippet child({ props })}
            <Button {...props}><Plus aria-hidden="true" /> Add queue</Button>
          {/snippet}
        </Dialog.Trigger>
        <Dialog.Content class="sm:max-w-md">
          <form onsubmit={registerQueue}>
            <Dialog.Header>
              <Dialog.Title>Add an existing queue</Dialog.Title>
              <Dialog.Description>
                Register a queue ID so it appears in this console. This does not create a queue.
              </Dialog.Description>
            </Dialog.Header>
            <div class="grid gap-4 py-5">
              <label class="grid gap-2 text-sm font-medium">
                Queue ID
                <Input
                  bind:value={registerQueueId}
                  required
                  autocomplete="off"
                  placeholder="018f3f8a-…"
                />
              </label>
              <label class="grid gap-2 text-sm font-medium">
                Label <span class="text-muted-foreground font-normal">(optional)</span>
                <Input bind:value={registerLabel} maxlength={80} placeholder="Production import" />
              </label>
              {#if registerError}
                <p class="text-destructive text-sm" role="alert">{registerError}</p>
              {/if}
            </div>
            <Dialog.Footer>
              <Button type="submit" disabled={registering || !registerQueueId.trim()}>
                {registering ? 'Adding…' : 'Add queue'}
              </Button>
            </Dialog.Footer>
          </form>
        </Dialog.Content>
      </Dialog.Root>
    </div>
  </header>

  {#if loadError}
    <Alert variant="destructive" class="mb-6">
      <AlertTitle>Queue list is stale</AlertTitle>
      <AlertDescription>{loadError} The last successful data remains visible.</AlertDescription>
    </Alert>
  {/if}

  {#if clearError}
    <Alert variant="destructive" class="mb-6">
      <AlertTitle>Some queues were not removed</AlertTitle>
      <AlertDescription>{clearError}</AlertDescription>
    </Alert>
  {/if}

  {#if !loading && (catalog?.queues.length ?? 0) > 0}
    <div class="bg-muted/40 mb-6 grid gap-3 rounded-xl border p-3">
      <nav class="flex flex-wrap gap-2" aria-label="Queue filter">
        {#each queueFilterSchema.options as option (option)}
          {@const selected = view.filter === option}
          <a
            href={viewHref({ ...view, filter: option })}
            aria-current={selected ? 'page' : undefined}
            title={queueFilterDescription(option)}
            class={cn(
              'focus-visible:ring-ring/50 inline-flex h-8 items-center gap-1.5 rounded-lg border px-2.5 text-sm font-medium transition-colors focus-visible:ring-3 focus-visible:outline-none',
              selected
                ? 'border-primary bg-primary text-primary-foreground'
                : 'border-border bg-background text-muted-foreground hover:bg-muted hover:text-foreground'
            )}
          >
            {#if selected}
              <Check class="size-3.5" aria-hidden="true" />
            {/if}
            {queueFilterLabel(option)}
            <span
              class={cn(
                'rounded-full px-1.5 text-xs tabular-nums',
                selected ? 'bg-primary-foreground/20' : 'bg-muted'
              )}
            >
              {counts[option]}
            </span>
          </a>
        {/each}
      </nav>
      <div class="flex flex-wrap items-center gap-2">
        <div class="relative min-w-56 flex-1">
          <Search
            class="text-muted-foreground pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2"
            aria-hidden="true"
          />
          <Input
            class="bg-background pl-8"
            type="search"
            aria-label="Search queues by label or ID"
            placeholder="Search label or ID"
            value={searchDraft}
            oninput={(event) => updateSearch(event.currentTarget.value)}
          />
        </div>
        <Select.Root type="single" value={view.state ?? ANY_STATE} onValueChange={selectState}>
          <Select.Trigger class="bg-background" aria-label="Filter by queue state">
            {stateLabel(view.state)}
          </Select.Trigger>
          <Select.Content>
            <Select.Item value={ANY_STATE} label="Any state" />
            {#each queueStateSchema.options as state (state)}
              <Select.Item value={state} label={titleCase(state)} />
            {/each}
          </Select.Content>
        </Select.Root>
        <Select.Root type="single" value={view.sort} onValueChange={selectSort}>
          <Select.Trigger class="bg-background" aria-label="Sort queues">
            Sort: {queueSortLabel(view.sort)}
          </Select.Trigger>
          <Select.Content>
            {#each queueSortSchema.options as sort (sort)}
              <Select.Item value={sort} label={queueSortLabel(sort)} />
            {/each}
          </Select.Content>
        </Select.Root>
        {#if clear}
          {@const pending = clear}
          <AlertDialog.Root>
            <AlertDialog.Trigger>
              {#snippet child({ props })}
                <Button {...props} variant="outline" class="ml-auto" disabled={clearing}>
                  <Trash2 aria-hidden="true" />
                  {clearing ? 'Clearing…' : queueClearLabel(pending)}
                </Button>
              {/snippet}
            </AlertDialog.Trigger>
            <AlertDialog.Content>
              <AlertDialog.Header>
                <AlertDialog.Title>{queueClearTitle(pending)}</AlertDialog.Title>
                <AlertDialog.Description>{queueClearDescription(pending)}</AlertDialog.Description>
              </AlertDialog.Header>
              <AlertDialog.Footer>
                <AlertDialog.Cancel>Keep queues</AlertDialog.Cancel>
                <AlertDialog.Action onclick={() => void clearQueues(pending)}>
                  {queueClearConfirmLabel(pending)}
                </AlertDialog.Action>
              </AlertDialog.Footer>
            </AlertDialog.Content>
          </AlertDialog.Root>
        {/if}
      </div>
    </div>
  {/if}

  {#if loading}
    <div class="grid gap-4 md:grid-cols-2 xl:grid-cols-3" aria-label="Loading queues">
      {#each [1, 2, 3] as item (item)}
        <Skeleton class="h-64 rounded-xl" />
      {/each}
    </div>
  {:else if catalog?.queues.length === 0}
    <Card.Root class="border-dashed">
      <Card.Content class="flex min-h-72 flex-col items-center justify-center text-center">
        <ServerCog class="text-muted-foreground mb-4 size-10" aria-hidden="true" />
        <Card.Title>No queues are registered</Card.Title>
        <Card.Description class="mt-2 max-w-md">
          New queues appear after initialization. You can also register an existing queue by ID.
        </Card.Description>
        <Button class="mt-5" onclick={() => (registerOpen = true)}>
          <Plus aria-hidden="true" /> Add queue
        </Button>
      </Card.Content>
    </Card.Root>
  {:else if visibleCount === 0}
    <Card.Root class="border-dashed">
      <Card.Content class="flex min-h-72 flex-col items-center justify-center text-center">
        <ServerCog class="text-muted-foreground mb-4 size-10" aria-hidden="true" />
        <Card.Title>No queues match this view</Card.Title>
        <Card.Description class="mt-2">{queueFilterEmptyMessage(view.filter)}</Card.Description>
        <Button class="mt-5" variant="outline" href={viewHref({ ...DEFAULT_QUEUE_VIEW })}>
          Show active queues
        </Button>
        <Button
          class="mt-2"
          variant="ghost"
          href={viewHref({ ...DEFAULT_QUEUE_VIEW, filter: 'all' })}
        >
          Show all queues
        </Button>
      </Card.Content>
    </Card.Root>
  {:else}
    <div class="grid gap-8">
      {#each cardSections as group (group)}
        {#if sections[group].length > 0}
          <section aria-labelledby={`${group}-heading`}>
            <div class="mb-3 flex items-baseline gap-2">
              <h2 id={`${group}-heading`} class="text-lg font-semibold tracking-tight">
                {queueGroupLabel(group)}
              </h2>
              <span class="text-muted-foreground text-sm tabular-nums">
                {sections[group].length}
              </span>
            </div>
            <div class="grid items-start gap-4 md:grid-cols-2 xl:grid-cols-3">
              {#each sections[group] as queue (queue.entry.queue_id)}
                <QueueCard
                  {queue}
                  removing={removingQueueIds.includes(queue.entry.queue_id)}
                  onRemove={(queueId) => void removeQueue(queueId)}
                />
              {/each}
            </div>
          </section>
        {/if}
      {/each}

      {#if sections.finished.length > 0}
        <section aria-labelledby="finished-heading">
          <div class="mb-3 flex items-baseline gap-2">
            <h2 id="finished-heading" class="text-lg font-semibold tracking-tight">
              {queueGroupLabel('finished')}
            </h2>
            <span class="text-muted-foreground text-sm tabular-nums">
              {sections.finished.length}
            </span>
          </div>
          <Card.Root class="overflow-hidden py-0">
            <FinishedQueueTable
              queues={sections.finished}
              {removingQueueIds}
              onRemove={(queueId) => void removeQueue(queueId)}
            />
          </Card.Root>
        </section>
      {/if}
    </div>
  {/if}
</main>
