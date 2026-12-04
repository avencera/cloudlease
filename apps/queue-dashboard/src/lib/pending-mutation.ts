import {
  claimModeSchema,
  maximumActiveLeasesSchema,
  type ClaimMode,
  type MutationOutcome
} from '$lib/domain';
import { z } from 'zod';

const mutationIdSchema = z.uuid();

export const pendingMutationSchema = z.discriminatedUnion('action', [
  z.object({ action: z.literal('cancel'), mutation_id: mutationIdSchema }).strict(),
  z
    .object({
      action: z.literal('requeue'),
      mutation_id: mutationIdSchema,
      unit_ids: z.array(z.string().min(1).max(128)).min(1).max(10_000)
    })
    .strict(),
  z
    .object({
      action: z.literal('set_max_active_leases'),
      mutation_id: mutationIdSchema,
      max_active_leases: maximumActiveLeasesSchema
    })
    .strict(),
  z
    .object({
      action: z.literal('set_claim_mode'),
      mutation_id: mutationIdSchema,
      claim_mode: claimModeSchema
    })
    .strict()
]);

export type PendingMutation = z.infer<typeof pendingMutationSchema>;
export type MutationIntent =
  | { action: 'cancel' }
  | { action: 'requeue'; unit_ids: string[] }
  | { action: 'set_max_active_leases'; max_active_leases: number }
  | { action: 'set_claim_mode'; claim_mode: ClaimMode };

export function parsePendingMutation(value: string | null): PendingMutation | null {
  if (value === null) return null;

  try {
    const parsed: unknown = JSON.parse(value);
    return pendingMutationSchema.parse(parsed);
  } catch {
    return null;
  }
}

export function createPendingMutation(intent: MutationIntent, mutationId: string): PendingMutation {
  return pendingMutationSchema.parse({ ...intent, mutation_id: mutationId });
}

export function matchesMutationIntent(pending: PendingMutation, intent: MutationIntent): boolean {
  if (pending.action !== intent.action) return false;

  if (pending.action === 'cancel' && intent.action === 'cancel') return true;
  if (pending.action === 'requeue' && intent.action === 'requeue') {
    return JSON.stringify(pending.unit_ids) === JSON.stringify(intent.unit_ids);
  }
  if (pending.action === 'set_max_active_leases' && intent.action === 'set_max_active_leases') {
    return pending.max_active_leases === intent.max_active_leases;
  }
  if (pending.action === 'set_claim_mode' && intent.action === 'set_claim_mode') {
    return pending.claim_mode === intent.claim_mode;
  }

  return false;
}

export function pendingMutationPath(pending: PendingMutation, queueId: string): string {
  switch (pending.action) {
    case 'cancel':
      return `/api/queues/${queueId}/cancel`;
    case 'requeue':
      return `/api/queues/${queueId}/requeue`;
    case 'set_max_active_leases':
      return `/api/queues/${queueId}/max-active-leases`;
    case 'set_claim_mode':
      return `/api/queues/${queueId}/claim-mode`;
  }
}

export function pendingMutationBody(pending: PendingMutation): Record<string, unknown> {
  switch (pending.action) {
    case 'cancel':
      return { mutation_id: pending.mutation_id };
    case 'requeue':
      return { mutation_id: pending.mutation_id, unit_ids: pending.unit_ids };
    case 'set_max_active_leases':
      return {
        mutation_id: pending.mutation_id,
        max_active_leases: pending.max_active_leases
      };
    case 'set_claim_mode':
      return { mutation_id: pending.mutation_id, claim_mode: pending.claim_mode };
  }
}

/**
 * Whether an earlier attempt of a mutation may already have reached the queue
 *
 * - `first`: the page just created the mutation id, so nothing was sent under it yet
 * - `retry`: the id was stored before, so an earlier send may have landed
 */
export type MutationAttempt = 'first' | 'retry';

/** What the page knows about a mutation after one of its attempts failed */
export type FailedMutationState = 'settled' | 'unknown';

/**
 * Decides whether a failed attempt settles its mutation
 *
 * An attempt that sent nothing leaves the mutation exactly as the earlier attempts left it:
 * settled when there were none, still unknown after a retry.
 */
export function failedMutationState(
  attempt: MutationAttempt,
  outcome: MutationOutcome
): FailedMutationState {
  switch (outcome) {
    case 'settled':
      return 'settled';
    case 'unknown':
      return 'unknown';
    case 'not_sent':
      return attempt === 'first' ? 'settled' : 'unknown';
  }
}
