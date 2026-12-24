import type { SettingItemView } from './client';

const TIMING_KEYS = ['memory.digest.time', 'backup.time', 'memory.digest.checkMinute'] as const;
export type TimingKey = (typeof TIMING_KEYS)[number];
export type Timing = {
  'memory.digest.time': string;
  'backup.time': string;
  'memory.digest.checkMinute': number;
};

export function isDailyTime(value: unknown): value is string {
  return typeof value === 'string' && /^(?:[01]\d|2[0-3]):[0-5]\d$/.test(value);
}

export function readTiming(rows: readonly SettingItemView[] | null): Timing | null {
  if (rows === null) return null;
  const found: Partial<Timing> = {};
  for (const row of rows) {
    if (row?.scope !== 'global') continue;
    const { key, value } = row;
    if (key === 'memory.digest.time' || key === 'backup.time') {
      if (found[key] !== undefined || !isDailyTime(value)) return null;
      found[key] = value;
    } else if (key === 'memory.digest.checkMinute') {
      if (found[key] !== undefined || typeof value !== 'number' || !Number.isInteger(value) || value < 0 || value > 29) return null;
      found[key] = value;
    }
  }
  const { 'memory.digest.time': digest, 'backup.time': backup, 'memory.digest.checkMinute': minute } = found;
  return digest === undefined || backup === undefined || minute === undefined
    ? null
    : { 'memory.digest.time': digest, 'backup.time': backup, 'memory.digest.checkMinute': minute };
}

export function sameTiming(a: Timing, b: Timing): boolean {
  return TIMING_KEYS.every(key => a[key] === b[key]);
}

export function isTimingKey(key: string): key is TimingKey {
  return TIMING_KEYS.some(k => k === key);
}
