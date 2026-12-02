import React, { useCallback, useEffect, useMemo, useState } from 'react';
import { Check, PauseCircle, Play, RefreshCw, RotateCcw, ShieldAlert, X } from 'lucide-react';
import {
  approvePersonaSuggestion,
  fetchPersonaSuggestions,
  PersonaAutoRules,
  PersonaEditMode,
  PersonaSuggestion,
  PersonaSuggestionSummary,
  rejectPersonaSuggestion,
  undoPersonaSuggestion,
  updatePersonaAutoRules,
} from '../../api/persona';
import { Badge, BadgeTone, Button, Card, CardHeader, Switch } from '../../components/Primitives';
import { useConsole } from '../../stores/consoleStore';

const EVOLVING_PART_OPTIONS: Array<{ id: string; label: string }> = [
  { id: 'notes', label: 'notes（笔记与观察）' },
  { id: 'core', label: 'core（核心【自我补充】段）' },
  { id: 'compact', label: 'compact（轻量唤醒摘要）' },
  { id: 'names', label: 'names（唤醒昵称）' },
  { id: 'traits', label: 'traits（主动度）' },
];

const STATUS_META: Record<string, { label: string; tone: BadgeTone }> = {
  pending: { label: '待审核', tone: 'warn' },
  applied: { label: '已应用', tone: 'success' },
  approved: { label: '已应用', tone: 'success' },
  rejected: { label: '已拒绝', tone: 'neutral' },
  reverted: { label: '已撤销', tone: 'danger' },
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
  const [loadError, setLoadError] = useState<string | null>(null);
  const [personas, setPersonas] = useState<PersonaSuggestionSummary[]>([]);
  const [suggestions, setSuggestions] = useState<PersonaSuggestion[]>([]);
  const [selectedPersonaId, setSelectedPersonaId] = useState<string>('');
  const [statusFilter, setStatusFilter] = useState<string>('all');
  const [draftOverrides, setDraftOverrides] = useState<Record<string, RulesDraft>>({});

  const loadData = useCallback(async () => {
    setLoading(true);
    setLoadError(null);
    try {
      const res = await fetchPersonaSuggestions();
      const nextPersonas = res.personas ?? [];
      setPersonas(nextPersonas);
      setSuggestions(res.suggestions ?? []);
      setSelectedPersonaId((prev) => {
        if (prev && nextPersonas.some((p) => p.id === prev)) return prev;
        return nextPersonas[0]?.id ?? '';
      });
    } catch (err) {
      setLoadError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadData();
      }
    });
    return () => {
      cancelled = true;
    };
  }, [loadData]);

  const activePersona = useMemo(
    () => personas.find((p) => p.id === selectedPersonaId) ?? personas[0] ?? null,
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

  const handleUndo = (item: PersonaSuggestion) => {
    openConfirm({
      title: '撤销已应用的版本修改？',
      description: `将把「${item.personaName}」回退到应用该建议前的激活版本。`,
      confirmLabel: '一键撤销',
      danger: true,
      onConfirm: async () => {
        const res = await undoPersonaSuggestion(item.id);
        pushToast(`已撤销并回退至 v${res.activeVersion}`, 'success');
        await loadData();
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
              <select
                id="suggestion-persona-filter"
                aria-label="按人设筛选"
                value={selectedPersonaId}
                onChange={(e) => setSelectedPersonaId(e.target.value)}
                className="h-8 rounded border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2 text-xs text-[var(--text-primary)]"
              >
                {personas.length === 0 ? (
                  <option value="">暂无人设</option>
                ) : (
                  personas.map((p) => (
                    <option key={p.id} value={p.id}>
                      {p.name} (v{p.activeVersion ?? '-'})
                    </option>
                  ))
                )}
              </select>

              <label htmlFor="suggestion-status-filter" className="sr-only">
                按状态筛选
              </label>
              <select
                id="suggestion-status-filter"
                aria-label="按状态筛选"
                value={statusFilter}
                onChange={(e) => setStatusFilter(e.target.value)}
                className="h-8 rounded border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2 text-xs text-[var(--text-primary)]"
              >
                <option value="all">全部状态</option>
                <option value="pending">待审核</option>
                <option value="applied">已应用</option>
                <option value="rejected">已拒绝</option>
                <option value="reverted">已撤销</option>
              </select>

              <Button
                size="sm"
                variant="secondary"
                disabled={loading}
                onClick={() => void loadData()}
              >
                <RefreshCw className="h-3.5 w-3.5" />
                <span>刷新</span>
              </Button>
            </div>
          }
        />

        {loadError && (
          <div
            role="alert"
            className="m-4 rounded border border-[var(--danger)]/40 bg-[var(--danger-soft)] px-3 py-2 text-xs text-[var(--danger)]"
          >
            加载失败：{loadError}
          </div>
        )}

        {activePersona && draft && (
          <div className="space-y-4 p-4">
            <div className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-[var(--border-hairline)] bg-[var(--bg-subtle)]/40 px-3 py-2.5">
              <div className="flex flex-wrap items-center gap-2 text-xs">
                <span className="font-semibold text-[var(--text-primary)]">
                  {activePersona.name}
                </span>
                <Badge tone="neutral">v{activePersona.activeVersion ?? '-'}</Badge>
                <Badge tone={draft.editMode === 'auto' ? 'accent' : 'neutral'}>
                  {draft.editMode === 'auto' ? '自动模式 (auto)' : '人工审核 (manual)'}
                </Badge>
                {isPaused ? (
                  <Badge tone="danger">
                    <PauseCircle className="h-3 w-3" />
                    <span>自动已暂停</span>
                  </Badge>
                ) : (
                  <Badge tone="success">运行正常</Badge>
                )}
              </div>
              <div className="flex flex-wrap items-center gap-3 text-xs text-[var(--text-secondary)]">
                <span>
                  本周自动：{activePersona.weeklyUsed} / {activePersona.autoRules.perWeek}
                </span>
                <span>30天漂移：{activePersona.monthlyDriftPercent}% / 15%</span>
              </div>
            </div>

            {isPaused && (
              <div
                role="status"
                className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-amber-300 bg-[var(--warn-soft)] px-3 py-2 text-xs text-[var(--warn)] dark:border-amber-900"
              >
                <div className="flex items-center gap-2">
                  <ShieldAlert className="h-4 w-4 shrink-0" />
                  <span>
                    自动修改已暂停：
                    {activePersona.autoPaused?.detail ||
                      activePersona.autoPaused?.reason ||
                      '触发周期或漂移阈值'}
                  </span>
                </div>
                <Button
                  size="sm"
                  variant="primary"
                  disabled={savingRules}
                  onClick={() => void handleSaveRules(true)}
                >
                  <Play className="h-3.5 w-3.5" />
                  <span>恢复自动</span>
                </Button>
              </div>
            )}

            <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-4">
              <div className="space-y-1.5">
                <label
                  htmlFor="auto-rules-edit-mode"
                  className="block text-xs font-medium text-[var(--text-primary)]"
                >
                  自改模式 (editMode)
                </label>
                <select
                  id="auto-rules-edit-mode"
                  value={draft.editMode}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      editMode: e.target.value === 'manual' ? 'manual' : 'auto',
                    })
                  }
                  className="h-8 w-full rounded border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2 text-xs text-[var(--text-primary)]"
                >
                  <option value="auto">auto（独立校验 + 忠实度门禁通过后生效）</option>
                  <option value="manual">manual（进入待审队列，人工批准后生效）</option>
                </select>
              </div>

              <div className="space-y-1.5">
                <label
                  htmlFor="auto-rules-per-week"
                  className="block text-xs font-medium text-[var(--text-primary)]"
                >
                  每周自动次数上限
                </label>
                <input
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
                  className="h-8 w-full rounded border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2.5 text-xs text-[var(--text-primary)]"
                />
              </div>

              <div className="flex items-center justify-between gap-3 rounded border border-[var(--border-hairline)] px-3 py-2">
                <label
                  htmlFor="auto-rules-drift-pause"
                  className="text-xs font-medium text-[var(--text-primary)]"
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

              <div className="flex items-center justify-between gap-3 rounded border border-[var(--border-hairline)] px-3 py-2">
                <label
                  htmlFor="auto-rules-notify"
                  className="text-xs font-medium text-[var(--text-primary)]"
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

            <div className="flex flex-wrap items-center justify-between gap-3 border-t border-[var(--border-hairline)] pt-3">
              <div className="flex flex-wrap items-center gap-4">
                <span className="text-xs font-medium text-[var(--text-secondary)]">
                  允许段落：
                </span>
                {EVOLVING_PART_OPTIONS.map((opt) => (
                  <label
                    key={opt.id}
                    className="inline-flex items-center gap-1.5 text-xs text-[var(--text-primary)]"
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
          <div className="p-6 text-center text-xs text-[var(--text-muted)]">
            正在加载人设建议…
          </div>
        ) : filteredSuggestions.length === 0 ? (
          <div className="p-6 text-center text-xs text-[var(--text-muted)]">
            暂无符合条件的人设自改建议。
          </div>
        ) : (
          <ul className="divide-y divide-[var(--border-hairline)]">
            {filteredSuggestions.map((item) => {
              const statusMeta = STATUS_META[item.status] ?? {
                label: item.status,
                tone: 'neutral' as BadgeTone,
              };
              const canUndo = item.status === 'applied' || item.status === 'approved';
              return (
                <li key={item.id} className="space-y-2.5 p-4">
                  <div className="flex flex-wrap items-start justify-between gap-2">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-xs font-semibold text-[var(--text-primary)]">
                        {item.personaName}
                      </span>
                      <Badge tone="neutral">{item.part}</Badge>
                      <Badge tone={item.mode === 'auto' ? 'accent' : 'neutral'}>
                        {item.mode}
                      </Badge>
                      <Badge tone={statusMeta.tone}>{statusMeta.label}</Badge>
                      {item.appliedVersion ? (
                        <Badge tone="success">v{item.appliedVersion}</Badge>
                      ) : null}
                      <span className="font-mono text-[11px] text-[var(--text-muted)]">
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
                            <Check className="h-3.5 w-3.5" />
                            <span>批准</span>
                          </Button>
                          <Button
                            size="sm"
                            variant="danger"
                            onClick={() => handleReject(item)}
                          >
                            <X className="h-3.5 w-3.5" />
                            <span>拒绝</span>
                          </Button>
                        </>
                      )}
                      {canUndo && (
                        <Button
                          size="sm"
                          variant="secondary"
                          onClick={() => handleUndo(item)}
                        >
                          <RotateCcw className="h-3.5 w-3.5" />
                          <span>撤销</span>
                        </Button>
                      )}
                    </div>
                  </div>

                  <p className="text-xs text-[var(--text-secondary)]">
                    <span className="font-medium text-[var(--text-primary)]">依据：</span>
                    {item.reason}
                  </p>

                  <pre className="whitespace-pre-wrap rounded border border-[var(--border-hairline)] bg-[var(--bg-subtle)]/50 p-2.5 font-sans text-xs text-[var(--text-primary)]">
                    {item.proposedText}
                  </pre>

                  <div className="flex flex-wrap items-center gap-3 text-[11px] text-[var(--text-muted)]">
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
