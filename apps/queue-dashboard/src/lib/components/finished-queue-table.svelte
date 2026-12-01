<script lang="ts">
  import { resolve } from '$app/paths';
  import { formatCount, shortId } from '$lib/format';
  import type { TriagedQueue } from '$lib/queue-triage';
  import * as Table from '$lib/components/ui/table';
  import CopyIdButton from '$lib/components/copy-id-button.svelte';
  import QueueStateBadge from '$lib/components/queue-state-badge.svelte';
  import RelativeTime from '$lib/components/relative-time.svelte';
  import RemoveQueueDialog from '$lib/components/remove-queue-dialog.svelte';

  let {
    queues,
    removingQueueIds = [],
    onRemove
  }: {
    queues: TriagedQueue[];
    removingQueueIds?: string[];
    onRemove: (queueId: string) => void;
  } = $props();
</script>

<div class="overflow-x-auto">
  <Table.Root>
    <Table.Caption class="sr-only">Finished queues</Table.Caption>
    <Table.Header>
      <Table.Row>
        <Table.Head class="w-full">Queue</Table.Head>
        <Table.Head>State</Table.Head>
        <Table.Head class="hidden sm:table-cell">Units</Table.Head>
        <Table.Head class="hidden md:table-cell">Updated</Table.Head>
        <Table.Head class="text-right">Actions</Table.Head>
      </Table.Row>
    </Table.Header>
    <Table.Body>
      {#each queues as queue (queue.entry.queue_id)}
        {@const summary = queue.status?.summary}
        <Table.Row>
          <Table.Cell class="max-w-0">
            <div class="flex items-center gap-1">
              <a
                class="truncate font-medium hover:underline focus-visible:underline"
                href={resolve('/queues/[queueId]', { queueId: queue.entry.queue_id })}
              >
                {queue.entry.label ?? shortId(queue.entry.queue_id)}
              </a>
              <CopyIdButton value={queue.entry.queue_id} />
            </div>
            {#if queue.entry.label}
              <span class="text-muted-foreground font-mono text-xs" title={queue.entry.queue_id}>
                {shortId(queue.entry.queue_id)}
              </span>
            {/if}
          </Table.Cell>
          <Table.Cell>
            {#if summary}<QueueStateBadge state={summary.state} />{/if}
          </Table.Cell>
          <Table.Cell class="hidden whitespace-nowrap sm:table-cell">
            {#if summary}
              {formatCount(summary.completed_units)} / {formatCount(summary.total_units)}
              {#if summary.failed_units > 0}
                <span class="text-destructive">· {formatCount(summary.failed_units)} failed</span>
              {/if}
            {/if}
          </Table.Cell>
          <Table.Cell class="hidden whitespace-nowrap md:table-cell">
            <RelativeTime unixSeconds={queue.entry.updated_at_unix_seconds} />
          </Table.Cell>
          <Table.Cell class="text-right">
            <div class="flex justify-end">
              <RemoveQueueDialog
                queueId={queue.entry.queue_id}
                label={queue.entry.label}
                removing={removingQueueIds.includes(queue.entry.queue_id)}
                onRemove={() => onRemove(queue.entry.queue_id)}
              />
            </div>
          </Table.Cell>
        </Table.Row>
      {/each}
    </Table.Body>
  </Table.Root>
</div>
