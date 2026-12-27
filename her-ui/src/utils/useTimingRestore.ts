import { useCallback } from 'react';
import { getSessionRevision, type SettingItemView } from '../api/client';
import type { SettingsHistoryEntry } from '../api/config';
import { isTimingKey, readTiming, restoreTiming, timingSummary, type Timing } from '../api/scheduleTiming';
import { getSettingsWriteGen, hasActiveScheduleWrites } from '../api/system';
import { useConsole } from '../stores/consoleStore';
import { formatErrorMessage } from './format';

interface TimingRestore {
  item: SettingItemView;
  expected: Timing | null;
  entry?: SettingsHistoryEntry;
  stillCurrent: () => boolean;
  onCommitted?: () => void;
  refreshView?: () => Promise<void>;
}

export function useTimingRestore() {
  const { openConfirm, pushToast, navigate, refreshLiveData } = useConsole();
  return useCallback(({ item, expected, entry, stillCurrent, onCommitted, refreshView }: TimingRestore) => {
    const { key } = item;
    if (!isTimingKey(key)) return;
    const busy = () => {
      if (!hasActiveScheduleWrites()) return false;
      pushToast('已有日程设置写入正在进行，请稍后重试', 'warn');
      return true;
    };
    if (busy()) return;
    if (!expected) {
      pushToast('请刷新并核对三个日程时间后再操作', 'warn');
      void refreshLiveData();
      return;
    }

    const generation = getSettingsWriteGen();
    const session = getSessionRevision();
    const value = entry?.old ?? item.default;
    const operation = entry ? '撤销' : '恢复默认';
    const action = { label: '前往日程', run: () => navigate('schedule', 'upcoming') };
    openConfirm({
      title: entry ? `确认撤销变更 #${entry.entry}（${key}）？` : `确认恢复 ${key} 为默认值？`,
      description: `当前为${timingSummary(expected)}。只将 ${key} 恢复为 ${value}。` +
        (entry?.old === null ? '此前没有存储值，撤销后使用默认值。' : ''),
      confirmLabel: entry ? '确认撤销' : '确认恢复',
      danger: Boolean(entry),
      onConfirm: async () => {
        if (session !== getSessionRevision() || busy()) return;
        if (!stillCurrent() || generation !== getSettingsWriteGen()) {
          pushToast('草稿或日程已变化，请重新核对', 'warn');
          return;
        }
        const result = await restoreTiming(item, expected, entry);
        if (result.state === 'busy' || result.state === 'superseded') return;
        const [refreshed] = await Promise.all([refreshLiveData(), refreshView?.()]);
        if (session !== getSessionRevision()) return;
        if (result.state === 'committed') {
          if (stillCurrent()) onCommitted?.();
          const current = result.current ?? readTiming(refreshed);
          const notice = current ? '' : '。刷新失败，请重新核对';
          pushToast(`已${operation} ${key}${notice}`, current ? 'success' : 'warn');
        } else if (result.state === 'uncertain') {
          const detail = result.current ? `重新读取的值为 ${result.current[key]}` : '请刷新并核对当前值';
          pushToast(`${operation}结果未确认，${detail}。请检查变更历史。`, 'warn');
        } else {
          const reason = result.state === 'conflict' ? '日程时间已在别处更改' : formatErrorMessage(result.error);
          pushToast(`${operation}被拒绝。 ${reason}。可在日程页一起调整时间。`, 'warn', action);
        }
      },
    });
  }, [navigate, openConfirm, pushToast, refreshLiveData]);
}
