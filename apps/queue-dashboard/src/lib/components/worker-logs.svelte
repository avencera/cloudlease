<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { ApiFailure, apiRequest } from '$lib/api';
  import { workerLogPageSchema, type WorkerLogLine } from '$lib/domain';
  import { formatClockTime } from '$lib/format';
  import { mergeLogLines, shouldStickToBottom } from '$lib/worker-view';

  let { queueId, workerId }: { queueId: string; workerId: string } = $props();

  const MAX_LINES = 500;
  const POLL_MS = 2_000;

  let lines = $state<WorkerLogLine[]>([]);
  let cursor = $state(0);
  let loading = $state(true);
  let error = $state<string | null>(null);
  let viewport = $state<HTMLDivElement | null>(null);
  let stick = true;

  const streamLabel: Record<WorkerLogLine['stream'], string> = {
    stdout: 'out',
    stderr: 'err',
    system: 'sys'
  };

  async function poll() {
    if (document.visibilityState !== 'visible') return;
    try {
      const path = `/api/queues/${queueId}/workers/${encodeURIComponent(workerId)}/logs?after_sequence=${cursor}&limit=256`;
      const page = await apiRequest(path, workerLogPageSchema);
      error = null;
      if (page.lines.length > 0) {
        if (viewport) stick = shouldStickToBottom(viewport);
        lines = mergeLogLines(lines, page.lines, MAX_LINES);
        cursor = page.lines[page.lines.length - 1].sequence;
        if (stick) {
          await tick();
          if (viewport) viewport.scrollTop = viewport.scrollHeight;
        }
      }
    } catch (caught) {
      error = caught instanceof ApiFailure ? caught.detail.message : 'Logs are not available.';
    } finally {
      loading = false;
    }
  }

  onMount(() => {
    void poll();
    const timer = window.setInterval(() => void poll(), POLL_MS);
    return () => window.clearInterval(timer);
  });
</script>

<div class="bg-console-inset border-border/70 rounded-md border">
  <div
    class="text-muted-foreground border-border/70 flex items-center justify-between border-b px-3 py-1.5 font-mono text-[0.7rem] tracking-wide uppercase"
  >
    <span>Live log · {workerId}</span>
    {#if error}
      <span class="text-destructive">{error}</span>
    {:else}
      <span>{lines.length} lines</span>
    {/if}
  </div>
  <div
    bind:this={viewport}
    class="max-h-80 overflow-y-auto px-3 py-2 font-mono text-xs leading-relaxed"
  >
    {#if loading && lines.length === 0}
      <p class="text-muted-foreground py-6 text-center">Waiting for log lines…</p>
    {:else if lines.length === 0}
      <p class="text-muted-foreground py-6 text-center">This worker has not reported logs.</p>
    {:else}
      {#each lines as entry (entry.sequence)}
        <div class="flex gap-2 whitespace-pre-wrap">
          <span class="text-muted-foreground shrink-0 tabular-nums">
            {formatClockTime(entry.observed_at_unix_seconds)}
          </span>
          <span
            class="shrink-0 uppercase"
            class:text-primary={entry.stream === 'stdout'}
            class:text-destructive={entry.stream === 'stderr'}
            class:text-muted-foreground={entry.stream === 'system'}
          >
            {streamLabel[entry.stream]}
          </span>
          <span class="min-w-0 break-words">{entry.text}</span>
        </div>
      {/each}
    {/if}
  </div>
</div>
