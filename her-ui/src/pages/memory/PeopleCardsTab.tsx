import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Check, Eye, RefreshCw, ShieldCheck, UserRound, X } from 'lucide-react';
import {
  PersonCardDetailResponse,
  PersonCardSummary,
  approvePersonCard,
  correctPersonCard,
  fetchMemoryPeople,
  fetchMemoryPerson,
} from '../../api/memoryCards';
import { EmptyState, SkeletonLines } from '../../components/ConsoleWidgets';
import { Badge, Button, Card, CardHeader } from '../../components/Primitives';
import { useConsole } from '../../stores/consoleStore';
import { formatDateTimeMs, formatErrorMessage } from '../../utils/format';
import { INPUT_CLASS } from '../../utils/herHelpers';

function provenanceLabel(provenance?: string | null): { text: string; tone: 'success' | 'accent' | 'neutral' } {
  if (provenance === 'owner_fact') {
    return { text: '管理员事实', tone: 'success' };
  }
  if (provenance === 'inference') {
    return { text: '模型推断', tone: 'accent' };
  }
  return { text: provenance || '未知来源', tone: 'neutral' };
}

function statusLabel(status: string): { text: string; tone: 'success' | 'warn' | 'neutral' } {
  if (status === 'active') return { text: '当前生效', tone: 'success' };
  if (status === 'pending') return { text: '待审核', tone: 'warn' };
  return { text: '已替代', tone: 'neutral' };
}

export const PeopleCardsTab: React.FC = () => {
  const { pushToast } = useConsole();

  const [people, setPeople] = useState<PersonCardSummary[]>([]);
  const [listLoading, setListLoading] = useState(true);
  const [listError, setListError] = useState<string | null>(null);
  const [scopeFilter, setScopeFilter] = useState('');

  const [selected, setSelected] = useState<{ personId: string; scope: string } | null>(null);
  const [detail, setDetail] = useState<PersonCardDetailResponse | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);

  const [actionBusy, setActionBusy] = useState(false);
  const [oldLine, setOldLine] = useState('');
  const [newLine, setNewLine] = useState('');

  const mountedRef = useRef(true);
  const listGenRef = useRef(0);
  const detailGenRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadPeople = useCallback(async () => {
    const gen = ++listGenRef.current;
    setListLoading(true);
    setListError(null);
    try {
      const res = await fetchMemoryPeople();
      if (!mountedRef.current || gen !== listGenRef.current) return;
      const list = Array.isArray(res.people) ? res.people : [];
      setPeople(list);
      setSelected((prev) => {
        if (prev && list.some((p) => p.personId === prev.personId && p.scope === prev.scope)) {
          return prev;
        }
        return list.length > 0 ? { personId: list[0].personId, scope: list[0].scope } : null;
      });
    } catch (err) {
      if (!mountedRef.current || gen !== listGenRef.current) return;
      setListError(formatErrorMessage(err, '加载人物印象卡列表失败'));
    } finally {
      if (mountedRef.current && gen === listGenRef.current) {
        setListLoading(false);
      }
    }
  }, []);

  const loadDetail = useCallback(async (personId: string, scope: string) => {
    const gen = ++detailGenRef.current;
    setDetailLoading(true);
    setDetailError(null);
    try {
      const res = await fetchMemoryPerson(personId, scope);
      if (!mountedRef.current || gen !== detailGenRef.current) return;
      setDetail(res);
    } catch (err) {
      if (!mountedRef.current || gen !== detailGenRef.current) return;
      setDetail(null);
      setDetailError(formatErrorMessage(err, '加载人物印象卡详情失败'));
    } finally {
      if (mountedRef.current && gen === detailGenRef.current) {
        setDetailLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadPeople();
      }
    });
    return () => {
      cancelled = true;
    };
  }, [loadPeople]);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (cancelled) return;
      if (!selected) {
        setDetail(null);
        setDetailError(null);
        return;
      }
      void loadDetail(selected.personId, selected.scope);
    });
    return () => {
      cancelled = true;
    };
  }, [selected, loadDetail]);

  const scopes = useMemo(
    () => Array.from(new Set(people.map((p) => p.scope))).sort(),
    [people],
  );

  const visiblePeople = useMemo(
    () => (scopeFilter ? people.filter((p) => p.scope === scopeFilter) : people),
    [people, scopeFilter],
  );

  const handleSelectPerson = (personId: string, scope: string) => {
    setOldLine('');
    setNewLine('');
    setSelected({ personId, scope });
  };

  const handleApprove = async (approve: boolean) => {
    if (!selected || actionBusy) return;
    setActionBusy(true);
    try {
      const updated = await approvePersonCard(selected.personId, selected.scope, approve);
      if (!mountedRef.current) return;
      setDetail(updated);
      pushToast(approve ? '已通过待审印象卡' : '已拒绝待审印象卡', 'success');
      await loadPeople();
    } catch (err) {
      if (!mountedRef.current) return;
      pushToast(
        `${approve ? '审批印象卡失败' : '拒绝印象卡失败'}：${formatErrorMessage(err)}`,
        'danger',
      );
    } finally {
      if (mountedRef.current) setActionBusy(false);
    }
  };

  const handleCorrect = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!selected || actionBusy) return;
    const trimmedNew = newLine.trim();
    if (!trimmedNew) {
      pushToast('请输入纠正后的事实内容', 'warn');
      return;
    }
    setActionBusy(true);
    try {
      const updated = await correctPersonCard({
        person: selected.personId,
        scope: selected.scope,
        oldLine: oldLine.trim() || undefined,
        newLine: trimmedNew,
      });
      if (!mountedRef.current) return;
      setDetail(updated);
      setOldLine('');
      setNewLine('');
      pushToast('已记录管理员事实纠正', 'success');
      await loadPeople();
    } catch (err) {
      if (!mountedRef.current) return;
      pushToast(`提交纠正失败：${formatErrorMessage(err)}`, 'danger');
    } finally {
      if (mountedRef.current) setActionBusy(false);
    }
  };

  const activeLines = useMemo(
    () =>
      (detail?.active?.version.summary ?? '')
        .split('\n')
        .map((l) => l.trim())
        .filter(Boolean),
    [detail],
  );

  return (
    <div className="grid grid-cols-1 gap-4 lg:grid-cols-12">
      <Card className="lg:col-span-5">
        <CardHeader
          title="人物印象卡列表"
          subtitle="按人与作用域只读展示当前生效与待审印象卡"
          actions={
            <Button size="sm" variant="secondary" onClick={() => void loadPeople()} disabled={listLoading}>
              <RefreshCw className={`h-3.5 w-3.5 ${listLoading ? 'animate-spin' : ''}`} />
              刷新人物卡
            </Button>
          }
        />
        <div className="space-y-3 p-4">
          <div className="flex items-center gap-2">
            <label htmlFor="people-cards-scope-filter" className="shrink-0 text-xs text-[var(--text-secondary)]">
              作用域筛选
            </label>
            <select
              id="people-cards-scope-filter"
              value={scopeFilter}
              onChange={(e) => setScopeFilter(e.target.value)}
              className={INPUT_CLASS}
            >
              <option value="">全部作用域</option>
              {scopes.map((s) => (
                <option key={s} value={s}>
                  {s}
                </option>
              ))}
            </select>
          </div>

          {listLoading ? (
            <SkeletonLines lines={4} />
          ) : listError ? (
            <EmptyState
              icon={<UserRound className="h-5 w-5" />}
              title="加载失败"
              description={listError}
            />
          ) : visiblePeople.length === 0 ? (
            <EmptyState
              icon={<UserRound className="h-5 w-5" />}
              title="暂无人物印象卡"
              description="夜间记忆整理在生成带原话证据的人物卡后会在此显示。"
            />
          ) : (
            <div className="space-y-2">
              {visiblePeople.map((item) => {
                const isSelected =
                  selected?.personId === item.personId && selected?.scope === item.scope;
                const prov = provenanceLabel(item.provenance);
                return (
                  <button
                    key={`${item.personId}::${item.scope}`}
                    type="button"
                    aria-pressed={isSelected}
                    onClick={() => handleSelectPerson(item.personId, item.scope)}
                    className={`w-full rounded-md border p-3 text-left transition-colors focus:outline-none focus:ring-2 focus:ring-[var(--accent)] ${
                      isSelected
                        ? 'border-[var(--accent)] bg-[var(--accent-soft)]/50'
                        : 'border-[var(--border-hairline)] bg-[var(--bg-surface)] hover:bg-[var(--bg-hover)]'
                    }`}
                  >
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="text-xs font-semibold text-[var(--text-primary)]">
                          {item.personId}
                        </span>
                        <Badge tone="neutral">{item.scope}</Badge>
                        {item.provenance && <Badge tone={prov.tone}>{prov.text}</Badge>}
                      </div>
                      <div className="flex items-center gap-1">
                        {item.activeCount > 0 && (
                          <Badge tone="success">生效 v{item.activeVersion ?? '-'}</Badge>
                        )}
                        {item.pendingCount > 0 && (
                          <Badge tone="warn">待审 v{item.pendingVersion ?? '-'}</Badge>
                        )}
                        <Badge tone="neutral">{item.versionCount} 版</Badge>
                      </div>
                    </div>
                    <p className="mt-1.5 line-clamp-2 text-xs text-[var(--text-secondary)]">
                      {item.summary || '（暂无生效摘要，仅含历史或待审版本）'}
                    </p>
                    <div className="mt-1 text-[11px] text-[var(--text-muted)]">
                      更新于 {formatDateTimeMs(item.updatedAt)}
                    </div>
                  </button>
                );
              })}
            </div>
          )}
        </div>
      </Card>

      <Card className="lg:col-span-7">
        <CardHeader
          title="人物卡详情与证据溯源"
          subtitle={
            selected ? `${selected.personId} · ${selected.scope}` : '选择左侧人物以查看卡面、版本历史与原话证据'
          }
          actions={
            <Badge tone="neutral">
              <Eye className="h-3 w-3" />
              只读视图
            </Badge>
          }
        />
        <div className="space-y-4 p-4">
          {!selected ? (
            <EmptyState
              icon={<Eye className="h-5 w-5" />}
              title="未选择人物"
              description="从左侧列表选择一个人，即可查看她的当前印象、历史版本和每条结论的逐字引用证据。"
            />
          ) : detailLoading ? (
            <SkeletonLines lines={5} />
          ) : detailError ? (
            <EmptyState
              icon={<Eye className="h-5 w-5" />}
              title="详情加载失败"
              description={detailError}
            />
          ) : !detail ? (
            <EmptyState icon={<Eye className="h-5 w-5" />} title="未找到印象卡" />
          ) : (
            <>
              {detail.active ? (
                <div className="space-y-2 rounded-md border border-[var(--border-hairline)] bg-[var(--bg-subtle)]/40 p-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5">
                      <span className="text-xs font-semibold text-[var(--text-primary)]">
                        当前生效印象 · v{detail.active.version.version}
                      </span>
                      <Badge tone={provenanceLabel(detail.active.version.provenance).tone}>
                        {provenanceLabel(detail.active.version.provenance).text}
                      </Badge>
                    </div>
                    <span className="text-[11px] text-[var(--text-muted)]">
                      {formatDateTimeMs(detail.active.version.createdAt)}
                    </span>
                  </div>
                  <div className="space-y-1 text-xs leading-relaxed text-[var(--text-primary)]">
                    {activeLines.map((line, idx) => (
                      <div key={idx} className="flex items-start justify-between gap-2 rounded bg-[var(--bg-surface)] px-2.5 py-1.5">
                        <span className="break-words">{line}</span>
                        <button
                          type="button"
                          onClick={() => setOldLine(line)}
                          className="shrink-0 text-[11px] text-[var(--accent)] hover:underline"
                        >
                          纠正此行
                        </button>
                      </div>
                    ))}
                  </div>
                </div>
              ) : (
                <EmptyState
                  icon={<UserRound className="h-4 w-4" />}
                  title="尚无当前生效版本"
                  description="该人物卡目前可能仅有待审核或已替代的历史版本。"
                />
              )}

              {detail.pending && (
                <div className="space-y-2 rounded-md border border-amber-300 bg-[var(--warn-soft)]/30 p-3 dark:border-amber-900/70">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5">
                      <span className="text-xs font-semibold text-[var(--text-primary)]">
                        待审核更新 · v{detail.pending.version.version}
                      </span>
                      <Badge tone="warn">等待管理员确认</Badge>
                    </div>
                    <div className="flex items-center gap-2">
                      <Button
                        size="sm"
                        variant="primary"
                        onClick={() => void handleApprove(true)}
                        disabled={actionBusy}
                      >
                        <Check className="h-3.5 w-3.5" />
                        通过待审版本
                      </Button>
                      <Button
                        size="sm"
                        variant="danger"
                        onClick={() => void handleApprove(false)}
                        disabled={actionBusy}
                      >
                        <X className="h-3.5 w-3.5" />
                        拒绝待审版本
                      </Button>
                    </div>
                  </div>
                  <pre className="whitespace-pre-wrap break-words rounded bg-[var(--bg-surface)] p-2 text-xs text-[var(--text-primary)]">
                    {detail.pending.version.summary}
                  </pre>
                </div>
              )}

              <form
                onSubmit={(e) => void handleCorrect(e)}
                className="space-y-2 rounded-md border border-[var(--border-hairline)] p-3"
              >
                <div className="flex items-center gap-1.5 text-xs font-semibold text-[var(--text-primary)]">
                  <ShieldCheck className="h-3.5 w-3.5 text-[var(--success)]" />
                  管理员事实纠正（写入 owner_fact，后续整理不可覆盖）
                </div>
                <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                  <div>
                    <label htmlFor="card-correct-old" className="mb-1 block text-[11px] text-[var(--text-muted)]">
                      要替代的原条目（可选，留空则追加事实）
                    </label>
                    <input
                      id="card-correct-old"
                      type="text"
                      value={oldLine}
                      onChange={(e) => setOldLine(e.target.value)}
                      placeholder="点击上方“纠正此行”自动填入"
                      className={INPUT_CLASS}
                    />
                  </div>
                  <div>
                    <label htmlFor="card-correct-new" className="mb-1 block text-[11px] text-[var(--text-muted)]">
                      纠正后的管理员事实 *
                    </label>
                    <input
                      id="card-correct-new"
                      type="text"
                      value={newLine}
                      onChange={(e) => setNewLine(e.target.value)}
                      placeholder="例如：对海鲜过敏"
                      className={INPUT_CLASS}
                    />
                  </div>
                </div>
                <div className="flex justify-end">
                  <Button type="submit" size="sm" variant="primary" disabled={actionBusy || !newLine.trim()}>
                    提交管理员事实
                  </Button>
                </div>
              </form>

              <div className="space-y-2">
                <h3 className="text-xs font-semibold text-[var(--text-primary)]">
                  完整版本历史与原话证据（{detail.versions.length}）
                </h3>
                <div className="space-y-2">
                  {detail.versions.map((entry) => {
                    const st = statusLabel(entry.version.status);
                    const prov = provenanceLabel(entry.version.provenance);
                    return (
                      <div
                        key={entry.version.id}
                        className="space-y-2 rounded-md border border-[var(--border-hairline)] p-3"
                      >
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <div className="flex flex-wrap items-center gap-1.5">
                            <span className="text-xs font-semibold text-[var(--text-primary)]">
                              v{entry.version.version}
                            </span>
                            <Badge tone={st.tone}>{st.text}</Badge>
                            <Badge tone={prov.tone}>{prov.text}</Badge>
                            {entry.version.sourceRun && (
                              <Badge tone="neutral">{entry.version.sourceRun}</Badge>
                            )}
                          </div>
                          <span className="text-[11px] text-[var(--text-muted)]">
                            {formatDateTimeMs(entry.version.createdAt)}
                          </span>
                        </div>
                        <pre className="whitespace-pre-wrap break-words rounded bg-[var(--bg-subtle)]/50 p-2 text-xs text-[var(--text-primary)]">
                          {entry.version.summary}
                        </pre>
                        {entry.evidence.length > 0 && (
                          <div className="space-y-1">
                            <div className="text-[11px] font-medium text-[var(--text-muted)]">
                              关联证据（{entry.evidence.length}）
                            </div>
                            {entry.evidence.map((ev) => (
                              <div
                                key={ev.id}
                                className="flex flex-wrap items-center justify-between gap-2 rounded border border-[var(--border-hairline)] px-2.5 py-1.5 text-xs"
                              >
                                <div className="min-w-0 space-y-0.5">
                                  <div className="break-words text-[var(--text-primary)]">
                                    “{ev.quote}”
                                  </div>
                                  <div className="flex flex-wrap items-center gap-1.5 text-[11px] text-[var(--text-muted)]">
                                    <span>{ev.conversation}</span>
                                    <span>·</span>
                                    <span>{ev.scope}</span>
                                    {ev.messageSeq !== null && <span>· #{ev.messageSeq}</span>}
                                  </div>
                                </div>
                                <div className="flex items-center gap-1">
                                  {ev.ownerFact && <Badge tone="success">管理员事实</Badge>}
                                  {ev.supersededBy !== null && <Badge tone="neutral">已替代</Badge>}
                                </div>
                              </div>
                            ))}
                          </div>
                        )}
                      </div>
                    );
                  })}
                </div>
              </div>
            </>
          )}
        </div>
      </Card>
    </div>
  );
};
