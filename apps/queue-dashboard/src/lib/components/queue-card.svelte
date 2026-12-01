<script lang="ts">
  import { resolve } from '$app/paths';
  import ArrowRight from '@lucide/svelte/icons/arrow-right';
  import CirclePause from '@lucide/svelte/icons/circle-pause';
  import TriangleAlert from '@lucide/svelte/icons/triangle-alert';
  import { formatCount, formatDuration, formatRate, shortId } from '$lib/format';
  import {
    acceptsClaimModeChange,
    attentionDetail,
    attentionLabel,
    isTerminalQueueState,
    type TriagedQueue
  } from '$lib/queue-triage';
  import { Badge } from '$lib/components/ui/badge';
  import { Button } from '$lib/components/ui/button';
  import * as Card from '$lib/components/ui/card';
  import { Progress } from '$lib/components/ui/progress';
  import { Skeleton } from '$lib/components/ui/skeleton';
  import CopyIdButton from '$lib/components/copy-id-button.svelte';
  import QueueOperations from '$lib/components/queue-operations.svelte';
  import QueueStateBadge from '$lib/components/queue-state-badge.svelte';
  import RelativeTime from '$lib/components/relative-time.svelte';
  import RemoveQueueDialog from '$lib/components/remove-queue-dialog.svelte';

  type Metric = { label: string; value: string; hint?: string };

  let {
    queue,
    removing = false,
    onRemove
  }: { queue: TriagedQueue; removing?: boolean; onRemove: (queueId: string) => void } = $props();

  const summary = $derived(queue.status?.summary ?? null);
  const href = $derived(resolve('/queues/[queueId]', { queueId: queue.entry.queue_id }));
  const completed = $derived(summary?.completed_units ?? 0);
  const total = $derived(summary?.total_units ?? 0);
  const percentage = $derived(total === 0 ? 0 : (completed / total) * 100);
  const terminal = $derived(summary !== null && isTerminalQueueState(summary.state));
  const claimsPaused = $derived(
    queue.status?.claim_mode === 'paused' &&
      summary !== null &&
      acceptsClaimModeChange(summary.state)
  );

  // a finished queue has no live rate, worker, or estimate to report, so the
  // card only lists the measurements that still mean something
  const metrics = $derived.by(() => {
    const list: Metric[] = [];
    if (!summary) return list;

    if (!terminal) {
      list.push({
        label: 'Workers',
        value: `${formatCount(summary.active_workers)} active`,
        hint: summary.stale_workers > 0 ? `${formatCount(summary.stale_workers)} stale` : undefined
      });
      list.push({
        label: 'Remaining',
        value: formatCount(summary.pending_units + summary.leased_units),
        hint: `${formatCount(summary.leased_units)} leased`
      });
    }
    if (summary.failed_units > 0) {
      list.push({ label: 'Failed units', value: formatCount(summary.failed_units) });
    }
    if (summary.aggregate_rate !== null) {
      list.push({ label: 'Rate', value: formatRate(summary.aggregate_rate) });
    }
    if (summary.eta_seconds !== null) {
      list.push({ label: 'ETA', value: formatDuration(summary.eta_seconds) });
    }

    return list;
  });
</script>

<Card.Root class="flex flex-col">
  <Card.Header>
    <div class="flex flex-wrap items-start justify-between gap-x-3 gap-y-2">
      <div class="min-w-0">
        <Card.Title class="flex min-w-0 items-center gap-1">
          <a
            class="truncate hover:underline focus-visible:underline"
            href={resolve('/queues/[queueId]', { queueId: queue.entry.queue_id })}
          >
            {queue.entry.label ?? shortId(queue.entry.queue_id)}
          </a>
          <!-- an unlabelled queue already shows its ID as the title -->
          {#if !queue.entry.label}
            <CopyIdButton value={queue.entry.queue_id} />
          {/if}
        </Card.Title>
        {#if queue.entry.label}
          <div class="mt-1 flex items-center gap-1">
            <span class="text-muted-foreground font-mono text-xs" title={queue.entry.queue_id}>
              {shortId(queue.entry.queue_id)}
            </span>
            <CopyIdButton value={queue.entry.queue_id} />
          </div>
        {/if}
      </div>
      <div class="flex flex-wrap justify-end gap-2">
        {#if summary}
          <QueueStateBadge state={summary.state} />
        {/if}
        {#if claimsPaused}
          <Badge variant="outline">
            <CirclePause aria-hidden="true" />
            {terminal ? 'Claims paused after requeue' : 'Claims paused'}
          </Badge>
        {/if}
      </div>
    </div>
  </Card.Header>

  <Card.Content class="flex-1">
    {#if queue.triage.reasons.length > 0}
      <ul class="mb-5 grid gap-2">
        {#each queue.triage.reasons as reason (reason)}
          <li class="border-destructive/40 bg-destructive/5 flex gap-2 rounded-lg border p-3">
            <TriangleAlert class="text-destructive mt-0.5 size-4 shrink-0" aria-hidden="true" />
            <div class="min-w-0 text-sm">
              <p class="font-medium">{attentionLabel(reason)}</p>
              <p class="text-muted-foreground mt-0.5">{attentionDetail(reason, queue)}</p>
            </div>
          </li>
        {/each}
      </ul>
    {/if}

    {#if summary}
      <div class="mb-5">
        <div class="mb-2 flex justify-between gap-3 text-sm">
          <span class="font-medium">
            {formatCount(completed)} of {formatCount(total)} units
          </span>
          <span>{Math.round(percentage)}%</span>
        </div>
        <Progress
          value={percentage}
          aria-label="Unit completion"
          aria-valuetext={`${formatCount(completed)} of ${formatCount(total)} units completed`}
        />
      </div>
      {#if metrics.length > 0}
        <dl class="grid grid-cols-2 gap-x-4 gap-y-3 text-sm">
          {#each metrics as metric (metric.label)}
            <div>
              <dt class="text-muted-foreground">{metric.label}</dt>
              <dd class="mt-0.5 font-medium">
                {metric.value}
                {#if metric.hint}<span class="text-muted-foreground font-normal"
                    >· {metric.hint}</span
                  >{/if}
              </dd>
            </div>
          {/each}
        </dl>
      {/if}
      <div class="mt-5">
        <QueueOperations operations={queue.entry.operations} />
      </div>
    {:else if queue.statusError === null}
      <Skeleton class="h-24 rounded-lg" />
    {/if}
  </Card.Content>

  <Card.Footer class="justify-between gap-3 border-t">
    <RelativeTime
      class="text-muted-foreground text-xs"
      prefix="Updated"
      unixSeconds={queue.entry.updated_at_unix_seconds}
    />
    <div class="flex items-center gap-1">
      {#if terminal}
        <RemoveQueueDialog
          queueId={queue.entry.queue_id}
          label={queue.entry.label}
          {removing}
          onRemove={() => onRemove(queue.entry.queue_id)}
        />
      {/if}
      <Button variant="ghost" {href}>Open <ArrowRight aria-hidden="true" /></Button>
    </div>
  </Card.Footer>
</Card.Root>
