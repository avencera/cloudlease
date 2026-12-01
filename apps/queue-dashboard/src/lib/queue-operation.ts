import type { QueueOperation } from '$lib/domain';

export const OPERATION_STALE_AFTER_SECONDS = 120;

export type QueueOperationDisplayState = QueueOperation['state'] | 'stale';

export function queueOperationDisplayState(
  operation: QueueOperation,
  nowUnixSeconds: number
): QueueOperationDisplayState {
  if (operation.state !== 'running') return operation.state;
  if (nowUnixSeconds - operation.updated_at_unix_seconds < OPERATION_STALE_AFTER_SECONDS) {
    return 'running';
  }

  return 'stale';
}

export function operationIdleSeconds(operation: QueueOperation, nowUnixSeconds: number): number {
  return Math.max(0, nowUnixSeconds - operation.updated_at_unix_seconds);
}
