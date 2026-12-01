import { describe, expect, it } from 'vitest';
import { formatRelativeTime, formatTimestamp } from './format';

const now = 1_700_000_000;

describe('relative time', () => {
  it('reports a recent moment without a unit', () => {
    expect(formatRelativeTime(now, now)).toBe('just now');
    expect(formatRelativeTime(now - 44, now)).toBe('just now');
  });

  it('picks the unit that reads best for the distance', () => {
    expect(formatRelativeTime(now - 90, now)).toBe('2 minutes ago');
    expect(formatRelativeTime(now - 7_200, now)).toBe('2 hours ago');
    expect(formatRelativeTime(now - 172_800, now)).toBe('2 days ago');
    expect(formatRelativeTime(now - 5_184_000, now)).toBe('2 months ago');
    expect(formatRelativeTime(now - 63_072_000, now)).toBe('2 years ago');
  });

  it('reads a clock that runs behind the queue data as the future', () => {
    expect(formatRelativeTime(now + 120, now)).toBe('in 2 minutes');
  });

  it('writes a machine timestamp for the time element', () => {
    expect(formatTimestamp(now)).toBe('2023-11-14T22:13:20.000Z');
  });
});
