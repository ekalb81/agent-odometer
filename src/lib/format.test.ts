import { describe, expect, it } from 'vitest';
import {
  formatBytes,
  formatCompactTokens,
  formatCountdown,
  formatRelativeAge,
  formatShortDate,
  formatShortDateTime,
  formatTimeOnly,
} from './format';

describe('formatCompactTokens', () => {
  it('rounds half-away-from-zero without binary float drift', () => {
    expect(formatCompactTokens(24_985_000)).toBe('24.99M');
    expect(formatCompactTokens(7_095_000)).toBe('7.10M');
    expect(formatCompactTokens(8_995_000)).toBe('9.00M');
    expect(formatCompactTokens(999_999)).toBe('1.00M');
    expect(formatCompactTokens(999_999_999)).toBe('1.00B');
    expect(formatCompactTokens(1_500)).toBe('1.5K');
    expect(formatCompactTokens(42)).toBe('42');
    expect(formatCompactTokens(Number.NaN)).toBe('unavailable');
  });
});

describe('formatBytes', () => {
  it('formats byte counts cleanly', () => {
    expect(formatBytes(null)).toBe('unavailable');
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(2048)).toBe('2.0 KiB');
    expect(formatBytes(2 * 1024 * 1024)).toBe('2.0 MiB');
    expect(formatBytes(3 * 1024 * 1024 * 1024)).toBe('3.0 GiB');
  });
});

describe('date/time/duration helpers', () => {
  it('formats countdowns with days for >=24h', () => {
    expect(formatCountdown(0)).toBe('<1m');
    expect(formatCountdown(45 * 60_000)).toBe('45m');
    expect(formatCountdown(3 * 3600_000 + 15 * 60_000)).toBe('3h 15m');
    expect(formatCountdown(96 * 3600_000)).toBe('4d 0h');
  });

  it('formats relative ages', () => {
    const now = Date.UTC(2026, 11, 17, 12, 0, 0);
    expect(formatRelativeAge(now - 30_000, now)).toBe('just now');
    expect(formatRelativeAge(now - 15 * 60_000, now)).toBe('15m ago');
    expect(formatRelativeAge(now - 24 * 3600_000, now)).toBe('24h ago');
    expect(formatRelativeAge(now - 72 * 3600_000, now)).toBe('3d ago');
    expect(formatRelativeAge('invalid', now)).toBe('unknown');
  });

  it('formats dates and times and handles invalid input', () => {
    expect(formatShortDate('2026-12-17T00:00:00Z', true)).toContain('2026');
    expect(formatShortDate(null)).toBe('—');
    expect(formatShortDateTime('2026-12-17T14:35:00Z')).not.toBe('—');
    expect(formatShortDateTime('bad')).toBe('—');
    expect(formatTimeOnly('2026-12-17T14:35:00Z')).not.toBe('—');
    expect(formatTimeOnly(undefined)).toBe('—');
  });
});
