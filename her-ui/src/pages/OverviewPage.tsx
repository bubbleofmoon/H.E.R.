import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import {
  AlertTriangle,
  ArrowUpRight,
  Clock,
  Copy,
  Inbox,
  PauseCircle,
  PlayCircle,
  RefreshCw,
} from 'lucide-react';
import {
  TokenSeriesResponse,
  TokenSummaryResponse,
  fetchInboundGaps,
  fetchTokenSeries24h,
  fetchTokenSummary,
  type PendingItem,
  pendingIdentity,
  fetchTurns,
} from '../api/run';
import { EmptyState, SkeletonLines } from '../components/ConsoleWidgets';
import {
  Badge,
  Button,
  Callout,
  Card,
  CardHeader,
  PageHeader,
  Select,
  Switch,
  TextInput,
} from '../components/Primitives';
import { getSessionRevision, subscribeSession } from '../api/client';
import { useConsole, usePageEditor } from '../stores/consoleStore';
import { useModeEditor } from '../stores/useModeEditor';
import { MODE_OPTIONS } from '../utils/participationMode';

function formatCost(symbol: string | undefined, cost: number | undefined): string {
  if (typeof cost !== 'number' || Number.isNaN(cost)) return '—';
  return `${symbol || '¥'}${cost.toFixed(4)}`;
}

export const OverviewPage: React.FC = () => {
  const {
    navigate,
    setInspector,
    updateAvailable,
    conversations,
    pushToast,
    refreshLiveData,
    setDirtyEntry,
    statusDetail: status,
    statusPhase,
    roleMode, socialPaused, commitSwitch, switchSaving: busyAction,
    statusAt,
    runState,
    queue,
    pendingCount,
    pendingLoading,
  } = useConsole();

  const [loading, setLoading] = useState(true);
  const lastUpdated = statusAt === null ? '—' : new Date(statusAt).toLocaleTimeString('zh-CN', { hour12: false });
  const [failed, setFailed] = useState<string[]>([]);
  const pending = queue?.pending ?? [];
  const missing = pendingLoading ? '' : !queue ? '待处理队列暂不可用'
    : !queue.sources.interactions ? '管理员交互暂不可用'
    : !queue.sources.reminders ? '提醒审批暂不可用' : '';
  const errors = missing ? ['待处理队列', ...failed] : failed;
  const countLabel = pendingLoading ? '读取中' : pendingCount === null ? '总数未知' : `${pendingCount} 项`;
  const [series24h, setSeries24h] = useState<TokenSeriesResponse | null>(null);
  const [tokenSummary, setTokenSummary] = useState<TokenSummaryResponse | null>(null);
  const [pausedTurnCount, setPausedTurnCount] = useState<number | null>(null);
  const [unresolvedGapCount, setUnresolvedGapCount] = useState<number | null>(null);

  const {
    mode: modeDraft, preset: presetDraft, draft, change, available: modeAvailable,
    saving: savingMode, conflict, canSave, save, discard,
  } = useModeEditor();
  const [customReplies, setCustomReplies] = useState<Record<string, { text: string; expiresAt: number }>>({});
  useEffect(() => subscribeSession(() => setCustomReplies({})), []);
  const [checkedQueue, setCheckedQueue] = useState(queue);
  if (checkedQueue !== queue) {
    setCheckedQueue(queue);
    // A missing source hides controls. Only a verified response can settle a draft.
    if (queue?.sources.interactions) {
      const current = new Set(queue.pending.map(pendingIdentity));
      setCustomReplies(replies => Object.fromEntries(Object.entries(replies).filter(([key]) => current.has(key))));
    }
  }
  useEffect(() => {
    // Visible expiry belongs to the shared queue. Hidden drafts expire during an outage too.
    if (queue?.sources.interactions) return;
    const next = Math.min(...Object.values(customReplies).map(reply => reply.expiresAt));
    if (!Number.isFinite(next)) return;
    const timer = window.setTimeout(() => {
      const now = Date.now();
      setCustomReplies(replies => Object.fromEntries(Object.entries(replies).filter(([, draft]) => draft.expiresAt > now)));
    }, Math.max(0, next - Date.now()));
    return () => window.clearTimeout(timer);
  }, [queue, customReplies]);
  usePageEditor(busyAction || savingMode, React.useMemo(() =>
    Object.values(customReplies).some(reply => reply.text) ? { label: '总览中的答复草稿' } : null,
  [customReplies]));
  useLayoutEffect(() => {
    if (!draft) return;
    setDirtyEntry({
      revision: draft, count: 1, label: '未应用的参与模式变更',
      hasValidationErrors: busyAction || !canSave, onSave: save, onDiscard: discard,
    });
    return () => setDirtyEntry(null);
  }, [draft, setDirtyEntry, busyAction, canSave, save, discard]);

  const loadSeqRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadAll = useCallback(async (quiet = false) => {
    const seq = ++loadSeqRef.current;
    if (!quiet) setLoading(true);

    const [seriesRes, summaryRes, turnsRes, gapsRes] =
      await Promise.allSettled([
        fetchTokenSeries24h(),
        fetchTokenSummary(),
        fetchTurns(),
        fetchInboundGaps(),
      ]);

    if (!mountedRef.current || seq !== loadSeqRef.current) return;

    const failedSources: string[] = [];

    if (seriesRes.status === 'fulfilled') {
      setSeries24h(seriesRes.value);
    } else {
      setSeries24h(null);
      failedSources.push('24小时花费');
    }

    if (summaryRes.status === 'fulfilled') {
      setTokenSummary(summaryRes.value);
    } else {
      setTokenSummary(null);
      failedSources.push('累计花费');
    }

    const paused = turnsRes.status === 'fulfilled'
      ? turnsRes.value.pausedCount ?? turnsRes.value.paused?.length ?? null : null;
    const gaps = gapsRes.status === 'fulfilled'
      ? gapsRes.value.unresolvedGapCount ?? gapsRes.value.unresolvedGaps?.length ?? null : null;
    setPausedTurnCount(paused);
    setUnresolvedGapCount(gaps);
    if (paused === null) failedSources.push('轮次状态');
    if (gaps === null) failedSources.push('入站缺口');

    setFailed(failedSources);

    setLoading(false);
  }, []);

  const refreshAll = useCallback(
    async (quiet = false) => {
      await Promise.all([loadAll(quiet), refreshLiveData()]);
    },
    [loadAll, refreshLiveData],
  );

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadAll();
      }
    });
    const timer = window.setInterval(() => {
      if (!document.hidden) {
        void loadAll(true);
      }
    }, 15_000);
    const onVisibility = () => {
      if (!document.hidden) {
        void loadAll(true);
      }
    };
    document.addEventListener('visibilitychange', onVisibility);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisibility);
    };
  }, [loadAll]);

  const selectedMode = MODE_OPTIONS.find((option) => option.value === modeDraft);
  const ready = statusPhase === 'ready';
  const roleAvailable = roleMode !== null;
  const pauseAvailable = socialPaused !== null;
  const gateway = ready ? status?.snowluma : undefined;
  const gatewayReady = gateway?.ready === true;

  const currentQueue = useRef(queue);
  useLayoutEffect(() => {
    currentQueue.current = queue;
    return () => { currentQueue.current = null; };
  }, [queue]);

  const copyCommand = useCallback(async (text: string, origin: PendingItem) => {
    const session = getSessionRevision();
    const key = pendingIdentity(origin);
    const current = () => currentQueue.current?.pending.some(item =>
      pendingIdentity(item) === key && item.expiresAt === origin.expiresAt &&
      item.status !== 'outcome-unknown' && (item.expiresAt === undefined || item.expiresAt > Date.now()));
    if (!current()) return;
    const reply = origin.kind === 'question';
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      if (session === getSessionRevision() && current()) {
        pushToast(reply ? '无法访问剪贴板，请手动复制答复。' : `请手动复制：${text}`, 'info');
      }
      return;
    }
    if (session !== getSessionRevision()) return;
    if (!current()) {
      pushToast('待办已变化，请勿发送刚复制的内容。', 'warn');
    } else {
      pushToast(reply ? '已复制答复，请在 QQ 私聊中发送。' : `已复制指令：${text}`, 'success');
    }
  }, [pushToast]);

  const inspectConversation = (key: string) => {
    navigate('conversations');
    setInspector({ kind: 'conversation', id: key });
  };

  const activityLines = (status?.activity || '')
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean)
    .reverse();

  const recoveryAlerts = (pausedTurnCount ?? 0) + (unresolvedGapCount ?? 0);

  return (
    <div className="@container space-y-4">
      <PageHeader
        title="总览"
        badge={<Badge tone={runState === '运行中' ? 'success' : 'warn'}>{runState}</Badge>}
        actions={
          <div className="flex items-center gap-2 text-compact text-fg-muted">
            <span className="inline-flex items-center gap-1 tabular-nums">
              <Clock className="h-3.5 w-3.5" aria-hidden={true} />
              <span className="max-sm:sr-only">上次更新</span> {lastUpdated}
            </span>
            <Button
              size="sm"
              variant="secondary"
              disabled={loading}
              onClick={() => void refreshAll()}
            >
              <RefreshCw className={`h-3.5 w-3.5 ${loading ? 'animate-spin' : ''}`} aria-hidden={true} />
              立即刷新
            </Button>
          </div>
        }
      />

      {errors.length > 0 && (
        <Callout tone="warn" role="alert" compact>
          部分监控数据读取失败：{errors.join('、')}
        </Callout>
      )}

      {updateAvailable && (
        <Callout
          tone="accent"
          compact
          actions={
            <Button size="sm" variant="primary" onClick={() => navigate('system', 'updates')}>
              查看更新
            </Button>
          }
        >
          检测到可用新版本 {updateAvailable}，可前往运维中心审阅并批准更新。
        </Callout>
      )}

      {ready && status?.quotaBackoff?.active && (
        <Callout tone="warn" role="alert" compact className="quota-backoff-banner">
          <div>
            配额退避中：已暂停机会型唤醒与主动搭话，指向性唤醒和管理员私聊不受影响。
          </div>
          <div className="quota-backoff-meta">
            {status.quotaBackoff.remainingSecs > 0 && (
              <span>剩余退避 {status.quotaBackoff.remainingSecs}s</span>
            )}
            {status.quotaBackoff.dailyCapExceeded && (
              <span>
                今日用量已达软上限 {status.quotaBackoff.dailyTokensToday} /{' '}
                {status.quotaBackoff.dailyTokensCap}
              </span>
            )}
            <span>主动检查间隔倍率 {status.quotaBackoff.sleepMultiplier}x</span>
          </div>
          {status.quotaBackoff.pools.length > 0 && (
            <div className="quota-backoff-pools">
              {status.quotaBackoff.pools.map((pool) => (
                <span key={pool.poolKey} className="quota-backoff-pool-chip">
                  {pool.poolKey} · {pool.remainingSecs}s ({pool.reason}, #{pool.hits})
                </span>
              ))}
            </div>
          )}
        </Callout>
      )}

      <Card className="overview-summary grid divide-hairline max-sm:divide-y sm:grid-cols-2 @min-[52rem]:grid-cols-4 @min-[52rem]:divide-x">
        <div className="min-w-0 border-hairline p-3.5 sm:@max-[52rem]:border-r sm:@max-[52rem]:border-b">
          <div className="text-micro font-medium text-fg-muted">桥接与网关</div>
          <div className="mt-1.5 flex flex-wrap items-center gap-2 max-sm:justify-end">
            <Badge tone={gatewayReady ? 'success' : 'warn'}>
              {gatewayReady ? 'QQ 网关就绪'
                : gateway?.connected === true && gateway.ready === false ? 'QQ 网关已连接，尚未就绪'
                : gateway?.connected === false ? 'QQ 网关已断开' : 'QQ 网关状态未知'}
            </Badge>
            <Badge tone={ready && status?.quotaBackoff?.active ? 'warn' : 'neutral'}>
              {!ready || typeof status?.quotaBackoff?.active !== 'boolean' ? '配额状态未知'
                : status.quotaBackoff.active ? '配额退避中' : '配额正常'}
            </Badge>
          </div>
          <div className="mt-2 wrap-anywhere text-micro text-fg-secondary">
            {gateway?.hint || (!ready ? '参与状态尚未确认' :
              status?.role ? `当前人设：${status.role}` : '使用默认人设分配')}
          </div>
        </div>

        <div className="min-w-0 border-hairline p-3.5 sm:@max-[52rem]:border-b">
          <div className="text-micro font-medium text-fg-muted">待处理队列</div>
          <div className="mt-1 text-title font-semibold tabular-nums text-fg">
            {pendingCount ?? countLabel}
          </div>
          <div className="mt-1 text-micro text-fg-secondary">
            {pendingLoading ? '正在核实待办' : missing ? `已确认 ${pending.length} 项`
              : pending.length > 0 ? '需管理员在 QQ 私聊确认/答复' : '当前无阻塞的待办项'}
          </div>
        </div>

        <div className="min-w-0 border-hairline p-3.5 sm:@max-[52rem]:border-r">
          <div className="text-micro font-medium text-fg-muted">近 24 小时花费</div>
          <div className="mt-1 wrap-anywhere text-title font-semibold tabular-nums text-fg">
            {formatCost(series24h?.symbol || tokenSummary?.symbol, series24h?.totals?.cost)}
          </div>
          <div className="mt-1 flex flex-wrap items-center justify-between gap-x-1 text-micro text-fg-secondary">
            <span className="wrap-anywhere">
              累计总花费：
              {formatCost(tokenSummary?.symbol, tokenSummary?.totals?.cost)}
            </span>
            <button
              type="button"
              onClick={() => navigate('models', 'spend')}
              className="text-accent-fg hover:underline"
            >
              详情
            </button>
          </div>
        </div>

        <div className="min-w-0 p-3.5">
          <div className="text-micro font-medium text-fg-muted">活跃会话与恢复</div>
          <div className="mt-1 flex items-baseline gap-2">
            <span className="text-title font-semibold tabular-nums text-fg">
              {conversations.length}
            </span>
            <span className="text-compact text-fg-muted">已记录会话</span>
          </div>
          <div className="mt-1 flex flex-wrap items-center justify-between gap-x-1 text-micro">
            <span
              className={
                recoveryAlerts > 0 ? 'font-medium text-warn-fg' : 'text-fg-secondary'
              }
            >
              暂停轮次 {pausedTurnCount ?? '—'} · 入站缺口 {unresolvedGapCount ?? '—'}
            </span>
            <button
              type="button"
              onClick={() => navigate('conversations')}
              className="text-accent-fg hover:underline"
            >
              会话台
            </button>
          </div>
        </div>
      </Card>

      <div className="grid gap-4 @3xl:grid-cols-3">
        <Card className="flex min-w-0 flex-col @3xl:col-span-2">
          <CardHeader
            title="待处理审批与提问"
            subtitle="只读队列，复制指令或答复后在管理员 QQ 私聊中发送"
            actions={<Badge tone={pendingCount === 0 ? 'neutral' : 'warn'}>{countLabel}</Badge>}
          />
          <div className="flex flex-1 flex-col divide-y divide-hairline">
            {missing && <div className="p-4 text-warn-fg" role="status">{missing}，请刷新重试。</div>}
            {pendingLoading ? (
              <div className="p-4">
                <SkeletonLines lines={3} />
              </div>
            ) : pendingCount === 0 ? (
              <div className="my-auto p-4">
                <EmptyState
                  icon={<Inbox className="h-6 w-6" aria-hidden="true" />}
                  title="暂无待处理审批或提问"
                  description="需要管理员确认的操作审批或问答请求会显示在这里。"
                />
              </div>
            ) : (
              pending.map((item, idx) => {
                const itemKey = item.kind === 'question' ? pendingIdentity(item) : `${item.key}-${item.requestId || item.sessionId || idx}`;
                return (
                <div key={itemKey} className="min-w-0 space-y-2 wrap-anywhere p-4 text-compact">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Badge
                        tone={
                          item.kind === 'approval' || item.kind === 'reminderApproval'
                            ? 'warn'
                            : 'accent'
                        }
                      >
                        {item.kind === 'reminderApproval'
                          ? '群聊提醒审批'
                          : item.kind === 'approval'
                            ? '操作审批'
                            : '等待回答'}
                      </Badge>
                      <span className="font-mono font-medium text-fg">
                        {item.key}
                      </span>
                      {item.toolName && (
                        <Badge tone="neutral" className="max-w-full">
                          <span className="whitespace-normal">{item.toolName}</span>
                        </Badge>
                      )}
                      {item.status === 'outcome-unknown' && (
                        <Badge tone="danger">
                          <AlertTriangle className="h-3 w-3" aria-hidden={true} />
                          状态待核实
                        </Badge>
                      )}
                    </div>
                    <Button
                      size="sm"
                      variant="ghost"
                      onClick={() => inspectConversation(item.key)}
                    >
                      检视会话
                      <ArrowUpRight className="h-3.5 w-3.5" aria-hidden={true} />
                    </Button>
                  </div>

                  {item.target && (
                    <div className="text-fg-secondary">
                      目标会话：<code className="font-mono">{item.target}</code>
                    </div>
                  )}
                  {item.message && (
                    <div className="whitespace-pre-wrap rounded-md border border-hairline bg-subtle/50 p-2.5 text-fg">
                      {item.message}
                    </div>
                  )}

                  {item.status === 'outcome-unknown' ? (
                    <Callout tone="danger" compact>
                      回执结果不明：请先核对实际执行结果，或点击上方「检视会话」进入恢复与队列重置会话；此时无法直接通过回复批准或拒绝来结算。
                    </Callout>
                  ) : (
                    <>
                      {item.kind === 'question' && item.questions && item.questions.length > 0 && (
                        <div className="space-y-2">
                          {item.questions.length > 1 && (
                            <Callout tone="warn" compact>
                              多题说明：在 QQ 管理员私聊中回复的一条文本会统一应用于本次请求的全部问题。
                            </Callout>
                          )}
                          {item.questions.map((q, qIdx) => (
                            <div
                              key={q.id || qIdx}
                              className="space-y-1.5 rounded-md border border-hairline bg-subtle/50 p-2.5"
                            >
                              <div className="font-medium text-fg">{q.question}</div>
                              {q.options && q.options.length > 0 && (
                                <div className="flex flex-wrap gap-1.5">
                                  {q.options.map((opt) => (
                                    <Button
                                      key={opt.label}
                                      size="sm"
                                      variant="secondary"
                                      className="min-h-fit max-w-full"
                                      onClick={() => void copyCommand(opt.label, item)}
                                    >
                                      <Copy className="h-3 w-3 shrink-0" aria-hidden={true} />
                                      <span className="py-1 text-left whitespace-normal">复制答复「{opt.label}」</span>
                                    </Button>
                                  ))}
                                </div>
                              )}
                            </div>
                          ))}
                          {(() => {
                            const customReply = customReplies[itemKey]?.text ?? '';
                            const isMulti = item.questions.length > 1;
                            return (
                              <div className="flex flex-wrap items-center gap-1.5">
                                <TextInput
                                  type="text"
                                  controlSize="sm"
                                  aria-label={
                                    isMulti
                                      ? '输入用于 QQ 私聊回复的全部问题统一文本'
                                      : '输入要回复给 QQ 的自定义文本'
                                  }
                                  value={customReply}
                                  onChange={(e) =>
                                    setCustomReplies((prev) => ({
                                      ...prev,
                                      [itemKey]: { text: e.target.value, expiresAt: item.expiresAt! },
                                    }))
                                  }
                                  placeholder={
                                    isMulti
                                      ? '输入用于 QQ 私聊回复的全部问题统一文本…'
                                      : '输入要回复给 QQ 的自定义文本…'
                                  }
                                  className="min-w-[200px] flex-1"
                                />
                                <Button
                                  size="sm"
                                  variant="secondary"
                                  disabled={!customReply.trim()}
                                  onClick={() => void copyCommand(customReply.trim(), item)}
                                >
                                  <Copy className="h-3 w-3" aria-hidden={true} />
                                  {isMulti ? '复制统一回复' : '复制回复'}
                                </Button>
                              </div>
                            );
                          })()}
                        </div>
                      )}

                      {(item.kind === 'approval' || item.kind === 'reminderApproval') && (
                        <div className="flex flex-wrap items-center gap-2 pt-1">
                          {item.requestId ? (
                            <>
                              <Button
                                size="sm"
                                variant="primary"
                                onClick={() => void copyCommand(`/approve ${item.requestId}`, item)}
                              >
                                <Copy className="h-3 w-3" aria-hidden={true} />
                                复制批准指令
                              </Button>
                              <Button
                                size="sm"
                                variant="danger"
                                onClick={() => void copyCommand(`/deny ${item.requestId}`, item)}
                              >
                                <Copy className="h-3 w-3" aria-hidden={true} />
                                复制拒绝指令
                              </Button>
                            </>
                          ) : (
                            <>
                              <Button size="sm" variant="primary" onClick={() => void copyCommand('通过', item)}>
                                <Copy className="h-3 w-3" aria-hidden={true} />
                                复制「通过」
                              </Button>
                              <Button size="sm" variant="danger" onClick={() => void copyCommand('拒绝', item)}>
                                <Copy className="h-3 w-3" aria-hidden={true} />
                                复制「拒绝」
                              </Button>
                            </>
                          )}
                        </div>
                      )}
                    </>
                  )}
                </div>
                );
              })
            )}
          </div>
        </Card>

        <Card>
          <CardHeader title="快捷运行控制" />
          <div className="space-y-4 p-4 text-compact">
            <div className="space-y-2">
              <p className="text-compact text-fg-muted">
                {statusPhase === 'stale' ? '上次确认的参与模式' : '已保存的参与模式'} {status?.mode ?? '—'}
                {status?.mode === 'closed-agent' && ` · 预设 ${status.closedAgentPreset || '默认'}`}
                {ready && !modeAvailable && '（暂不支持）'}
              </p>
              <div className="space-y-1">
                <label htmlFor="overview-global-mode" className="block text-fg-secondary">
                  全局参与模式
                </label>
                <Select
                  id="overview-global-mode"
                  value={modeDraft}
                  disabled={busyAction || !modeAvailable}
                  onChange={e => change(e.target.value, presetDraft)}
                >
                  {!selectedMode && (
                    <option value={modeDraft}>{modeDraft || '—'}</option>
                  )}
                  {MODE_OPTIONS.map(({ value, label }) => (
                    <option key={value} value={value}>
                      {label}
                    </option>
                  ))}
                </Select>
              </div>

              {modeDraft === 'closed-agent' && (
                <div className="space-y-1">
                  <label htmlFor="overview-closed-agent-preset" className="block text-fg-secondary">
                    管理员代理预设
                  </label>
                  <TextInput
                    id="overview-closed-agent-preset"
                    type="text"
                    value={presetDraft}
                    disabled={busyAction || !modeAvailable}
                    onChange={e => change(modeDraft, e.target.value)}
                    placeholder="可选预设 ID"
                  />
                </div>
              )}

              {conflict && (
                <p className="text-compact text-warn-fg" role="status">
                  模式或预设已在别处变更。请核对已保存的值，放弃旧草稿后重新编辑。
                </p>
              )}
              <div className="flex justify-end">
                <Button
                  size="sm"
                  variant="primary"
                  disabled={busyAction || !canSave}
                  onClick={() => void save()}
                >
                  切换参与模式
                </Button>
              </div>
            </div>

            <div className="space-y-2 border-t border-hairline pt-3">
              <div className="flex items-center justify-between gap-3">
                <div>
                  <div className="font-medium text-fg">全局静默模式</div>
                  <div className="text-micro text-fg-muted">{roleAvailable ? '关闭主动及被动发送（工具例外除外）' : '静默状态未知'}</div>
                </div>
                <Switch
                  checked={roleMode === 'silent'}
                  disabled={busyAction || !roleAvailable}
                  onChange={(next) => void commitSwitch(next ? 'silent' : 'active')}
                  label="全局静默模式"
                />
              </div>

              <div className="flex items-center justify-between gap-3">
                <div>
                  <div className="flex items-center gap-1.5 font-medium text-fg">
                    暂停二代仿真调度
                    {pauseAvailable && (socialPaused ? (
                      <PauseCircle className="h-3.5 w-3.5 shrink-0 text-warn-fg" aria-hidden={true} />
                    ) : (
                      <PlayCircle className="h-3.5 w-3.5 shrink-0 text-success-fg" aria-hidden={true} />
                    ))}
                  </div>
                  <div className="text-micro text-fg-muted">{pauseAvailable ? '仅冻结 mimic 唤醒与代理派发' : '暂停状态未知'}</div>
                </div>
                <Switch
                  checked={socialPaused === true}
                  disabled={busyAction || !pauseAvailable}
                  onChange={(next) => void commitSwitch(next)}
                  label="暂停二代仿真调度"
                />
              </div>
            </div>
          </div>
        </Card>
      </div>

      <Card>
        <CardHeader
          title="近期活动日志（最新 100 条）"
          actions={
            <span className="text-micro tabular-nums text-fg-muted">
              {activityLines.length} 行
            </span>
          }
        />
        <div className="max-h-72 overflow-y-auto p-3 font-mono text-micro leading-relaxed text-fg-secondary">
          {loading && status === null && activityLines.length === 0 ? (
            <SkeletonLines lines={3} />
          ) : activityLines.length === 0 ? (
            <div className="py-4 text-center text-fg-muted">暂无活动记录</div>
          ) : (
            activityLines.map((line, idx) => (
              <div
                key={`${idx}-${line.slice(0, 24)}`}
                className="break-all border-b border-hairline/50 py-1 last:border-b-0"
              >
                {line}
              </div>
            ))
          )}
        </div>
      </Card>
    </div>
  );
};
