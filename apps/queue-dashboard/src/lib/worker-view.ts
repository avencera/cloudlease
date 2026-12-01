import type { WorkerLogLine, WorkerSummary, WorkerTelemetry } from './domain';
import { formatMib, formatPercent, formatTemperature } from './format';

/// Telemetry older than this reads as stale in the worker row
export const TELEMETRY_STALE_SECONDS = 30;

/// A telemetry sample counts as fresh when it is recent and not in the future
export function telemetryIsFresh(
  telemetry: WorkerTelemetry,
  nowUnixSeconds: number,
  thresholdSeconds: number = TELEMETRY_STALE_SECONDS
): boolean {
  const age = nowUnixSeconds - telemetry.observed_at_unix_seconds;
  return age >= 0 && age <= thresholdSeconds;
}

/// Short GPU utilization and temperature cell, or null when no fresh reading
export function gpuSummary(
  telemetry: WorkerTelemetry | null,
  nowUnixSeconds: number
): string | null {
  if (!telemetry || !telemetryIsFresh(telemetry, nowUnixSeconds)) return null;
  const parts: string[] = [];
  if (telemetry.gpu_utilization_percent !== null) {
    parts.push(formatPercent(telemetry.gpu_utilization_percent));
  }
  if (telemetry.gpu_temperature_celsius !== null) {
    parts.push(formatTemperature(telemetry.gpu_temperature_celsius));
  }
  return parts.length > 0 ? parts.join(' · ') : null;
}

/// Used and total GPU memory, or null when the reading is absent
export function gpuMemoryLabel(telemetry: WorkerTelemetry | null): string | null {
  if (!telemetry || telemetry.gpu_memory_used_mib === null) return null;
  const used = formatMib(telemetry.gpu_memory_used_mib);
  if (telemetry.gpu_memory_total_mib === null) return used;
  return `${used} / ${formatMib(telemetry.gpu_memory_total_mib)}`;
}

/// Compact "N failed · M lost" cell, or null when a worker has no failures
export function failureLabel(worker: WorkerSummary): string | null {
  const parts: string[] = [];
  if (worker.failed_attempts > 0) parts.push(`${worker.failed_attempts} failed`);
  if (worker.retryable_failed_attempts > 0) {
    parts.push(`${worker.retryable_failed_attempts} retried`);
  }
  if (worker.expired_attempts > 0) parts.push(`${worker.expired_attempts} lost`);
  return parts.length > 0 ? parts.join(' · ') : null;
}

/// Fraction 0..1 of a worker's active unit, or null without a declared total
export function progressFraction(progress: WorkerSummary['progress']): number | null {
  if (!progress || progress.total_units === null || progress.total_units === 0) return null;
  return Math.min(1, Math.max(0, progress.completed_units / progress.total_units));
}

/// A viewport is pinned to the bottom when within this many pixels of the end
const STICK_THRESHOLD_PX = 24;

/// Whether a log viewport should auto-scroll after new lines arrive
export function shouldStickToBottom(view: {
  scrollTop: number;
  scrollHeight: number;
  clientHeight: number;
}): boolean {
  return view.scrollHeight - view.scrollTop - view.clientHeight <= STICK_THRESHOLD_PX;
}

/// Appends incoming log lines after `afterSequence`, dedupes, keeps the last `max`
export function mergeLogLines(
  existing: WorkerLogLine[],
  incoming: WorkerLogLine[],
  max: number
): WorkerLogLine[] {
  if (incoming.length === 0) return existing;
  const highest = existing.length > 0 ? existing[existing.length - 1].sequence : 0;
  const fresh = incoming.filter((line) => line.sequence > highest);
  if (fresh.length === 0) return existing;
  const merged = existing.concat(fresh);
  return merged.length > max ? merged.slice(merged.length - max) : merged;
}
