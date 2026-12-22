import { ApiRequestError, apiRequest } from './client';

const TIMING_KEYS = ['memory.digest.time', 'backup.time', 'memory.digest.checkMinute'] as const;
export type TimingKey = (typeof TIMING_KEYS)[number];
export type SaveTimingResult =
  | { state: 'committed' }
  | { state: 'refused' | 'uncertain'; error: unknown };

export function isTimingKey(key: string): key is TimingKey {
  return TIMING_KEYS.some(k => k === key);
}

export function isWriteRefusal(error: unknown): boolean {
  return error instanceof ApiRequestError && error.status >= 400 && error.status < 500 && error.status !== 408;
}

// A malformed success may have committed. Never infer success from just a subset of the batch.
function completeReceipt(raw: Record<string, unknown>, settings: Record<string, unknown>): boolean {
  if (raw.ok !== true || !Array.isArray(raw.applied)) return false;
  const pending = new Map(Object.entries(settings));
  for (const item of raw.applied) {
    if (!item || typeof item !== 'object') return false;
    const { setting, value, revision, changed } = item;
    if (pending.get(setting) !== value || !pending.delete(setting) ||
        !Number.isSafeInteger(revision) || revision <= 0 || typeof changed !== 'boolean') return false;
  }
  return pending.size === 0;
}

export async function saveTiming(settings: Record<string, unknown>): Promise<SaveTimingResult> {
  const keys = Object.keys(settings);
  if (!keys.length || !keys.every(isTimingKey)) {
    return { state: 'refused', error: new Error('请选择需要保存的日程时间') };
  }
  try {
    const raw = await apiRequest('/api/settings/schedule', { method: 'POST', body: { settings } });
    return completeReceipt(raw, settings)
      ? { state: 'committed' }
      : { state: 'uncertain', error: new Error('日程保存回执不完整') };
  } catch (error) {
    return { state: isWriteRefusal(error) ? 'refused' : 'uncertain', error };
  }
}
