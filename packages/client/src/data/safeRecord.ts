import type { FieldOptionTone } from './types.js';

const RESERVED_KEYS = new Set([
  '__proto__',
  'constructor',
  'prototype',
  'tostring',
  'valueof',
  'hasownproperty',
  'isprototypeof',
  'propertyisenumerable',
  'tolocalestring',
]);

export function isSafeFieldKey(key: string): boolean {
  const trimmed = key.trim();
  if (!trimmed || trimmed.length > 64) {
    return false;
  }
  if (RESERVED_KEYS.has(trimmed.toLowerCase())) {
    return false;
  }
  return /^[a-zA-Z0-9_-]+$/.test(trimmed);
}

export function getOwnString(
  record: Readonly<Record<string, string | null | undefined>> | undefined | null,
  key: string,
): string | undefined {
  if (!record || !isSafeFieldKey(key)) {
    return undefined;
  }
  if (!Object.prototype.hasOwnProperty.call(record, key)) {
    return undefined;
  }
  const value = record[key];
  return typeof value === 'string' ? value : undefined;
}

export function getOwnFieldTone(
  optionTones: Readonly<Record<string, FieldOptionTone>> | undefined | null,
  optionValue: string,
): FieldOptionTone | undefined {
  if (!optionTones || !optionValue) {
    return undefined;
  }
  if (!Object.prototype.hasOwnProperty.call(optionTones, optionValue)) {
    return undefined;
  }
  const tone = optionTones[optionValue];
  if (
    tone === 'neutral' ||
    tone === 'info' ||
    tone === 'success' ||
    tone === 'warning' ||
    tone === 'danger'
  ) {
    return tone;
  }
  return undefined;
}
