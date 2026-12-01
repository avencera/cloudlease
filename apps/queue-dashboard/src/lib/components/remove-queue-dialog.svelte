<script lang="ts">
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import { shortId } from '$lib/format';
  import * as AlertDialog from '$lib/components/ui/alert-dialog';
  import { Button } from '$lib/components/ui/button';

  let {
    queueId,
    label,
    removing = false,
    onRemove
  }: {
    queueId: string;
    label: string | null;
    removing?: boolean;
    onRemove: () => void;
  } = $props();

  const name = $derived(label ?? shortId(queueId));
</script>

<AlertDialog.Root>
  <AlertDialog.Trigger>
    {#snippet child({ props })}
      <Button
        {...props}
        size="icon-sm"
        variant="ghost"
        class="text-destructive"
        disabled={removing}
        aria-label={`Remove ${name} from this console`}
      >
        <Trash2 aria-hidden="true" />
      </Button>
    {/snippet}
  </AlertDialog.Trigger>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>Remove {name} from this console?</AlertDialog.Title>
      <AlertDialog.Description>
        This removes the registration only. The queue results stay in queue service storage, and you
        can add the queue again by ID.
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>Keep queue</AlertDialog.Cancel>
      <AlertDialog.Action onclick={onRemove}>Remove registration</AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
