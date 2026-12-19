function roundTo(n: number, scale: number, decimals: number): number {
  const factor = 10 ** decimals;
  // Scale before dividing to avoid IEEE-754 half-down drift (e.g. 24,985,000 -> 24.99M).
  return Math.round((n * factor) / scale + Number.EPSILON) / factor;
}

export function formatCompactTokens(n: number): string {
  if (!Number.isFinite(n)) return 'unavailable';
  if (n >= 1e9) return `${roundTo(n, 1e9, 2).toFixed(2)}B`;
  if (n >= 1e6) {
    const val = roundTo(n, 1e6, 2);
    return val >= 1000 ? `${(val / 1000).toFixed(2)}B` : `${val.toFixed(2)}M`;
  }
  if (n >= 1e3) {
    const val = roundTo(n, 1e3, 1);
    return val >= 1000 ? `${(val / 1000).toFixed(2)}M` : `${val.toFixed(1)}K`;
  }
  return String(n);
}

export function formatBytes(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return 'unavailable';
  if (value < 1024) return `${Math.round(value)} B`;
  if (value < 1024 * 1024) return `${(value / 1024).toFixed(1)} KiB`;
  if (value < 1024 * 1024 * 1024) return `${(value / (1024 * 1024)).toFixed(1)} MiB`;
  return `${(value / (1024 * 1024 * 1024)).toFixed(1)} GiB`;
}

function toValidDate(input: string | number | Date | null | undefined): Date | null {
  if (input == null) return null;
  const d = input instanceof Date ? input : new Date(input);
  return Number.isFinite(d.getTime()) ? d : null;
}

/** Consistent compact local date + 24h time (e.g. "Dec 17, 14:35"). */
export function formatShortDateTime(input: string | number | Date | null | undefined): string {
  const d = toValidDate(input);
  if (!d) return '—';
  return d.toLocaleString(undefined, {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  });
}

/** Consistent short date (e.g. "Dec 17, 2026"). */
export function formatShortDate(input: string | number | Date | null | undefined, utc = false): string {
  const d = toValidDate(input);
  if (!d) return '—';
  return d.toLocaleDateString(undefined, {
    month: 'short',
    day: 'numeric',
    year: 'numeric',
    ...(utc ? { timeZone: 'UTC' } : {}),
  });
}

/** Consistent compact local 24h time (e.g. "14:35"). */
export function formatTimeOnly(input: string | number | Date | null | undefined): string {
  const d = toValidDate(input);
  if (!d) return '—';
  return d.toLocaleTimeString(undefined, {
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  });
}

/** Human-readable elapsed age (e.g. "15m ago", "24h ago", "2d ago"). */
export function formatRelativeAge(input: string | number | Date | null | undefined, nowMs = Date.now()): string {
  const d = toValidDate(input);
  if (!d) return 'unknown';
  const diffSec = Math.max(0, Math.floor((nowMs - d.getTime()) / 1000));
  if (diffSec < 60) return 'just now';
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) return `${diffMin}m ago`;
  const diffHr = Math.floor(diffMin / 60);
  if (diffHr < 48) return `${diffHr}h ago`;
  return `${Math.floor(diffHr / 24)}d ago`;
}

/** Human-readable remaining duration (e.g. "4d 0h", "3h 15m", "<1m"). */
export function formatCountdown(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return '<1m';
  const totalMin = Math.floor(ms / 60_000);
  if (totalMin < 1) return '<1m';
  const totalHours = Math.floor(totalMin / 60);
  const mins = totalMin % 60;
  if (totalHours >= 24) {
    const days = Math.floor(totalHours / 24);
    const remHours = totalHours % 24;
    return `${days}d ${remHours}h`;
  }
  if (totalHours >= 1) return `${totalHours}h ${mins}m`;
  return `${mins}m`;
}

/** Returns a normalized `https://` URL string, or `null` for any other scheme or malformed input. */
export function safeHttpsUrl(raw: string | null | undefined): string | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  try {
    const parsed = new URL(trimmed);
    return parsed.protocol === 'https:' && parsed.hostname ? trimmed : null;
  } catch {
    return null;
  }
}
