import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getSessionRevision } from '../../api/client';
import { undoAction, undoNotice, undoReceipt, sameRestore, undoFailure } from './personaUndo';
import { Check, PauseCircle, Play, RefreshCw, RotateCcw, ShieldAlert, X } from 'lucide-react';
import {
  approvePersonaSuggestion,
  fetchPersonaSuggestions,
  PersonaAutoRules,
  PersonaEditMode,
  PersonaSuggestion,
  PersonaSuggestionSummary,
  recoverPersonaSuggestion,
  rejectPersonaSuggestion,
  undoPersonaSuggestion,
  updatePersonaAutoRules,
} from '../../api/persona';
import {
  Badge,
  BadgeTone,
  Button,
  Callout,
  Card,
  CardHeader,
  Select,
  Switch,
  TextInput,
} from '../../components/Primitives';
import { useConsole, usePageEditor } from '../../stores/consoleStore';

const EVOLVING_PART_OPTIONS: Array<{ id: string; label: string }> = [
  { id: 'notes', label: 'notes（笔记与观察）' },
  { id: 'core', label: 'core（核心【自我补充】段）' },
  { id: 'compact', label: 'compact（轻量唤醒摘要）' },
  { id: 'names', label: 'names（唤醒昵称）' },
  { id: 'traits', label: 'traits（主动度）' },
];

const ORIGINS = { manual: '人工批准', auto: '自动应用', narrowed: '收窄后自动应用' };

const STATUS_META: Record<string, { label: string; tone: BadgeTone }> = {
  pending: { label: '待审核', tone: 'warn' },
  verifying: { label: '校验中', tone: 'neutral' },
  applied: { label: '已应用', tone: 'success' },
  approved: { label: '已应用', tone: 'success' },
  rejected: { label: '已拒绝', tone: 'neutral' },
  reverted: { label: '已撤销', tone: 'danger' },
  'revert-failed': { label: '校验未通过，回滚失败', tone: 'danger' },
};

interface RulesDraft {
  editMode: PersonaEditMode;
  parts: string[];
  perWeek: number;
  monthlyDriftPause: boolean;
  notify: boolean;
}

function draftFromSummary(summary: PersonaSuggestionSummary): RulesDraft {
  const editMode: PersonaEditMode = summary.editMode === 'manual' ? 'manual' : 'auto';
  return {
    editMode,
    parts: summary.autoRules.parts.length > 0 ? [...summary.autoRules.parts] : ['notes'],
    perWeek: summary.autoRules.perWeek ?? 3,
    monthlyDriftPause: summary.autoRules.monthlyDriftPause !== false,
    notify: Boolean(summary.autoRules.notify),
  };
}

function draftsEqual(a: RulesDraft, b: RulesDraft): boolean {
  if (
    a.editMode !== b.editMode ||
    a.perWeek !== b.perWeek ||
    a.monthlyDriftPause !== b.monthlyDriftPause ||
    a.notify !== b.notify ||
    a.parts.length !== b.parts.length
  ) {
    return false;
  }
  const bSet = new Set(b.parts);
  return a.parts.every((part) => bSet.has(part));
}

export const PersonaSuggestionsTab: React.FC = () => {
  const { openConfirm, pushToast, setDirtyEntry } = useConsole();
  const [loading, setLoading] = useState(true);
  const [savingRules, setSavingRules] = useState(false);
  usePageEditor(savingRules);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [personas, setPersonas] = useState<PersonaSuggestionSummary[]>([]);
  const [suggestions, setSuggestions] = useState<PersonaSuggestion[]>([]);
  const [selectedPersonaId, setSelectedPersonaId] = useState<string>('');
  const [statusFilter, setStatusFilter] = useState<string>('all');
  const [draftOverrides, setDraftOverrides] = useState<Record<string, RulesDraft>>({});

  const revision = useRef(0);
  const publishing = useRef(false);
  const [undoBusy, setUndoBusy] = useState(false);
  const [outcome, setOutcome] = useState('');

  const loadData = useCallback(async () => {
    const read = ++revision.current;
    const session = getSessionRevision();
    const current = () => read === revision.current && session === getSessionRevision();
    setLoading(true);
    setOutcome('');
    try {
      const res = await fetchPersonaSuggestions();
      if (!current()) return null;
      const nextPersonas = res.personas ?? [];
      const nextItems = res.suggestions ?? [];
      setLoadError(null);
      setPersonas(nextPersonas);
      setSuggestions(nextItems);
      setSelectedPersonaId(prev => {
        if (prev && (nextPersonas.some(p => p.id === prev) || nextItems.some(s => s.personaId === prev))) return prev;
        return nextPersonas[0]?.id ?? nextItems[0]?.personaId ?? '';
      });
      return nextItems;
    } catch (err) {
      if (!current()) return null;
      setLoadError(err instanceof Error ? err.message : String(err));
      return false;
    } finally {
      if (read === revision.current) setLoading(false);
    }
  }, []);

  const invalidate = useCallback(() => { revision.current++; }, []);

  const changeSelection = (update: () => void) => {
    invalidate();
    setLoading(false);
    setOutcome('');
    update();
  };

  const deleted = useMemo(() => {
    const former = new Map<string, string>();
    for (const s of suggestions) {
      if (!personas.some(p => p.id === s.personaId)) former.set(s.personaId, s.personaName);
    }
    return Array.from(former);
  }, [suggestions, personas]);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadData();
      }
    });
    return () => {
      cancelled = true;
      invalidate();
    };
  }, [invalidate, loadData]);

  const activePersona = useMemo(
    () => personas.find((p) => p.id === selectedPersonaId) ?? null,
    [personas, selectedPersonaId],
  );

  const draft = useMemo(() => {
    if (!activePersona) return null;
    return draftOverrides[activePersona.id] ?? draftFromSummary(activePersona);
  }, [activePersona, draftOverrides]);

  const setDraft = useCallback(
    (next: RulesDraft) => {
      if (!activePersona) return;
      const baseline = draftFromSummary(activePersona);
      setDraftOverrides((prev) => {
        if (draftsEqual(next, baseline)) {
          if (!(activePersona.id in prev)) return prev;
          const rest = { ...prev };
          delete rest[activePersona.id];
          return rest;
        }
        return { ...prev, [activePersona.id]: next };
      });
    },
    [activePersona],
  );

  const dirtyPersonaIds = useMemo(
    () =>
      Object.entries(draftOverrides)
        .filter(([id, d]) => {
          const summary = personas.find((p) => p.id === id);
          return summary ? !draftsEqual(d, draftFromSummary(summary)) : false;
        })
        .map(([id]) => id),
    [draftOverrides, personas],
  );

  const handleSaveAllDirty = useCallback(async () => {
    if (savingRules || dirtyPersonaIds.length === 0) return;
    setSavingRules(true);
    try {
      for (const id of dirtyPersonaIds) {
        const d = draftOverrides[id];
        if (!d) continue;
        const autoRules: PersonaAutoRules = {
          parts: d.parts,
          perWeek: Math.max(0, Math.min(20, Math.round(d.perWeek ?? 3))),
          monthlyDriftPause: d.monthlyDriftPause,
          notify: d.notify,
        };
        await updatePersonaAutoRules({
          id,
          editMode: d.editMode,
          autoRules,
        });
      }
      setDraftOverrides({});
      pushToast('已保存人设自改策略', 'success');
      await loadData();
    } catch (err) {
      pushToast(`保存策略失败：${err instanceof Error ? err.message : String(err)}`, 'danger');
    } finally {
      setSavingRules(false);
    }
  }, [dirtyPersonaIds, draftOverrides, loadData, pushToast, savingRules]);

  const handleDiscardDirty = useCallback(() => {
    setDraftOverrides({});
  }, []);

  useEffect(() => {
    if (dirtyPersonaIds.length > 0) {
      setDirtyEntry({
        count: dirtyPersonaIds.length,
        label: '人设自改策略',
        onSave: handleSaveAllDirty,
        onDiscard: handleDiscardDirty,
      });
    } else {
      setDirtyEntry(null);
    }
  }, [dirtyPersonaIds.length, handleDiscardDirty, handleSaveAllDirty, setDirtyEntry]);

  useEffect(() => {
    return () => setDirtyEntry(null);
  }, [setDirtyEntry]);

  const filteredSuggestions = useMemo(() => {
    return suggestions.filter((item) => {
      if (selectedPersonaId && item.personaId !== selectedPersonaId) return false;
      if (statusFilter !== 'all' && item.status !== statusFilter) return false;
      return true;
    });
  }, [selectedPersonaId, statusFilter, suggestions]);

  const togglePart = (partId: string) => {
    if (!draft) return;
    const exists = draft.parts.includes(partId);
    const nextParts = exists
      ? draft.parts.filter((p) => p !== partId)
      : [...draft.parts, partId];
    if (nextParts.length === 0) {
      pushToast('至少保留一个允许自动建议的段落', 'warn');
      return;
    }
    setDraft({ ...draft, parts: nextParts });
  };

  const handleSaveRules = async (resume = false) => {
    if (!activePersona || !draft || savingRules) return;
    setSavingRules(true);
    try {
      const autoRules: PersonaAutoRules = {
        parts: draft.parts,
        perWeek: Math.max(0, Math.min(20, Math.round(draft.perWeek ?? 3))),
        monthlyDriftPause: draft.monthlyDriftPause,
        notify: draft.notify,
      };
      await updatePersonaAutoRules({
        id: activePersona.id,
        editMode: draft.editMode,
        autoRules,
        ...(resume ? { resume: true } : {}),
      });
      setDraftOverrides((prev) => {
        const next = { ...prev };
        delete next[activePersona.id];
        return next;
      });
      pushToast(resume ? '已恢复自动更新并保存策略' : '已保存人设自改策略', 'success');
      await loadData();
    } catch (err) {
      pushToast(`保存策略失败：${err instanceof Error ? err.message : String(err)}`, 'danger');
    } finally {
      setSavingRules(false);
    }
  };

  const handleApprove = (item: PersonaSuggestion) => {
    openConfirm({
      title: '批准并应用人设建议？',
      description: `将为「${item.personaName}」的 ${item.part} 创建新版本并立即生效。`,
      confirmLabel: '批准并应用',
      onConfirm: async () => {
        const res = await approvePersonaSuggestion(item.id);
        pushToast(`已应用建议至 v${res.activeVersion}`, 'success');
        await loadData();
      },
    });
  };

  const handleReject = (item: PersonaSuggestion) => {
    openConfirm({
      title: '拒绝此人设建议？',
      description: `将把「${item.personaName}」针对 ${item.part} 的修改建议标记为已拒绝。`,
      confirmLabel: '确认拒绝',
      danger: true,
      onConfirm: async () => {
        await rejectPersonaSuggestion(item.id, '控制台手动拒绝');
        pushToast('已拒绝该人设建议', 'info');
        await loadData();
      },
    });
  };

  const handleRecovery = (item: PersonaSuggestion) => {
    const recoveryId = item.recoveryId;
    if (item.status !== 'verifying' || !recoveryId || loadError || publishing.current) return;
    const view = revision.current;
    const session = getSessionRevision();
    const current = () => view === revision.current && session === getSessionRevision();
    openConfirm({
      title: '核对自动应用？',
      description: `核对「${item.personaName}」的写入凭据。若已有结果，将核实校验记录。若尚未写入，将终止本次校验并转入人工审核。不会重复应用。`,
      confirmLabel: '确认核对',
      onConfirm: async () => {
        if (publishing.current || !current()) return;
        publishing.current = true;
        setUndoBusy(true);
        setOutcome('');
        try {
          let message = '自动应用结果未确认，请检查最新记录。';
          try {
            const result = await recoverPersonaSuggestion(item.id, recoveryId);
            if (result.ok && result.id === item.id) {
              if (result.status === 'applied') message = '已核实自动应用。';
              if (result.status === 'pending') message = '已转入人工审核。';
              if (result.status === 'reverted') message = '校验未通过，候选版本未启用。';
            }
          } catch (error) {
            message = error instanceof Error ? `核对未确认，${error.message}` : message;
          }
          if (!current()) return;
          const refreshed = await loadData();
          if (refreshed === null || session !== getSessionRevision()) return;
          setOutcome(refreshed ? message : message + '刷新失败，当前状态未知。');
        } finally {
          publishing.current = false;
          setUndoBusy(false);
        }
      },
    });
  };

  const handleUndo = (item: PersonaSuggestion) => {
    const action = undoAction(item);
    if (!action || loadError || publishing.current) return;
    const view = revision.current;
    const session = getSessionRevision();
    const current = () => view === revision.current && session === getSessionRevision();
    openConfirm({
      title: action.label === '撤销' ? '撤销已应用的版本修改？' : '核实上次撤销？',
      description: action.description,
      confirmLabel: '一键撤销',
      danger: true,
      onConfirm: async () => {
        if (publishing.current || !current()) return;
        publishing.current = true;
        setUndoBusy(true);
        setOutcome('');
        try {
          let confirmed = false;
          let problem: string;
          try {
            const result = await undoPersonaSuggestion(item.id, action.applicationId);
            if (!current()) return;
            confirmed = undoReceipt(item, result);
            problem = '撤销回复与所选应用记录不符，结果未知。';
            if (confirmed) {
              // Keep the historical fact visible even if the follow-up read fails.
              setSuggestions(rows => rows.map(s => s.id === item.id && s.applicationId === item.applicationId
                ? { ...result.suggestion, undoState: 'settled', currentVersion: result.activeVersion } : s));
            }
          } catch (error) {
            if (!current()) return;
            problem = undoFailure(error);
          }
          const refreshed = await loadData();
          if (refreshed === null || session !== getSessionRevision()) return;
          const recovered = refreshed && refreshed.some(s => s.undoState === 'settled' && sameRestore(item, s));
          if (confirmed && !refreshed) {
            setOutcome(`撤销已确认，恢复至 v${item.previousActiveVersion}。刷新失败，当前版本未知。`);
          } else if (confirmed || recovered) {
            setOutcome(`已核实「${item.personaName}」的撤销，当时恢复至 v${item.previousActiveVersion}。`);
          } else {
            setOutcome(problem);
          }
        } finally {
          publishing.current = false;
          setUndoBusy(false);
        }
      },
    });
  };

  const pendingCount = suggestions.filter((s) => s.status === 'pending').length;
  const isPaused = Boolean(activePersona?.autoPaused?.paused);

  return (
    <div className="space-y-4">
      <Card>
        <CardHeader
          title={
            <span className="flex items-center gap-2">
              <span>人设自改策略与队列</span>
              {pendingCount > 0 && <Badge tone="warn">待审 {pendingCount}</Badge>}
            </span>
          }
          subtitle="仅允许修改非锁定段落与 core【自我补充】段；name、basicIdentity、ruleSet 与 failureLine 在所有模式下均锁定。"
          actions={
            <div className="flex flex-wrap items-center gap-2">
              <label htmlFor="suggestion-persona-filter" className="sr-only">
                按人设筛选
              </label>
              <div className="shrink-0">
                <Select
                  id="suggestion-persona-filter"
                  aria-label="按人设筛选"
                  controlSize="sm"
                  value={selectedPersonaId}
                  onChange={(e) => changeSelection(() => setSelectedPersonaId(e.target.value))}
                >
                  {personas.length === 0 && deleted.length === 0 ? (
                    <option value="">暂无人设</option>
                  ) : (
                    personas.map((p) => (
                      <option key={p.id} value={p.id}>
                        {p.name} ({loadError ? '版本未知' : `v${p.activeVersion ?? '-'}`})
                      </option>
                    ))
                  )}
                  {deleted.map(([id, name]) => <option key={id} value={id}>{name} (已删除)</option>)}
                </Select>
              </div>

              <label htmlFor="suggestion-status-filter" className="sr-only">
                按状态筛选
              </label>
              <div className="shrink-0">
                <Select
                  id="suggestion-status-filter"
                  aria-label="按状态筛选"
                  controlSize="sm"
                  disabled={loading}
                  value={statusFilter}
                  onChange={(e) => changeSelection(() => setStatusFilter(e.target.value))}
                >
                  <option value="all">全部状态</option>
                  <option value="pending">待审核</option>
                  <option value="verifying">校验中</option>
                  <option value="applied">已应用（自动）</option>
                  <option value="approved">已应用（人工）</option>
                  <option value="rejected">已拒绝</option>
                  <option value="reverted">已撤销或回滚</option>
                  <option value="revert-failed">校验未通过，回滚失败</option>
                </Select>
              </div>

              <Button
                size="sm"
                variant="secondary"
                disabled={loading || undoBusy}
                onClick={() => void loadData()}
              >
                <RefreshCw className={`h-3.5 w-3.5 ${loading ? 'animate-spin' : ''}`} aria-hidden={true} />
                <span>刷新</span>
              </Button>
            </div>
          }
        />

        {outcome && <p role="status" className="m-4 text-compact">{outcome}</p>}
        {loadError && (
          <Callout tone="danger" role="alert" compact className="m-4">
            加载失败：{loadError}
          </Callout>
        )}

        {activePersona && draft && (
          <div className="space-y-4 p-4">
            <div className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-hairline bg-subtle/40 px-3 py-2.5">
              <div className="flex flex-wrap items-center gap-2 text-compact">
                <span className="font-semibold text-fg">
                  {activePersona.name}
                </span>
                <Badge tone="neutral">{loadError ? '版本未知' : `v${activePersona.activeVersion ?? '-'}`}</Badge>
                <Badge tone={draft.editMode === 'auto' ? 'accent' : 'neutral'}>
                  {draft.editMode === 'auto' ? '自动模式 (auto)' : '人工审核 (manual)'}
                </Badge>
                {isPaused ? (
                  <Badge tone="danger">
                    <PauseCircle className="h-3 w-3" aria-hidden={true} />
                    <span>自动已暂停</span>
                  </Badge>
                ) : (
                  <Badge tone="success">运行正常</Badge>
                )}
              </div>
              <div className="flex flex-wrap items-center gap-3 text-compact tabular-nums text-fg-secondary">
                <span>
                  本周自动：{activePersona.weeklyUsed} / {activePersona.autoRules.perWeek}
                </span>
                <span>30天漂移：{activePersona.monthlyDriftPercent}% / 15%</span>
              </div>
            </div>

            {isPaused && (
              <Callout
                tone="warn"
                role="status"
                compact
                icon={<ShieldAlert className="h-4 w-4" aria-hidden={true} />}
                actions={
                  <Button
                    size="sm"
                    variant="primary"
                    disabled={savingRules}
                    onClick={() => void handleSaveRules(true)}
                  >
                    <Play className="h-3.5 w-3.5" aria-hidden={true} />
                    <span>恢复自动</span>
                  </Button>
                }
              >
                自动修改已暂停：
                {activePersona.autoPaused?.detail ||
                  activePersona.autoPaused?.reason ||
                  '触发周期或漂移阈值'}
              </Callout>
            )}

            <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-4">
              <div className="space-y-1.5">
                <label
                  htmlFor="auto-rules-edit-mode"
                  className="block text-compact font-medium text-fg"
                >
                  自改模式 (editMode)
                </label>
                <Select
                  id="auto-rules-edit-mode"
                  value={draft.editMode}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      editMode: e.target.value === 'manual' ? 'manual' : 'auto',
                    })
                  }
                >
                  <option value="auto">auto（独立校验 + 忠实度门禁通过后生效）</option>
                  <option value="manual">manual（进入待审队列，人工批准后生效）</option>
                </Select>
              </div>

              <div className="space-y-1.5">
                <label
                  htmlFor="auto-rules-per-week"
                  className="block text-compact font-medium text-fg"
                >
                  每周自动次数上限
                </label>
                <TextInput
                  id="auto-rules-per-week"
                  type="number"
                  min={0}
                  max={20}
                  value={draft.perWeek}
                  onChange={(e) => {
                    const parsed = Number.parseInt(e.target.value, 10);
                    setDraft({
                      ...draft,
                      perWeek: Number.isNaN(parsed) ? 0 : Math.max(0, Math.min(20, parsed)),
                    });
                  }}
                  className="tabular-nums"
                />
              </div>

              <div className="flex items-center justify-between gap-3 rounded-md border border-hairline px-3 py-2">
                <label
                  htmlFor="auto-rules-drift-pause"
                  className="text-compact font-medium text-fg"
                >
                  30天15%漂移自动暂停
                </label>
                <Switch
                  id="auto-rules-drift-pause"
                  label="30天15%漂移自动暂停"
                  checked={draft.monthlyDriftPause}
                  onChange={(checked) => setDraft({ ...draft, monthlyDriftPause: checked })}
                />
              </div>

              <div className="flex items-center justify-between gap-3 rounded-md border border-hairline px-3 py-2">
                <label
                  htmlFor="auto-rules-notify"
                  className="text-compact font-medium text-fg"
                >
                  自动修改后私信通知主人
                </label>
                <Switch
                  id="auto-rules-notify"
                  label="自动修改后私信通知主人"
                  checked={draft.notify}
                  onChange={(checked) => setDraft({ ...draft, notify: checked })}
                />
              </div>
            </div>

            <div className="flex flex-wrap items-center justify-between gap-3 border-t border-hairline pt-3">
              <div className="flex flex-wrap items-center gap-4">
                <span className="text-compact font-medium text-fg-secondary">
                  允许段落：
                </span>
                {EVOLVING_PART_OPTIONS.map((opt) => (
                  <label
                    key={opt.id}
                    className="inline-flex items-center gap-1.5 text-compact text-fg"
                  >
                    <input
                      type="checkbox"
                      checked={draft.parts.includes(opt.id)}
                      onChange={() => togglePart(opt.id)}
                    />
                    <span>{opt.label}</span>
                  </label>
                ))}
              </div>

              <Button
                size="sm"
                variant="primary"
                disabled={savingRules}
                onClick={() => void handleSaveRules(false)}
              >
                {savingRules ? '保存中…' : '保存自改策略'}
              </Button>
            </div>
          </div>
        )}
      </Card>

      <Card>
        <CardHeader
          title="人设自改建议列表"
          subtitle={`共 ${filteredSuggestions.length} 条记录`}
        />
        {loading ? (
          <div className="p-6 text-center text-compact text-fg-muted">
            正在加载人设建议…
          </div>
        ) : filteredSuggestions.length === 0 ? (
          <div className="p-6 text-center text-compact text-fg-muted">
            暂无符合条件的人设自改建议。
          </div>
        ) : (
          <ul className="divide-y divide-hairline">
            {filteredSuggestions.map((item) => {
              const statusMeta = item.status === 'reverted' && item.resolvedBy === 'faithfulness'
                ? { label: '校验未通过，已回滚', tone: 'warn' as const }
                : item.status === 'reverted' && item.undoState === 'unknown'
                  ? { label: '撤销未核实', tone: 'warn' as const }
                  : STATUS_META[item.status] ?? {
                label: item.status,
                tone: 'neutral' as BadgeTone,
              };
              const action = !loadError && undoAction(item);
              const notice = undoNotice(item, Boolean(loadError));
              return (
                <li key={item.id} className="space-y-2.5 p-4">
                  <div className="flex flex-wrap items-start justify-between gap-2">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-compact font-semibold text-fg">
                        {item.personaName}
                      </span>
                      <Badge tone="neutral">{item.part}</Badge>
                      <Badge tone={item.mode === 'auto' ? 'accent' : 'neutral'}>
                        {item.mode}
                      </Badge>
                      <Badge tone={statusMeta.tone}>{statusMeta.label}</Badge>
                      {item.applicationOrigin && <Badge tone="neutral">{ORIGINS[item.applicationOrigin]}</Badge>}
                      {item.appliedVersion ? (
                        <Badge tone="success">v{item.appliedVersion}</Badge>
                      ) : null}
                      <span className="font-mono text-micro text-fg-muted">
                        {item.id}
                      </span>
                    </div>

                    <div className="flex flex-wrap items-center gap-2">
                      {item.status === 'pending' && (
                        <>
                          <Button
                            size="sm"
                            variant="primary"
                            onClick={() => handleApprove(item)}
                          >
                            <Check className="h-3.5 w-3.5" aria-hidden={true} />
                            <span>批准</span>
                          </Button>
                          <Button
                            size="sm"
                            variant="danger"
                            onClick={() => handleReject(item)}
                          >
                            <X className="h-3.5 w-3.5" aria-hidden={true} />
                            <span>拒绝</span>
                          </Button>
                        </>
                      )}
                      {!loadError && item.status === 'verifying' && item.recoveryId && (
                        <Button
                          size="sm"
                          variant="secondary"
                          disabled={undoBusy || savingRules}
                          onClick={() => handleRecovery(item)}
                        >
                          核对自动应用
                        </Button>
                      )}
                      {action && (
                        <Button
                          size="sm"
                          variant="secondary"
                          disabled={undoBusy || savingRules}
                          onClick={() => handleUndo(item)}
                        >
                          <RotateCcw className="h-3.5 w-3.5" aria-hidden={true} />
                          <span>{action.label}</span>
                        </Button>
                      )}
                    </div>
                  </div>

                  {notice && <p className="text-compact text-fg-secondary">{notice}</p>}
                  <p className="text-compact text-fg-secondary">
                    <span className="font-medium text-fg">依据：</span>
                    {item.reason}
                  </p>

                  <pre className="whitespace-pre-wrap rounded-md border border-hairline bg-subtle/50 p-2.5 font-sans text-compact text-fg">
                    {item.proposedText}
                  </pre>

                  <div className="flex flex-wrap items-center gap-3 text-micro text-fg-muted">
                    <span>证据消息：{item.evidenceMessageIds.join(', ') || '无'}</span>
                    {item.queueReason && <span>入队原因：{item.queueReason}</span>}
                    {item.checkerDecision?.reason && (
                      <span>校验：{item.checkerDecision.reason}</span>
                    )}
                    {item.rejectReason && <span>拒绝原因：{item.rejectReason}</span>}
                    {item.revertedReason && <span>撤销原因：{item.revertedReason}</span>}
                  </div>
                </li>
              );
            })}
          </ul>
        )}
      </Card>
    </div>
  );
};
