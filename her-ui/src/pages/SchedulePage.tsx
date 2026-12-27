import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Plus, RefreshCw } from 'lucide-react';
import {
  ApiRequestError,
  SettingItemView,
  getSessionRevision,
  resetSettingValue,
  saveSettingValue,
} from '../api/client';
import { Timing, isTimingKey, isWriteRefusal, readTiming, saveTiming, timingReview } from '../api/scheduleTiming';
import { useTimingRestore } from '../utils/useTimingRestore';
import {
  LegacyTaskRow,
  RunView,
  ScheduleEntry,
  ScheduleHistoryRow,
  TaskRow,
  beginExternalBackupTimeSave,
  beginScheduleWrite,
  bumpSettingsWriteGen,
  fetchSchedule,
  fetchScheduleHistory,
  fetchTaskRuns,
  fetchTasks,
  finishExternalBackupTimeSave,
  finishScheduleWrite,
  getSettingsWriteGen,
  getSharedScheduleState,
  hasActiveScheduleWrites,
  refreshSharedScheduleSettings,
  runTaskNow,
  subscribeScheduleSync,
  subscribeSettingsRead,
} from '../api/system';
import { Badge, Button, Callout, PageHeader, Tabs } from '../components/Primitives';
import { useConsole, usePageEditor } from '../stores/consoleStore';
import { isSettingDraftDirty, parseSettingDraftForSave } from '../utils/herHelpers';
import { validateSettingDraft } from '../utils/settingValidation';
import { RuntimeZoneInfo, formatErrorMessage } from '../utils/systemFormat';
import { TaskRunsTab } from './schedule/TaskRunsTab';
import { UpcomingScheduleTab } from './schedule/UpcomingScheduleTab';

export const SchedulePage: React.FC = () => {
  const {
    activeTabs,
    setActiveTab,
    settings,
    conversations,
    refreshLiveData,
    openConfirm,
    decisionSaving, settledDecisions,
    pushToast,
    setDirtyEntry,
  } = useConsole();

  const tab = activeTabs.schedule === 'runs' ? 'runs' : 'upcoming';

  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [loadNotice, setLoadNotice] = useState<string | null>(null);
  const [entries, setEntries] = useState<ScheduleEntry[]>([]);
  const [timeZone, setTimeZone] = useState<RuntimeZoneInfo | null>(null);
  const [history, setHistory] = useState<ScheduleHistoryRow[]>([]);
  const [tasks, setTasks] = useState<TaskRow[]>([]);
  const [legacyTasks, setLegacyTasks] = useState<LegacyTaskRow[]>([]);
  const [createOpen, setCreateOpen] = useState(false);
  const createGenRef = useRef(0);

  const initialShared = getSharedScheduleState();
  const [dirtyDrafts, setDirtyDrafts] = useState<Record<string, unknown>>({});
  const editVersion = useRef(0);
  const [timingBase, setTimingBase] = useState<Timing | null>(null);
  const [timingConflict, setTimingConflict] = useState(false);
  const [verifiedSettings, setVerifiedSettings] = useState<SettingItemView[] | null>(
    initialShared.settings,
  );
  const settingEditGenRef = useRef<Record<string, number>>({});
  const inFlightWritesRef = useRef(0);
  const [writeCycle, setWriteCycle] = useState(0);
  const [scheduleBaselineStale, setScheduleBaselineStale] = useState(initialShared.stale);

  const [taskFilter, setTaskFilter] = useState('');
  const taskFilterRef = useRef(taskFilter);
  useEffect(() => {
    taskFilterRef.current = taskFilter;
  }, [taskFilter]);
  const [runs, setRuns] = useState<RunView[]>([]);
  const [nextBefore, setNextBefore] = useState<number | null>(null);
  const [runsLoading, setRunsLoading] = useState(false);
  const [followedRun, setFollowedRun] = useState<{ runId: string; seq: number } | null>(null);
  const followSeqRef = useRef(0);

  const mountedRef = useRef(true);
  const activeLoadsRef = useRef(0);
  const loadSeqRef = useRef(0);
  const runsSeqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    const syncFromShared = () => {
      if (!mountedRef.current) return;
      const snapshot = getSharedScheduleState();
      setVerifiedSettings(snapshot.settings);
      setScheduleBaselineStale(snapshot.stale);
      if (snapshot.activeWrites === 0) {
        setWriteCycle((c) => c + 1);
      }
    };
    const unsubscribe = subscribeScheduleSync(syncFromShared);
    syncFromShared();
    return () => {
      mountedRef.current = false;
      unsubscribe();
      setDirtyEntry(null);
    };
  }, [setDirtyEntry]);

  // A confirmed removal also changes the proposal captured by an open dialog.
  const previousDrafts = useRef(dirtyDrafts);
  useLayoutEffect(() => {
    if (Object.keys(previousDrafts.current).some(key => isTimingKey(key) && !(key in dirtyDrafts))) {
      editVersion.current += 1;
    }
    previousDrafts.current = dirtyDrafts;
  }, [dirtyDrafts]);

  // A delayed trusted read can be the first confirmation of an interrupted timing save.
  const reconcileTimingRead = useCallback((rows: SettingItemView[] | null, writing: boolean) => {
    if (writing || !rows) return;
    setDirtyDrafts((prev) => {
      let changed = false;
      const next = { ...prev };
      for (const item of rows) {
        if (item.scope === 'global' && isTimingKey(item.key) && item.key in next &&
            !isSettingDraftDirty(item, next[item.key])) {
          delete next[item.key];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, []);
  useLayoutEffect(() => subscribeSettingsRead(reconcileTimingRead), [reconcileTimingRead]);

  const scheduleSettings = useMemo(
    () => (verifiedSettings ?? settings).filter((s) => s.group === 'schedule'),
    [verifiedSettings, settings],
  );

  const hiddenDraft = Object.keys(dirtyDrafts).some(key =>
    tab !== 'upcoming' || !scheduleSettings.some(item => item.key === key));
  usePageEditor(busy, React.useMemo(() =>
    hiddenDraft ? { label: '日程设置草稿' } : null, [hiddenDraft]));

  // Prune any idle drafts whose value matches current verified server state so stale keys cannot linger.
  useEffect(() => {
    const shared = getSharedScheduleState();
    if (
      inFlightWritesRef.current > 0 ||
      shared.activeWrites > 0 ||
      scheduleBaselineStale ||
      shared.stale
    ) {
      return;
    }
    setDirtyDrafts((prev) => {
      let changed = false;
      const next = { ...prev };
      for (const k of Object.keys(prev)) {
        const serverItem = scheduleSettings.find((s) => s.key === k);
        if (serverItem && !isSettingDraftDirty(serverItem, prev[k])) {
          delete next[k];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [scheduleBaselineStale, scheduleSettings, writeCycle]);

  const dirtySettings = useMemo(
    () =>
      scheduleSettings.filter(
        (s) =>
          Object.prototype.hasOwnProperty.call(dirtyDrafts, s.key) &&
          (scheduleBaselineStale || isSettingDraftDirty(s, dirtyDrafts[s.key])),
      ),
    [dirtyDrafts, scheduleBaselineStale, scheduleSettings],
  );

  const hasScheduleValidationErrors = useMemo(
    () => dirtySettings.some((s) => validateSettingDraft(s, dirtyDrafts[s.key]) !== null),
    [dirtyDrafts, dirtySettings],
  );

  const proposedTiming = useMemo(() => Object.fromEntries(
    dirtySettings.filter(s => isTimingKey(s.key))
      .map(s => [s.key, parseSettingDraftForSave(s, dirtyDrafts[s.key])]),
  ), [dirtySettings, dirtyDrafts]);
  const timingDirty = Object.keys(proposedTiming).length > 0;
  const currentTiming = useMemo(() => scheduleBaselineStale ? null : readTiming(verifiedSettings),
    [scheduleBaselineStale, verifiedSettings]);
  const review = timingConflict && timingBase && currentTiming
    ? timingReview(timingBase, currentTiming, proposedTiming) : null;

  const loadUpcoming = useCallback(async (readSettings = true) => {
    const seq = ++loadSeqRef.current;
    activeLoadsRef.current += 1;
    setLoading(true);
    try {
      // All ordinary settings reads share the dashboard request sequence.
      const [schedRes, histRes, tasksRes] = await Promise.allSettled([
        fetchSchedule(),
        fetchScheduleHistory(100),
        fetchTasks(),
        readSettings ? refreshLiveData() : null,
      ]);
      if (!mountedRef.current || seq !== loadSeqRef.current) return;

      const warnings: string[] = [];
      if (schedRes.status === 'fulfilled') {
        setEntries(schedRes.value.entries || []);
        setTimeZone(schedRes.value.timeZone ?? null);
      } else {
        warnings.push(`日程列表 (${formatErrorMessage(schedRes.reason, '读取失败')})`);
      }
      if (histRes.status === 'fulfilled') {
        setHistory(histRes.value.history || []);
      } else {
        warnings.push(`提醒历史 (${formatErrorMessage(histRes.reason, '读取失败')})`);
      }
      if (tasksRes.status === 'fulfilled') {
        setTasks(tasksRes.value.tasks || []);
        setLegacyTasks(tasksRes.value.legacy || []);
      } else {
        warnings.push(`任务注册表 (${formatErrorMessage(tasksRes.reason, '读取失败')})`);
      }
      if (readSettings && getSharedScheduleState().stale) {
        warnings.push('设置基准读取失败，请刷新后重试');
      }
      setLoadNotice(warnings.length > 0 ? `部分数据读取失败：${warnings.join('；')}` : null);
    } finally {
      activeLoadsRef.current = Math.max(0, activeLoadsRef.current - 1);
      if (mountedRef.current) setLoading(activeLoadsRef.current > 0);
    }
  }, [refreshLiveData]);

  const loadRuns = useCallback(
    async (opts?: { task?: string; before?: number | null; append?: boolean }) => {
      const seq = ++runsSeqRef.current;
      const targetTask =
        opts && Object.prototype.hasOwnProperty.call(opts, 'task')
          ? opts.task
          : taskFilterRef.current || undefined;
      setRunsLoading(true);
      try {
        const res = await fetchTaskRuns({
          task: targetTask,
          before: opts?.before ?? null,
          limit: 50,
        });
        if (!mountedRef.current || seq !== runsSeqRef.current) return;
        setRuns((prev) => (opts?.append ? [...prev, ...(res.runs || [])] : res.runs || []));
        setNextBefore(res.nextBefore ?? null);
      } catch (err) {
        if (mountedRef.current && seq === runsSeqRef.current) {
          if (!opts?.append) {
            setRuns([]);
            setNextBefore(null);
          }
          pushToast(formatErrorMessage(err, '读取任务运行历史失败'), 'danger');
        }
      } finally {
        if (mountedRef.current && seq === runsSeqRef.current) {
          setRunsLoading(false);
        }
      }
    },
    [pushToast],
  );

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadUpcoming();
      }
    });
    return () => {
      cancelled = true;
    };
  }, [loadUpcoming]);

  useEffect(() => {
    if (tab !== 'runs') return;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadRuns({ task: taskFilter || undefined, append: false });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [tab, taskFilter, loadRuns]);

  const handleSelectRunLog = useCallback((runId: string | null) => {
    if (!runId) {
      setFollowedRun(null);
      return;
    }
    const seq = ++followSeqRef.current;
    setFollowedRun({ runId, seq });
  }, []);

  const handleQuickRunTask = useCallback(
    (task: TaskRow) => {
      if (busy) return;
      openConfirm({
        title: `确认立即运行系统任务「${task.title}」？`,
        description: `${task.effect}（任务 ID: ${task.id}）`,
        confirmLabel: '立即运行',
        danger: false,
        onConfirm: async () => {
          setBusy(true);
          try {
            const res = await runTaskNow(task.id);
            pushToast(`任务 ${task.id} 已触发（${res.runId}）`, 'success');
            if (mountedRef.current) {
              if (res.runId) {
                const seq = ++followSeqRef.current;
                setFollowedRun({ runId: res.runId, seq });
              }
              await Promise.all([
                loadUpcoming(),
                loadRuns({ task: taskFilterRef.current || undefined, append: false }),
              ]);
            }
          } catch (err) {
            const conflictRunId =
              err instanceof ApiRequestError &&
              err.status === 409 &&
              typeof err.payload.runId === 'string'
                ? err.payload.runId
                : null;
            pushToast(
              formatErrorMessage(err, '触发任务失败'),
              conflictRunId ? 'warn' : 'danger',
            );
            if (mountedRef.current && conflictRunId) {
              const seq = ++followSeqRef.current;
              setFollowedRun({ runId: conflictRunId, seq });
              await loadRuns({ task: taskFilterRef.current || undefined, append: false });
            }
          } finally {
            if (mountedRef.current) setBusy(false);
          }
        },
      });
    },
    [busy, loadRuns, loadUpcoming, openConfirm, pushToast],
  );

  const handleDraftChange = useCallback(
    (key: string, val: unknown) => {
      if (isTimingKey(key) && (!timingBase || (!timingDirty && !busy))) {
        if (!currentTiming) {
          pushToast('请先刷新并核对三个日程时间', 'warn');
          return;
        }
        setTimingBase(currentTiming);
        setTimingConflict(false);
      }
      editVersion.current += 1;
      settingEditGenRef.current[key] = (settingEditGenRef.current[key] ?? 0) + 1;
      const serverItem = scheduleSettings.find((s) => s.key === key);
      setDirtyDrafts((prev) => {
        const next = { ...prev };
        const shared = getSharedScheduleState();
        if (
          inFlightWritesRef.current === 0 &&
          shared.activeWrites === 0 &&
          !shared.stale &&
          serverItem &&
          !isSettingDraftDirty(serverItem, val)
        ) {
          delete next[key];
        } else {
          next[key] = val;
        }
        return next;
      });
    },
    [busy, currentTiming, pushToast, scheduleSettings, timingBase, timingDirty],
  );

  const verifyLiveScheduleBaseline = useCallback(async () => {
    bumpSettingsWriteGen();
    const [verified] = await Promise.all([
      refreshSharedScheduleSettings(),
      mountedRef.current ? loadUpcoming(false) : Promise.resolve(),
    ]);
    return Boolean(readTiming(verified)) && !getSharedScheduleState().stale;
  }, [loadUpcoming]);

  const confirmTimingRestore = useTimingRestore();
  const handleResetSetting = useCallback(
    (setting: SettingItemView) => {
      if (isTimingKey(setting.key)) {
        const startGen = settingEditGenRef.current[setting.key];
        confirmTimingRestore({
          item: setting,
          expected: currentTiming,
          stillCurrent: () => mountedRef.current && settingEditGenRef.current[setting.key] === startGen,
          refreshView: () => mountedRef.current ? loadUpcoming(false) : Promise.resolve(),
          onCommitted: () => {
            setDirtyDrafts(prev => {
              const next = { ...prev };
              delete next[setting.key];
              return next;
            });
          },
        });
        return;
      }
      if (busy || inFlightWritesRef.current > 0 || hasActiveScheduleWrites()) {
        pushToast('当前有日程设置正在保存，请稍后再恢复默认', 'warn');
        return;
      }
      openConfirm({
        title: `恢复默认设置 ${setting.key}？`,
        description: `将清除自定义值并恢复为 ${JSON.stringify(setting.default)}。`,
        confirmLabel: '确认恢复',
        danger: Boolean(setting.confirm),
        onConfirm: async () => {
          if (!mountedRef.current || inFlightWritesRef.current > 0 || hasActiveScheduleWrites()) {
            pushToast('已有日程设置写入正在进行，请稍后重试', 'warn');
            return;
          }
          const startGen = settingEditGenRef.current[setting.key] ?? 0;
          inFlightWritesRef.current += 1;
          beginScheduleWrite();
          try {
            await resetSettingValue(setting.key, Boolean(setting.confirm));
            pushToast(`已恢复默认：${setting.key}`, 'success');
            if (mountedRef.current && (settingEditGenRef.current[setting.key] ?? 0) === startGen) {
              setDirtyDrafts((prev) => {
                if (!Object.prototype.hasOwnProperty.call(prev, setting.key)) return prev;
                const next = { ...prev };
                delete next[setting.key];
                return next;
              });
            }
            await verifyLiveScheduleBaseline();
          } catch (err) {
            pushToast(formatErrorMessage(err, '恢复默认设置失败'), 'danger');
            const isDefinitiveClientReject =
              err instanceof ApiRequestError && err.status >= 400 && err.status < 500;
            if (!isDefinitiveClientReject) {
              await verifyLiveScheduleBaseline();
            }
          } finally {
            inFlightWritesRef.current = Math.max(0, inFlightWritesRef.current - 1);
            finishScheduleWrite();
          }
        },
      });
    },
    [busy, confirmTimingRestore, currentTiming, loadUpcoming, openConfirm, pushToast, verifyLiveScheduleBaseline],
  );

  const submitSchedule = useCallback(async (baseline: Timing | null) => {
    if (busy || hasActiveScheduleWrites() || dirtySettings.length === 0 || hasScheduleValidationErrors) return;

    const session = getSessionRevision();
    const changes = dirtySettings.map(setting => ({
      setting,
      value: parseSettingDraftForSave(setting, dirtyDrafts[setting.key]),
      generation: settingEditGenRef.current[setting.key] ?? 0,
    }));
    const touchesBackup = changes.some(c => c.setting.key === 'backup.time');
    const saved: typeof changes = [];
    const settledTiming: typeof changes = [];
    const failures: string[] = [];
    let timingNeedsReadback = false;
    const current = ({ setting, generation }: typeof changes[number]) =>
      (settingEditGenRef.current[setting.key] ?? 0) === generation;

    inFlightWritesRef.current += 1;
    beginScheduleWrite();
    if (touchesBackup) beginExternalBackupTimeSave();
    setBusy(true);
    try {
      if (getSharedScheduleState().stale || (timingDirty && (!baseline || !currentTiming))) {
        const fresh = readTiming(await refreshSharedScheduleSettings());
        if (mountedRef.current && session === getSessionRevision()) {
          pushToast(fresh ? '请核对刷新后的日程设置再保存' : '尚无法核对日程时间，请刷新后重试', 'warn');
        }
        return;
      }
      const timing = changes.filter(c => isTimingKey(c.setting.key));
      if (timing.length && baseline) {
        const result = await saveTiming(proposedTiming, baseline);
        if (session !== getSessionRevision()) return;
        if (result.state === 'committed') {
          saved.push(...timing);
          if (mountedRef.current) {
            setTimingBase({ ...baseline, ...proposedTiming });
            setTimingConflict(false);
          }
        } else if (result.state === 'conflict') {
          if (mountedRef.current) setTimingConflict(true);
          failures.push('日程时间已在别处更改，草稿已保留');
        } else {
          timingNeedsReadback = result.state === 'uncertain';
          const outcome = result.state === 'refused' ? '保存被拒绝' : '结果未确认';
          failures.push(`日程时间${outcome}：${formatErrorMessage(result.error)}`);
        }
      }
      for (const item of changes) {
        if (!mountedRef.current || session !== getSessionRevision()) break;
        const { setting, value } = item;
        if (isTimingKey(setting.key) || !current(item)) continue;
        try {
          await saveSettingValue(setting.key, value, Boolean(setting.confirm));
          saved.push(item);
        } catch (error) {
          const outcome = isWriteRefusal(error) ? '保存被拒绝' : '结果未确认';
          failures.push(`${setting.key} ${outcome}：${formatErrorMessage(error)}`);
        }
      }

      // Read back even after losing the response or leaving the page. Never replay a write.
      if (session !== getSessionRevision()) return;
      const verified = await verifyLiveScheduleBaseline();
      if (!mountedRef.current || session !== getSessionRevision()) return;
      if (!verified) failures.push('刷新失败，请刷新核对后再操作');
      if (timingNeedsReadback && verified) {
        const current = readTiming(getSharedScheduleState().settings);
        const matched = current
          ? timing.filter(({ setting, value }) =>
              isTimingKey(setting.key) && current[setting.key] === value)
          : [];
        if (matched.length) {
          settledTiming.push(...matched);
        }
      }
      if (saved.length || settledTiming.length) {
        setDirtyDrafts(prev => {
          const next = { ...prev };
          for (const item of [...saved, ...settledTiming]) {
            if (current(item)) delete next[item.setting.key];
          }
          return next;
        });
      }
      const summary = saved.length ? [`已保存 ${saved.length} 项日程设置`] : [];
      pushToast([...summary, ...failures].join('。'), failures.length ? 'danger' : 'success');
    } finally {
      inFlightWritesRef.current -= 1;
      if (touchesBackup) finishExternalBackupTimeSave();
      finishScheduleWrite();
      if (mountedRef.current) setBusy(false);
    }
  }, [busy, currentTiming, dirtyDrafts, dirtySettings, hasScheduleValidationErrors, proposedTiming,
    pushToast, timingDirty, verifyLiveScheduleBaseline]);

  const handleSaveScheduleSettings = useCallback(() => {
    if (!timingDirty || !timingConflict) return submitSchedule(timingBase);
    if (!review || !currentTiming) {
      pushToast('请刷新并核对最新的三个日程时间', 'warn');
      return;
    }
    const session = getSessionRevision();
    const version = editVersion.current;
    const readGen = getSettingsWriteGen();
    openConfirm({
      title: '确认日程时间变更',
      description: review,
      confirmLabel: '确认并保存',
      onConfirm: () => {
        if (session !== getSessionRevision()) return;
        if (!mountedRef.current || readGen !== getSettingsWriteGen() || version !== editVersion.current ||
            getSharedScheduleState().stale) {
          pushToast('草稿或日程已变化，请重新核对', 'warn');
          return;
        }
        return submitSchedule(currentTiming);
      },
    });
  }, [timingDirty, timingBase, timingConflict, currentTiming, review, submitSchedule, openConfirm, pushToast]);

  const handleDiscardScheduleSettings = useCallback(() => {
    editVersion.current += 1;
    for (const s of dirtySettings) {
      settingEditGenRef.current[s.key] = (settingEditGenRef.current[s.key] ?? 0) + 1;
    }
    setDirtyDrafts({});
    pushToast('已放弃未保存的日程设置改动', 'info');
  }, [dirtySettings, pushToast]);

  // Publish the latest inputs before the next keyboard event can invoke Save.
  React.useLayoutEffect(() => {
    if (tab !== 'upcoming' || dirtySettings.length === 0) {
      setDirtyEntry(null);
      return;
    }
    setDirtyEntry({
      count: dirtySettings.length,
      revision: dirtyDrafts,
      label: `日程设置：${dirtySettings.length} 项未保存更改`,
      hasValidationErrors: hasScheduleValidationErrors,
      onSave: handleSaveScheduleSettings,
      onDiscard: handleDiscardScheduleSettings,
    });
  }, [
    tab,
    dirtySettings.length,
    dirtyDrafts,
    hasScheduleValidationErrors,
    handleSaveScheduleSettings,
    handleDiscardScheduleSettings,
    setDirtyEntry,
  ]);

  return (
    <div className="space-y-4">
      <PageHeader
        title="日程与任务"
        description="统一查看与控制系统定时任务、管理员提醒、会话潜水/冒泡计时器及后台任务运行日志。"
        badge={<Badge tone="neutral">时区：{timeZone?.label || '—'}</Badge>}
        actions={
          <div className="flex items-center gap-2">
            <Button
              size="sm"
              variant="secondary"
              disabled={loading || runsLoading}
              onClick={() => {
                void loadUpcoming();
                if (tab === 'runs') void loadRuns({ task: taskFilter || undefined });
              }}
            >
              <RefreshCw className={`h-3.5 w-3.5 ${loading || runsLoading ? 'animate-spin' : ''}`} />
              刷新
            </Button>
            {tab === 'upcoming' && (
              <Button
                size="sm"
                variant="primary"
                onClick={() => {
                  createGenRef.current += 1;
                  setCreateOpen((v) => !v);
                }}
              >
                <Plus className="h-3.5 w-3.5" />
                新建提醒
              </Button>
            )}
          </div>
        }
      />

      <Tabs
        tabs={[
          { id: 'upcoming', label: '即将执行与提醒' },
          { id: 'runs', label: '任务运行历史' },
        ]}
        active={tab}
        onChange={(id) => setActiveTab('schedule', id)}
      />

      {loadNotice && (
        <Callout tone="warn" role="status" compact>
          {loadNotice}
        </Callout>
      )}

      {timingConflict && timingDirty && !busy && (
        <Callout tone="warn" role="alert">
          {review ? `日程时间冲突。${review}再次保存前需要确认。` : '日程时间冲突。请刷新后再核对草稿。'}
        </Callout>
      )}

      {tab === 'upcoming' ? (
        <UpcomingScheduleTab
          loading={loading}
          busy={busy || decisionSaving}
          setBusy={setBusy}
          entries={entries.filter(entry => !settledDecisions.has(entry.id))}
          history={history}
          timeZone={timeZone}
          conversations={conversations}
          scheduleSettings={scheduleSettings}
          dirtyDrafts={dirtyDrafts}
          onDraftChange={handleDraftChange}
          onResetSetting={handleResetSetting}
          createOpen={createOpen}
          setCreateOpen={setCreateOpen}
          createGenRef={createGenRef}
          mountedRef={mountedRef}
          onRefreshUpcoming={loadUpcoming}
        />
      ) : (
        <TaskRunsTab
          busy={busy}
          tasks={tasks}
          legacyTasks={legacyTasks}
          taskFilter={taskFilter}
          setTaskFilter={setTaskFilter}
          runs={runs}
          runsLoading={runsLoading}
          nextBefore={nextBefore}
          timeZone={timeZone}
          followedRun={followedRun}
          onSelectRunLog={handleSelectRunLog}
          onQuickRunTask={handleQuickRunTask}
          taskFilterRef={taskFilterRef}
          onLoadRuns={loadRuns}
          onRefreshUpcoming={loadUpcoming}
        />
      )}
    </div>
  );
};
