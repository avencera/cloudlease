<script lang="ts">
  import type { Component } from 'svelte';
  import Ban from '@lucide/svelte/icons/ban';
  import CircleCheck from '@lucide/svelte/icons/circle-check';
  import CirclePlay from '@lucide/svelte/icons/circle-play';
  import CircleSlash from '@lucide/svelte/icons/circle-slash';
  import CircleX from '@lucide/svelte/icons/circle-x';
  import ClockAlert from '@lucide/svelte/icons/clock-alert';
  import type { QueueState } from '$lib/domain';
  import { titleCase } from '$lib/format';
  import { Badge, type BadgeVariant } from '$lib/components/ui/badge';

  // every state carries its own shape, so state never depends on colour alone
  const PRESENTATION: Record<QueueState, { icon: Component; variant: BadgeVariant }> = {
    active: { icon: CirclePlay, variant: 'default' },
    cancelling: { icon: CircleSlash, variant: 'outline' },
    completed: { icon: CircleCheck, variant: 'secondary' },
    failed: { icon: CircleX, variant: 'destructive' },
    cancelled: { icon: Ban, variant: 'outline' },
    deadline_exceeded: { icon: ClockAlert, variant: 'destructive' }
  };

  let { state, class: className }: { state: QueueState; class?: string } = $props();

  const presentation = $derived(PRESENTATION[state]);
  const Icon = $derived(presentation.icon);
</script>

<Badge variant={presentation.variant} class={className}>
  <Icon aria-hidden="true" />
  {titleCase(state)}
</Badge>
