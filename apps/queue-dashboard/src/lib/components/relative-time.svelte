<script lang="ts">
  import { onMount } from 'svelte';
  import { nowUnixSeconds, startClock } from '$lib/clock.svelte';
  import { formatRelativeTime, formatTime, formatTimestamp } from '$lib/format';

  let {
    unixSeconds,
    prefix,
    class: className
  }: { unixSeconds: number; prefix?: string; class?: string } = $props();

  onMount(startClock);
</script>

<time class={className} datetime={formatTimestamp(unixSeconds)} title={formatTime(unixSeconds)}>
  {prefix ? `${prefix} ` : ''}{formatRelativeTime(unixSeconds, nowUnixSeconds())}
</time>
