import { ApiRequestError, SettingItemView, apiRequest, getSessionRevision } from './client';
import {
  beginExternalBackupTimeSave, beginScheduleWrite, bumpSettingsWriteGen, finishExternalBackupTimeSave,
  finishScheduleWrite, hasActiveScheduleWrites, refreshSharedScheduleSettings,
} from './system';
import { formatErrorMessage } from '../utils/format';

const TIMING_KEYS = ['memory.digest.time', 'backup.time', 'memory.digest.checkMinute'] as const;
export type TimingKey = (typeof TIMING_KEYS)[number];
export type Timing = {
  'memory.digest.time': string;
  'backup.time': string;
  'memory.digest.checkMinute': number;
};

export function readTiming(rows: readonly SettingItemView[] | null): Timing | null {
  if (rows === null) return null;
  const found: Partial<Timing> = {};
  for (const row of rows) {
    if (row?.scope !== 'global') continue;
    const { key, value } = row;
    if (key === 'memory.digest.time' || key === 'backup.time') {
      if (found[key] !== undefined || typeof value !== 'string' || !/^(?:[01]\d|2[0-3]):[0-5]\d$/.test(value)) return null;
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

export function timingReview(original: Timing, current: Timing, changes: Record<string, unknown>): string {
  const summary = (values: Timing) =>
    `摘要 ${values['memory.digest.time']}、备份 ${values['backup.time']}、每半小时第 ${values['memory.digest.checkMinute']} 分钟检查`;
  return `原值为${summary(original)}。当前为${summary(current)}。拟保存${summary({ ...current, ...changes })}。`;
}

export function isTimingConflict(error: unknown): boolean {
  return error instanceof ApiRequestError && error.status === 409 && error.payload.code === 'scheduleTimingConflict';
}

export type SaveTimingResult =
  | { state: 'committed' }
  | { state: 'conflict' | 'refused' | 'uncertain'; error: unknown };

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

export async function saveTiming(settings: Record<string, unknown>, expectedTiming: Timing): Promise<SaveTimingResult> {
  const keys = Object.keys(settings);
  if (!keys.length || !keys.every(isTimingKey)) {
    return { state: 'refused', error: new Error('请选择需要保存的日程时间') };
  }
  try {
    const raw = await apiRequest('/api/settings/schedule', { method: 'POST', body: { settings, expectedTiming } });
    return completeReceipt(raw, settings)
      ? { state: 'committed' }
      : { state: 'uncertain', error: new Error('日程保存回执不完整') };
  } catch (error) {
    if (isTimingConflict(error)) return { state: 'conflict', error };
    return { state: isWriteRefusal(error) ? 'refused' : 'uncertain', error };
  }
}

export type PublishTimingResult =
  | { state: 'busy' }
  | { state: 'superseded' }
  | (SaveTimingResult & { current: Timing | null });

export async function publishTiming(settings: Record<string, unknown>, baseline: Timing): Promise<PublishTimingResult> {
  if (hasActiveScheduleWrites()) return { state: 'busy' };

  const session = getSessionRevision();
  const backup = 'backup.time' in settings;
  beginScheduleWrite();
  if (backup) beginExternalBackupTimeSave();

  try {
    const result = await saveTiming(settings, baseline);
    if (getSessionRevision() !== session) return { state: 'superseded' };

    bumpSettingsWriteGen();
    const items = await refreshSharedScheduleSettings();
    if (getSessionRevision() !== session) return { state: 'superseded' };
    const current = readTiming(items);
    return { ...result, current };
  } finally {
    if (backup) finishExternalBackupTimeSave();
    finishScheduleWrite();
  }
}

export function timingNotice(result: PublishTimingResult): string | null {
  switch (result.state) {
    case 'busy': return '已有日程设置写入正在进行，请稍后重试';
    case 'superseded': return '会话已更改，请重新读取设置';
    case 'committed': return result.current ? null : '日程时间已保存，刷新失败，请重新读取设置';
    case 'conflict': return result.current
      ? '日程时间已在别处更改，草稿已保留。请再次保存并核对三个时间'
      : '日程时间已在别处更改，请刷新后核对';
    case 'refused': return `日程时间保存被拒绝。请在日程页检查时间间隔。\n${formatErrorMessage(result.error)}`;
    case 'uncertain': return result.current ? '日程时间保存结果未确认，已重新读取，请核对当前值' : '日程时间保存结果未确认，请刷新核对';
  }
}
