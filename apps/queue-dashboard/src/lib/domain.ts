import { z } from 'zod';

const uuidV7 = z
  .string()
  .regex(/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
const leaseId = z.string().regex(/^[0-9a-f]{32}$/);
const digest = z.string().regex(/^[0-9a-f]{64}$/);
const count = z.number().int().nonnegative().safe();
const unixSeconds = z.number().int().safe();
export const maximumActiveLeasesSchema = z.number().int().min(1).max(100_000);

export const queueStateSchema = z.enum([
  'active',
  'cancelling',
  'completed',
  'failed',
  'cancelled',
  'deadline_exceeded'
]);
export const unitStateSchema = z.enum(['pending', 'leased', 'completed', 'failed', 'cancelled']);
export const workerStateSchema = z.enum(['active', 'stale']);
export const claimModeSchema = z.enum(['open', 'paused']);
export const failureCategorySchema = z.enum([
  'worker_unavailable',
  'handler_failed',
  'deadline_exceeded',
  'invalid_payload',
  'invalid_result',
  'application_rejected'
]);

export const progressSchema = z
  .object({
    completed_units: count,
    total_units: count.positive().nullable(),
    rate: z.number().finite().nonnegative().nullable()
  })
  .strict();

export const queueSummarySchema = z
  .object({
    queue_id: uuidV7,
    state: queueStateSchema,
    total_units: count,
    pending_units: count,
    leased_units: count,
    completed_units: count,
    failed_units: count,
    cancelled_units: count,
    reschedule_count: count,
    attempt_count: count,
    active_workers: count,
    stale_workers: count,
    aggregate_rate: z.number().finite().nonnegative().nullable(),
    eta_seconds: count.nullable()
  })
  .strict();

export const workerLogStreamSchema = z.enum(['stdout', 'stderr', 'system']);

export const workerTelemetrySchema = z
  .object({
    gpu_name: z.string().min(1).max(128).nullable(),
    gpu_utilization_percent: z.number().int().min(0).max(100).nullable(),
    gpu_temperature_celsius: z.number().int().min(-50).max(150).nullable(),
    gpu_memory_used_mib: count.nullable(),
    gpu_memory_total_mib: count.nullable(),
    provider_instance_id: z.string().min(1).max(64).nullable(),
    observed_at_unix_seconds: unixSeconds
  })
  .strict();

// telemetry and the per-worker counts are tolerated as absent so this schema
// parses an older control plane that has not deployed the observability fields
export const workerSummarySchema = z
  .object({
    worker_id: z.string().min(1).max(128),
    state: workerStateSchema,
    last_seen_unix_seconds: unixSeconds,
    active_unit_id: z.string().min(1).max(128).nullable(),
    active_lease_id: leaseId.nullable(),
    progress: progressSchema.nullable(),
    telemetry: workerTelemetrySchema.nullable().optional().default(null),
    failed_attempts: count.optional().default(0),
    retryable_failed_attempts: count.optional().default(0),
    expired_attempts: count.optional().default(0)
  })
  .strict();

export const workerLogLineSchema = z
  .object({
    sequence: count,
    stream: workerLogStreamSchema,
    observed_at_unix_seconds: unixSeconds,
    text: z.string().min(1).max(1024)
  })
  .strict();

export const workerLogPageSchema = z
  .object({
    queue_id: uuidV7,
    worker_id: z.string().min(1).max(128),
    lines: z.array(workerLogLineSchema),
    next_after_sequence: count.nullable()
  })
  .strict();

export const providerInstanceStateSchema = z
  .object({
    instance_id: z.string().min(1).max(64),
    state: z.string().min(1).max(64).nullable(),
    gpu_name: z.string().min(1).max(128).nullable()
  })
  .strict();

export const upstreamOperatorStatusSchema = z
  .object({
    summary: queueSummarySchema,
    workers: z.array(workerSummarySchema)
  })
  .strict();

export const queueControlsSchema = z
  .object({
    queue_id: uuidV7,
    max_active_leases: maximumActiveLeasesSchema
  })
  .strict();

export const queueClaimControlSchema = z
  .object({
    queue_id: uuidV7,
    claim_mode: claimModeSchema
  })
  .strict();

export const requeueClosedReasonSchema = z.enum([
  'cancelled',
  'deadline_passed',
  'managed_pool_drained'
]);

// the queue-level answer a requeue would get; an open queue can still refuse a unit that
// is not failed
export const requeueEligibilitySchema = z.discriminatedUnion('state', [
  z.object({ state: z.literal('open') }).strict(),
  z.object({ state: z.literal('closed'), reason: requeueClosedReasonSchema }).strict()
]);

export const queueRequeueEligibilitySchema = z
  .object({ queue_id: uuidV7, requeue: requeueEligibilitySchema })
  .strict();

export const operatorStatusSchema = upstreamOperatorStatusSchema
  .extend({
    max_active_leases: maximumActiveLeasesSchema,
    claim_mode: claimModeSchema,
    requeue: requeueEligibilitySchema
  })
  .strict();

export const queueOperationSchema = z
  .discriminatedUnion('state', [
    z
      .object({
        state: z.literal('running'),
        completed_items: count,
        total_items: count.positive(),
        updated_at_unix_seconds: unixSeconds
      })
      .strict(),
    z
      .object({
        state: z.literal('completed'),
        total_items: count.positive(),
        updated_at_unix_seconds: unixSeconds
      })
      .strict(),
    z
      .object({
        state: z.literal('failed'),
        completed_items: count,
        total_items: count.positive(),
        message: z.string().min(1).max(256),
        updated_at_unix_seconds: unixSeconds
      })
      .strict()
  ])
  .superRefine((operation, context) => {
    if (operation.state !== 'completed' && operation.completed_items > operation.total_items) {
      context.addIssue({ code: 'custom', message: 'Completed items cannot exceed total items.' });
    }
  });

export const queueOperationUpdateSchema = z
  .discriminatedUnion('state', [
    z
      .object({
        state: z.literal('running'),
        completed_items: count,
        total_items: count.positive()
      })
      .strict(),
    z.object({ state: z.literal('completed'), total_items: count.positive() }).strict(),
    z
      .object({
        state: z.literal('failed'),
        completed_items: count,
        total_items: count.positive(),
        message: z.string().min(1).max(256)
      })
      .strict()
  ])
  .superRefine((operation, context) => {
    if (operation.state !== 'completed' && operation.completed_items > operation.total_items) {
      context.addIssue({ code: 'custom', message: 'Completed items cannot exceed total items.' });
    }
  });

export const catalogOperationsSchema = z
  .object({
    result_export: queueOperationSchema.nullable(),
    provider_cleanup: queueOperationSchema.nullable()
  })
  .strict();

export const catalogEntrySchema = z
  .object({
    queue_id: uuidV7,
    label: z.string().min(1).max(80).nullable(),
    registered_at_unix_seconds: unixSeconds,
    updated_at_unix_seconds: unixSeconds,
    operations: catalogOperationsSchema
  })
  .strict();

export const catalogPageSchema = z
  .object({
    queues: z.array(catalogEntrySchema),
    next_before_queue_id: uuidV7.nullable()
  })
  .strict();

export const queueOverviewStatusSchema = z
  .object({
    summary: queueSummarySchema,
    max_active_leases: maximumActiveLeasesSchema,
    claim_mode: claimModeSchema
  })
  .strict();

const queueOverviewStatusErrorSchema = z
  .string()
  .min(1)
  .refine((value) => new TextEncoder().encode(value).byteLength <= 1_024)
  .refine((value) => !/\p{Cc}/u.test(value));

export const queueOverviewSchema = z.union([
  z
    .object({
      entry: catalogEntrySchema,
      status: queueOverviewStatusSchema,
      status_error: z.null()
    })
    .strict(),
  z
    .object({
      entry: catalogEntrySchema,
      status: z.null(),
      status_error: queueOverviewStatusErrorSchema
    })
    .strict()
]);

export const queueOverviewPageSchema = z
  .object({
    queues: z.array(queueOverviewSchema),
    next_before_queue_id: uuidV7.nullable()
  })
  .strict();

export const catalogRemovalSchema = z
  .object({
    queue_id: uuidV7,
    removed: z.boolean()
  })
  .strict();

const failureSchema = z
  .object({ category: failureCategorySchema, reason: z.string().min(1).max(1024) })
  .strict();

const unitStatusSchema = z.discriminatedUnion('state', [
  z.object({ state: z.literal('pending'), last_failure: failureSchema.nullable() }).strict(),
  z
    .object({
      state: z.literal('leased'),
      worker_id: z.string().min(1).max(128),
      lease_id: leaseId,
      progress: progressSchema
    })
    .strict(),
  z.object({ state: z.literal('completed'), result_digest: digest }).strict(),
  z.object({ state: z.literal('failed'), failure: failureSchema }).strict(),
  z.object({ state: z.literal('cancelled'), last_failure: failureSchema.nullable() }).strict()
]);

export const unitSummarySchema = z
  .object({
    unit_id: z.string().min(1).max(128),
    ordinal: count,
    attempt_count: count,
    updated_at_unix_seconds: unixSeconds,
    status: unitStatusSchema
  })
  .strict();

export const unitSummaryPageSchema = z
  .object({
    queue_id: uuidV7,
    units: z.array(unitSummarySchema),
    next_after_ordinal: count.nullable()
  })
  .strict();

export const unitEventSchema = z
  .object({
    sequence: count,
    lease_id: leaseId.nullable(),
    kind: z.string().min(1),
    observed_at_unix_seconds: unixSeconds,
    detail: z.string().nullable()
  })
  .strict();

export const unitInspectionSchema = z
  .object({
    queue_id: uuidV7,
    unit_id: z.string().min(1).max(128),
    state: unitStateSchema,
    attempt_count: count,
    result_digest: digest.nullable(),
    result: z.unknown().nullable(),
    failure_category: failureCategorySchema.nullable(),
    failure_reason: z.string().nullable(),
    events: z.array(unitEventSchema),
    next_event_sequence: count
  })
  .strict();

export const mutationReceiptSchema = z.object({ mutation_id: uuidV7 }).strict();
export const requeueOutcomeSchema = z
  .object({ mutation_id: uuidV7, requeued_units: count })
  .strict();
export const maxActiveLeasesSetOutcomeSchema = z
  .object({ mutation_id: uuidV7, max_active_leases: maximumActiveLeasesSchema })
  .strict();
export const claimModeSetOutcomeSchema = z
  .object({ mutation_id: uuidV7, claim_mode: claimModeSchema })
  .strict();

/**
 * What a failed request says about the change it carried
 *
 * - `settled`: the queue answered, or the request was a read, so a retry changes nothing
 * - `not_sent`: this attempt never reached the queue; an earlier attempt of the same
 *   mutation may still have landed
 * - `unknown`: the request may have reached the queue and its answer was lost
 */
export const mutationOutcomeSchema = z.enum(['settled', 'not_sent', 'unknown']);

export const dashboardErrorSchema = z
  .object({
    error: z.string(),
    message: z.string(),
    retryable: z.boolean().default(false),
    outcome: mutationOutcomeSchema.default('settled')
  })
  .strict();

export type QueueState = z.infer<typeof queueStateSchema>;
export type UnitState = z.infer<typeof unitStateSchema>;
export type QueueSummary = z.infer<typeof queueSummarySchema>;
export type WorkerSummary = z.infer<typeof workerSummarySchema>;
export type WorkerTelemetry = z.infer<typeof workerTelemetrySchema>;
export type WorkerLogStream = z.infer<typeof workerLogStreamSchema>;
export type WorkerLogLine = z.infer<typeof workerLogLineSchema>;
export type WorkerLogPage = z.infer<typeof workerLogPageSchema>;
export type ProviderInstanceState = z.infer<typeof providerInstanceStateSchema>;
export type ClaimMode = z.infer<typeof claimModeSchema>;
export type OperatorStatus = z.infer<typeof operatorStatusSchema>;
export type QueueControls = z.infer<typeof queueControlsSchema>;
export type QueueClaimControl = z.infer<typeof queueClaimControlSchema>;
export type QueueOperation = z.infer<typeof queueOperationSchema>;
export type CatalogOperations = z.infer<typeof catalogOperationsSchema>;
export type CatalogEntry = z.infer<typeof catalogEntrySchema>;
export type CatalogPage = z.infer<typeof catalogPageSchema>;
export type QueueOverviewStatus = z.infer<typeof queueOverviewStatusSchema>;
export type QueueOverview = z.infer<typeof queueOverviewSchema>;
export type QueueOverviewPage = z.infer<typeof queueOverviewPageSchema>;
export type UnitSummary = z.infer<typeof unitSummarySchema>;
export type UnitSummaryPage = z.infer<typeof unitSummaryPageSchema>;
export type UnitInspection = z.infer<typeof unitInspectionSchema>;
export type DashboardError = z.infer<typeof dashboardErrorSchema>;
export type MutationOutcome = z.infer<typeof mutationOutcomeSchema>;
export type RequeueEligibility = z.infer<typeof requeueEligibilitySchema>;
export type RequeueClosedReason = z.infer<typeof requeueClosedReasonSchema>;

export function unitState(unit: UnitSummary): UnitState {
  return unit.status.state;
}
