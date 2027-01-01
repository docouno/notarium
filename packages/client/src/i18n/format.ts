import type { TranslateFn } from './engine.js';

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

const dateFormatCache = new Map<string, Intl.DateTimeFormat>();
const relativeFormatCache = new Map<string, Intl.RelativeTimeFormat>();
const numberFormatCache = new Map<string, Intl.NumberFormat>();

function getDateFormat(
  cacheKey: string,
  bcp47: string,
  options: Intl.DateTimeFormatOptions,
): Intl.DateTimeFormat {
  const fullKey = `${bcp47}:${cacheKey}`;
  let fmt = dateFormatCache.get(fullKey);
  if (!fmt) {
    fmt = new Intl.DateTimeFormat(bcp47, options);
    dateFormatCache.set(fullKey, fmt);
  }
  return fmt;
}

function getRelativeFormat(bcp47: string): Intl.RelativeTimeFormat {
  let fmt = relativeFormatCache.get(bcp47);
  if (!fmt) {
    fmt = new Intl.RelativeTimeFormat(bcp47, {
      numeric: 'always',
      style: bcp47.startsWith('en') ? 'narrow' : 'short',
    });
    relativeFormatCache.set(bcp47, fmt);
  }
  return fmt;
}

function getNumberFormat(
  cacheKey: string,
  bcp47: string,
  options?: Intl.NumberFormatOptions,
): Intl.NumberFormat {
  const fullKey = `${bcp47}:${cacheKey}`;
  let fmt = numberFormatCache.get(fullKey);
  if (!fmt) {
    fmt = new Intl.NumberFormat(bcp47, options);
    numberFormatCache.set(fullKey, fmt);
  }
  return fmt;
}

export function formatShortDate(date: Date, bcp47: string): string {
  return getDateFormat('short', bcp47, {
    month: 'short',
    day: 'numeric',
    year: 'numeric',
    timeZone: 'UTC',
  }).format(date);
}

export function formatShortDateNoYear(date: Date, bcp47: string): string {
  return getDateFormat('short-no-year', bcp47, {
    month: 'short',
    day: 'numeric',
    timeZone: 'UTC',
  }).format(date);
}

export function formatTimeAgo(
  iso: string,
  bcp47: string,
  t: TranslateFn,
  nowMs: number = Date.now(),
): string {
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) {
    return iso;
  }
  const diff = Math.max(0, nowMs - ts);
  if (diff < MINUTE) {
    return t('common.time.justNow');
  }
  const rtf = getRelativeFormat(bcp47);
  if (diff < HOUR) {
    return rtf.format(-Math.floor(diff / MINUTE), 'minute');
  }
  if (diff < DAY) {
    return rtf.format(-Math.floor(diff / HOUR), 'hour');
  }
  const days = Math.floor(diff / DAY);
  if (days === 1) {
    return t('common.time.yesterday');
  }
  if (days < 14) {
    return rtf.format(-days, 'day');
  }
  return formatShortDate(new Date(ts), bcp47);
}

export function formatCompactDate(iso: string, bcp47: string, nowMs: number = Date.now()): string {
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) {
    return iso;
  }
  const date = new Date(ts);
  const nowYear = new Date(nowMs).getUTCFullYear();
  return date.getUTCFullYear() === nowYear
    ? formatShortDateNoYear(date, bcp47)
    : formatShortDate(date, bcp47);
}

export function formatExactDateTime(iso: string, bcp47: string, t: TranslateFn): string {
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) {
    return iso;
  }
  const formatted = getDateFormat('exact', bcp47, {
    month: 'short',
    day: 'numeric',
    year: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    timeZone: 'UTC',
  }).format(new Date(ts));
  return `${formatted} ${t('common.time.utcSuffix')}`;
}

export function formatIsoDay(day: string, bcp47: string): string {
  const ts = Date.parse(`${day}T00:00:00Z`);
  if (Number.isNaN(ts)) {
    return day;
  }
  return formatShortDate(new Date(ts), bcp47);
}

export function formatMonthShort(monthIndex: number, bcp47: string): string {
  const date = new Date(Date.UTC(2026, monthIndex, 15));
  return getDateFormat('month-short', bcp47, {
    month: 'short',
    timeZone: 'UTC',
  })
    .format(date)
    .replace(/\.$/, '');
}

/** dayOfWeek: 0 = Sunday .. 6 = Saturday */
export function formatWeekdayShort(dayOfWeek: number, bcp47: string): string {
  // 2026-01-04 is a Sunday in UTC.
  const date = new Date(Date.UTC(2026, 0, 4 + dayOfWeek));
  return getDateFormat('weekday-short', bcp47, {
    weekday: 'short',
    timeZone: 'UTC',
  })
    .format(date)
    .replace(/\.$/, '');
}

export function formatFileSize(bytes: number, bcp47: string, t: TranslateFn): string {
  if (bytes < 1000) {
    return t('common.units.bytes', { value: Math.round(bytes) });
  }
  const fmt = getNumberFormat('size-1dp', bcp47, {
    minimumFractionDigits: 1,
    maximumFractionDigits: 1,
  });
  if (bytes < 1_000_000) {
    return t('common.units.kilobytes', { value: fmt.format(bytes / 1000) });
  }
  return t('common.units.megabytes', { value: fmt.format(bytes / 1_000_000) });
}
