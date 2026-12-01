import { describe, expect, it } from 'vitest';
import type { WorkerLogLine, WorkerSummary, WorkerTelemetry } from './domain';
import {
  failureLabel,
  gpuMemoryLabel,
  gpuSummary,
  mergeLogLines,
  progressFraction,
  shouldStickToBottom,
  telemetryIsFresh
} from './worker-view';

const NOW = 1_700_000_000;

function telemetry(overrides: Partial<WorkerTelemetry> = {}): WorkerTelemetry {
  return {
    gpu_name: 'NVIDIA GeForce RTX 4090',
    gpu_utilization_percent: 97,
    gpu_temperature_celsius: 69,
    gpu_memory_used_mib: 21_800,
    gpu_memory_total_mib: 24_564,
    provider_instance_id: '12345',
    observed_at_unix_seconds: NOW,
    ...overrides
  };
}

function worker(overrides: Partial<WorkerSummary> = {}): WorkerSummary {
  return {
    worker_id: 'gpu-1',
    state: 'active',
    last_seen_unix_seconds: NOW,
    active_unit_id: null,
    active_lease_id: null,
    progress: null,
    telemetry: null,
    failed_attempts: 0,
    retryable_failed_attempts: 0,
    expired_attempts: 0,
    ...overrides
  };
}

function line(sequence: number): WorkerLogLine {
  return {
    sequence,
    stream: 'stdout',
    observed_at_unix_seconds: NOW,
    text: `line ${sequence}`
  };
}

describe('telemetry freshness', () => {
  it('treats a recent sample as fresh and an old one as stale', () => {
    expect(telemetryIsFresh(telemetry(), NOW)).toBe(true);
    expect(telemetryIsFresh(telemetry({ observed_at_unix_seconds: NOW - 120 }), NOW)).toBe(false);
  });

  it('hides the GPU summary once the sample is stale', () => {
    expect(gpuSummary(telemetry(), NOW)).toBe('97% · 69°C');
    expect(gpuSummary(telemetry({ observed_at_unix_seconds: NOW - 120 }), NOW)).toBeNull();
    expect(gpuSummary(null, NOW)).toBeNull();
  });
});

describe('gpu memory label', () => {
  it('formats used over total and tolerates a missing total', () => {
    expect(gpuMemoryLabel(telemetry())).toBe('21.3 GiB / 24 GiB');
    expect(gpuMemoryLabel(telemetry({ gpu_memory_total_mib: null }))).toBe('21.3 GiB');
    expect(gpuMemoryLabel(telemetry({ gpu_memory_used_mib: null }))).toBeNull();
  });
});

describe('failure label', () => {
  it('summarizes only non-zero counts and hides an all-zero worker', () => {
    expect(failureLabel(worker())).toBeNull();
    expect(failureLabel(worker({ failed_attempts: 2, expired_attempts: 1 }))).toBe(
      '2 failed · 1 lost'
    );
  });
});

describe('progress fraction', () => {
  it('clamps to a total and returns null without one', () => {
    expect(progressFraction({ completed_units: 5, total_units: 10, rate: null })).toBe(0.5);
    expect(progressFraction({ completed_units: 5, total_units: null, rate: null })).toBeNull();
    expect(progressFraction(null)).toBeNull();
  });
});

describe('log viewport', () => {
  it('sticks only when near the bottom', () => {
    expect(shouldStickToBottom({ scrollTop: 480, scrollHeight: 500, clientHeight: 20 })).toBe(true);
    expect(shouldStickToBottom({ scrollTop: 100, scrollHeight: 500, clientHeight: 20 })).toBe(
      false
    );
  });
});

describe('merge log lines', () => {
  it('appends only newer sequences and bounds the buffer', () => {
    const merged = mergeLogLines([line(1), line(2)], [line(2), line(3)], 10);
    expect(merged.map((entry) => entry.sequence)).toEqual([1, 2, 3]);

    const bounded = mergeLogLines([line(1), line(2), line(3)], [line(4)], 3);
    expect(bounded.map((entry) => entry.sequence)).toEqual([2, 3, 4]);
  });
});
