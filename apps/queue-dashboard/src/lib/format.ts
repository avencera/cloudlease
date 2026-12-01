export function shortId(value: string): string {
  return `${value.slice(0, 8)}…${value.slice(-6)}`;
}

export function formatCount(value: number): string {
  return new Intl.NumberFormat().format(value);
}

export function formatRate(value: number | null): string {
  return value === null
    ? 'No rate'
    : `${value.toLocaleString(undefined, { maximumFractionDigits: 2 })}/s`;
}

export function formatDuration(seconds: number | null): string {
  if (seconds === null) return 'No estimate';
  if (seconds < 60) return `${seconds}s`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  return `${hours}h ${minutes}m`;
}

export function formatTime(seconds: number): string {
  return new Intl.DateTimeFormat(undefined, {
    dateStyle: 'medium',
    timeStyle: 'medium'
  }).format(new Date(seconds * 1000));
}

export function formatTimestamp(seconds: number): string {
  return new Date(seconds * 1000).toISOString();
}

export function formatClockTime(seconds: number): string {
  return new Intl.DateTimeFormat(undefined, { timeStyle: 'medium' }).format(
    new Date(seconds * 1000)
  );
}

// steps are ordered by size so the first match owns the unit that reads best
const RELATIVE_STEPS: Array<{ limit: number; divisor: number; unit: Intl.RelativeTimeFormatUnit }> =
  [
    { limit: 3_600, divisor: 60, unit: 'minute' },
    { limit: 86_400, divisor: 3_600, unit: 'hour' },
    { limit: 2_592_000, divisor: 86_400, unit: 'day' },
    { limit: 31_536_000, divisor: 2_592_000, unit: 'month' },
    { limit: Number.POSITIVE_INFINITY, divisor: 31_536_000, unit: 'year' }
  ];

export function formatRelativeTime(seconds: number, nowUnixSeconds: number): string {
  const elapsed = nowUnixSeconds - seconds;
  if (Math.abs(elapsed) < 45) return 'just now';

  const step = RELATIVE_STEPS.find((candidate) => Math.abs(elapsed) < candidate.limit);
  if (!step) return 'just now';

  return new Intl.RelativeTimeFormat(undefined, { numeric: 'auto' }).format(
    -Math.round(elapsed / step.divisor),
    step.unit
  );
}

export function titleCase(value: string): string {
  return value.replaceAll('_', ' ').replace(/\b\w/g, (letter) => letter.toUpperCase());
}

export function formatPercent(value: number | null): string {
  return value === null ? '—' : `${Math.round(value)}%`;
}

export function formatTemperature(celsius: number | null): string {
  return celsius === null ? '—' : `${Math.round(celsius)}°C`;
}

export function formatMib(mib: number | null): string {
  if (mib === null) return '—';
  if (mib < 1024) return `${mib} MiB`;
  return `${(mib / 1024).toLocaleString(undefined, { maximumFractionDigits: 1 })} GiB`;
}
