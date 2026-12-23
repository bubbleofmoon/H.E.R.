import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Check, Eye, HeartHandshake, Lock, LockOpen, RefreshCw, RotateCcw, ShieldCheck, UserRound, X } from 'lucide-react';
import {
  AffinityView,
  PersonCardDetailResponse,
  PersonCardSummary,
  approvePersonCard,
  correctPersonCard,
  fetchMemoryPeople,
  fetchMemoryPerson,
  mutatePersonAffinity,
} from '../../api/memoryCards';
import { EmptyState, SkeletonLines } from '../../components/ConsoleWidgets';
import { Badge, BadgeTone, Button, Card, CardHeader, Select, TextInput } from '../../components/Primitives';
import { useConsole, usePageEditor } from '../../stores/consoleStore';
import { formatDateTimeMs, formatErrorMessage } from '../../utils/format';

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

const DEFAULT_AFFINITY: AffinityView = {
  score: 50,
  band: '普通',
  pinned: false,
  version: 0,
  updatedAt: 0,
};

function affinityTone(score: number): BadgeTone {
  if (score >= 60) return 'success';
  if (score >= 40) return 'neutral';
  if (score >= 20) return 'warn';
  return 'danger';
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
  const [affinityInput, setAffinityInput] = useState('50');

  const mountedRef = useRef(true);
  const listGenRef = useRef(0);
  const detailGenRef = useRef(0);
  const affinityGenRef = useRef(0);
  const selectedRef = useRef(selected);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    selectedRef.current = selected;
    affinityGenRef.current += 1;
  }, [selected]);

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
      setAffinityInput(String((res.affinity ?? DEFAULT_AFFINITY).score));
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
    affinityGenRef.current += 1;
    const next = { personId, scope };
    selectedRef.current = next;
    setSelected(next);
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

  const currentAffinity = detail?.affinity ?? DEFAULT_AFFINITY;
  usePageEditor(actionBusy, React.useMemo(() =>
    oldLine || newLine || (detail && affinityInput !== String(currentAffinity.score))
      ? { label: '人物卡更正' } : null,
  [oldLine, newLine, detail, affinityInput, currentAffinity.score]));

  const submitAffinityAction = async (
    payload: { action: 'set' | 'pin' | 'reset'; score?: number; pinned?: boolean },
    successMessage: string,
  ) => {
    if (!selected || actionBusy) return;
    const target = { personId: selected.personId, scope: selected.scope };
    const reqGen = affinityGenRef.current;
    setActionBusy(true);
    try {
      const updated = await mutatePersonAffinity({
        person: target.personId,
        scope: target.scope,
        ...payload,
        expectedVersion: currentAffinity.version,
      });
      if (
        !mountedRef.current ||
        affinityGenRef.current !== reqGen ||
        selectedRef.current?.personId !== target.personId ||
        selectedRef.current?.scope !== target.scope
      ) {
        return;
      }
      setDetail((prev) => (prev ? { ...prev, affinity: updated.affinity } : prev));
      setAffinityInput(String(updated.affinity.score));
      pushToast(successMessage, 'success');
      await loadPeople();
    } catch (err) {
      if (
        !mountedRef.current ||
        affinityGenRef.current !== reqGen ||
        selectedRef.current?.personId !== target.personId ||
        selectedRef.current?.scope !== target.scope
      ) {
        return;
      }
      pushToast(`更新亲密度失败：${formatErrorMessage(err)}`, 'danger');
      await loadDetail(target.personId, target.scope);
    } finally {
      if (mountedRef.current) setActionBusy(false);
    }
  };

  const handleSetAffinity = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = affinityInput.trim();
    if (!trimmed) {
      pushToast('亲密度必须为 0 到 100 的整数', 'warn');
      return;
    }
    const parsed = Number(trimmed);
    if (!Number.isInteger(parsed) || parsed < 0 || parsed > 100) {
      pushToast('亲密度必须为 0 到 100 的整数', 'warn');
      return;
    }
    await submitAffinityAction(
      { action: 'set', score: parsed },
      `已设置亲密度为 ${parsed}/100`,
    );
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
            <label htmlFor="people-cards-scope-filter" className="shrink-0 text-compact text-fg-secondary">
              作用域筛选
            </label>
            <Select
              id="people-cards-scope-filter"
              value={scopeFilter}
              onChange={(e) => setScopeFilter(e.target.value)}
            >
              <option value="">全部作用域</option>
              {scopes.map((s) => (
                <option key={s} value={s}>
                  {s}
                </option>
              ))}
            </Select>
          </div>

          {listLoading ? (
            <SkeletonLines lines={4} />
          ) : listError ? (
            <EmptyState
              icon={<UserRound className="h-5 w-5" aria-hidden={true} />}
              title="加载失败"
              description={listError}
            />
          ) : visiblePeople.length === 0 ? (
            <EmptyState
              icon={<UserRound className="h-5 w-5" aria-hidden={true} />}
              title="暂无人物印象卡"
              description="夜间记忆整理在生成带原话证据的人物卡后会在此显示。"
            />
          ) : (
            <div className="space-y-2">
              {visiblePeople.map((item) => {
                const isSelected =
                  selected?.personId === item.personId && selected?.scope === item.scope;
                const prov = provenanceLabel(item.provenance);
                const aff = item.affinity ?? DEFAULT_AFFINITY;
                return (
                  <button
                    key={`${item.personId}::${item.scope}`}
                    type="button"
                    aria-pressed={isSelected}
                    onClick={() => handleSelectPerson(item.personId, item.scope)}
                    className={`w-full rounded-md border p-3 text-left transition-[color,background-color,border-color] ${
                      isSelected
                        ? 'border-accent-fg bg-accent-soft/50'
                        : 'border-hairline bg-surface hover:bg-hover'
                    }`}
                  >
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="text-compact font-semibold text-fg">
                          {item.personId}
                        </span>
                        <Badge tone="neutral">{item.scope}</Badge>
                        {item.provenance && <Badge tone={prov.tone}>{prov.text}</Badge>}
                        <Badge tone={affinityTone(aff.score)}>
                          {aff.score}/100 · {aff.band}
                        </Badge>
                        {aff.pinned && <Badge tone="accent">已锁定</Badge>}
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
                    <p className="mt-1.5 line-clamp-2 text-compact text-fg-secondary">
                      {item.summary || '（暂无生效摘要，仅含历史或待审版本）'}
                    </p>
                    <div className="mt-1 text-micro tabular-nums text-fg-muted">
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
              <Eye className="h-3 w-3" aria-hidden={true} />
              只读视图
            </Badge>
          }
        />
        <div className="space-y-4 p-4">
          {!selected ? (
            <EmptyState
              icon={<Eye className="h-5 w-5" aria-hidden={true} />}
              title="未选择人物"
              description="从左侧列表选择一个人，即可查看她的当前印象、历史版本和每条结论的逐字引用证据。"
            />
          ) : detailLoading ? (
            <SkeletonLines lines={5} />
          ) : detailError ? (
            <EmptyState
              icon={<Eye className="h-5 w-5" aria-hidden={true} />}
              title="详情加载失败"
              description={detailError}
            />
          ) : !detail ? (
            <EmptyState icon={<Eye className="h-5 w-5" aria-hidden={true} />} title="未找到印象卡" />
          ) : (
            <>
              <div className="space-y-3 rounded-md border border-hairline bg-subtle/40 p-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <HeartHandshake className="h-3.5 w-3.5 text-accent-fg" aria-hidden={true} />
                    <span className="text-compact font-semibold text-fg">当前作用域亲密度</span>
                    <Badge tone={affinityTone(currentAffinity.score)}>
                      {currentAffinity.score}/100 · {currentAffinity.band}
                    </Badge>
                    {currentAffinity.pinned && <Badge tone="accent">已锁定</Badge>}
                    <Badge tone="neutral">v{currentAffinity.version}</Badge>
                  </div>
                  {currentAffinity.updatedAt > 0 && (
                    <span className="text-micro tabular-nums text-fg-muted">
                      {formatDateTimeMs(currentAffinity.updatedAt)}
                    </span>
                  )}
                </div>
                <form
                  onSubmit={(e) => void handleSetAffinity(e)}
                  className="flex flex-wrap items-end gap-2"
                >
                  <div className="w-32">
                    <label htmlFor="card-affinity-score" className="mb-1 block text-micro text-fg-muted">
                      亲密度分值 (0–100)
                    </label>
                    <TextInput
                      id="card-affinity-score"
                      type="number"
                      min={0}
                      max={100}
                      step={1}
                      required
                      value={affinityInput}
                      onChange={(e) => setAffinityInput(e.target.value)}
                    />
                  </div>
                  <Button type="submit" size="sm" variant="primary" disabled={actionBusy}>
                    设置亲密度
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    disabled={actionBusy}
                    onClick={() =>
                      void submitAffinityAction(
                        { action: 'pin', pinned: !currentAffinity.pinned },
                        !currentAffinity.pinned ? '已锁定亲密度' : '已取消亲密度锁定',
                      )
                    }
                  >
                    {currentAffinity.pinned ? (
                      <>
                        <LockOpen className="h-3.5 w-3.5" aria-hidden={true} />
                        取消锁定
                      </>
                    ) : (
                      <>
                        <Lock className="h-3.5 w-3.5" aria-hidden={true} />
                        锁定亲密度
                      </>
                    )}
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    disabled={actionBusy}
                    onClick={() =>
                      void submitAffinityAction(
                        { action: 'reset' },
                        '已重置亲密度为 50（普通）',
                      )
                    }
                  >
                    <RotateCcw className="h-3.5 w-3.5" aria-hidden={true} />
                    重置为 50
                  </Button>
                </form>
              </div>

              {detail.active ? (
                <div className="space-y-2 rounded-md border border-hairline bg-subtle/40 p-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5">
                      <span className="text-compact font-semibold text-fg">
                        当前生效印象 · v{detail.active.version.version}
                      </span>
                      <Badge tone={provenanceLabel(detail.active.version.provenance).tone}>
                        {provenanceLabel(detail.active.version.provenance).text}
                      </Badge>
                    </div>
                    <span className="text-micro tabular-nums text-fg-muted">
                      {formatDateTimeMs(detail.active.version.createdAt)}
                    </span>
                  </div>
                  <div className="space-y-1 text-compact leading-relaxed text-fg">
                    {activeLines.map((line, idx) => (
                      <div key={idx} className="flex items-start justify-between gap-2 rounded-sm bg-surface px-2.5 py-1.5">
                        <span className="break-words">{line}</span>
                        <button
                          type="button"
                          onClick={() => setOldLine(line)}
                          className="shrink-0 text-micro text-accent-fg hover:underline"
                        >
                          纠正此行
                        </button>
                      </div>
                    ))}
                  </div>
                </div>
              ) : (
                <EmptyState
                  icon={<UserRound className="h-4 w-4" aria-hidden={true} />}
                  title="尚无当前生效版本"
                  description="该人物卡目前可能仅有待审核或已替代的历史版本。"
                />
              )}

              {detail.pending && (
                <div className="space-y-2 rounded-md border border-warn-border bg-warn-soft/30 p-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5">
                      <span className="text-compact font-semibold text-fg">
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
                        <Check className="h-3.5 w-3.5" aria-hidden={true} />
                        通过待审版本
                      </Button>
                      <Button
                        size="sm"
                        variant="danger"
                        onClick={() => void handleApprove(false)}
                        disabled={actionBusy}
                      >
                        <X className="h-3.5 w-3.5" aria-hidden={true} />
                        拒绝待审版本
                      </Button>
                    </div>
                  </div>
                  <pre className="whitespace-pre-wrap break-words rounded-sm bg-surface p-2 text-compact text-fg">
                    {detail.pending.version.summary}
                  </pre>
                </div>
              )}

              <form
                onSubmit={(e) => void handleCorrect(e)}
                className="space-y-2 rounded-md border border-hairline p-3"
              >
                <div className="flex items-center gap-1.5 text-compact font-semibold text-fg">
                  <ShieldCheck className="h-3.5 w-3.5 text-success-fg" aria-hidden={true} />
                  管理员事实纠正（写入 owner_fact，后续整理不可覆盖）
                </div>
                <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                  <div>
                    <label htmlFor="card-correct-old" className="mb-1 block text-micro text-fg-muted">
                      要替代的原条目（可选，留空则追加事实）
                    </label>
                    <TextInput
                      id="card-correct-old"
                      type="text"
                      value={oldLine}
                      onChange={(e) => setOldLine(e.target.value)}
                      placeholder="点击上方“纠正此行”自动填入"
                    />
                  </div>
                  <div>
                    <label htmlFor="card-correct-new" className="mb-1 block text-micro text-fg-muted">
                      纠正后的管理员事实 *
                    </label>
                    <TextInput
                      id="card-correct-new"
                      type="text"
                      value={newLine}
                      onChange={(e) => setNewLine(e.target.value)}
                      placeholder="例如：对海鲜过敏"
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
                <h3 className="text-compact font-semibold text-fg">
                  完整版本历史与原话证据（{detail.versions.length}）
                </h3>
                <div className="space-y-2">
                  {detail.versions.map((entry) => {
                    const st = statusLabel(entry.version.status);
                    const prov = provenanceLabel(entry.version.provenance);
                    return (
                      <div
                        key={entry.version.id}
                        className="space-y-2 rounded-md border border-hairline p-3"
                      >
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <div className="flex flex-wrap items-center gap-1.5">
                            <span className="text-compact font-semibold text-fg">
                              v{entry.version.version}
                            </span>
                            <Badge tone={st.tone}>{st.text}</Badge>
                            <Badge tone={prov.tone}>{prov.text}</Badge>
                            {entry.version.sourceRun && (
                              <Badge tone="neutral">{entry.version.sourceRun}</Badge>
                            )}
                          </div>
                          <span className="text-micro tabular-nums text-fg-muted">
                            {formatDateTimeMs(entry.version.createdAt)}
                          </span>
                        </div>
                        <pre className="whitespace-pre-wrap break-words rounded-sm bg-subtle/50 p-2 text-compact text-fg">
                          {entry.version.summary}
                        </pre>
                        {entry.evidence.length > 0 && (
                          <div className="space-y-1">
                            <div className="text-micro font-medium text-fg-muted">
                              关联证据（{entry.evidence.length}）
                            </div>
                            {entry.evidence.map((ev) => (
                              <div
                                key={ev.id}
                                className="flex flex-wrap items-center justify-between gap-2 rounded-sm border border-hairline px-2.5 py-1.5 text-compact"
                              >
                                <div className="min-w-0 space-y-0.5">
                                  <div className="break-words text-fg">
                                    “{ev.quote}”
                                  </div>
                                  <div className="flex flex-wrap items-center gap-1.5 text-micro text-fg-muted">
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
