<script lang="ts">
  import Check from '@lucide/svelte/icons/check';
  import Copy from '@lucide/svelte/icons/copy';
  import { Button } from '$lib/components/ui/button';

  let { value, label = 'queue ID' }: { value: string; label?: string } = $props();

  let outcome = $state<'idle' | 'copied' | 'failed'>('idle');
  let resetTimer: number | undefined;

  async function copy(): Promise<void> {
    try {
      await navigator.clipboard.writeText(value);
      outcome = 'copied';
    } catch {
      outcome = 'failed';
    }
    if (resetTimer !== undefined) window.clearTimeout(resetTimer);
    resetTimer = window.setTimeout(() => (outcome = 'idle'), 2_000);
  }
</script>

<Button
  size="icon-xs"
  variant="ghost"
  aria-label={outcome === 'copied' ? `Copied ${label}` : `Copy ${label}`}
  onclick={() => void copy()}
>
  {#if outcome === 'copied'}
    <Check aria-hidden="true" />
  {:else}
    <Copy aria-hidden="true" />
  {/if}
</Button>
<span aria-live="polite" class="sr-only">
  {#if outcome === 'copied'}Copied the {label}.{:else if outcome === 'failed'}The {label} could not be
    copied.{/if}
</span>
