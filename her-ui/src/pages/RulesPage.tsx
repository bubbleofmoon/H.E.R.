import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { RefreshCw, ShieldAlert, Sparkles, Sliders } from 'lucide-react';
import {
  RuleAuditSummary,
  RuleCategory,
  RuleEntryView,
  fetchRules,
  toggleRule,
} from '../api/rules';
import { EmptyState, SkeletonLines } from '../components/ConsoleWidgets';
import {
  Badge,
  Button,
  Card,
  CardHeader,
  PageHeader,
  Switch,
} from '../components/Primitives';
import { useConsole } from '../stores/consoleStore';
import { formatDateTimeMs, formatErrorMessage } from '../utils/format';

interface CategoryMeta {
  title: string;
  subtitle: string;
  badgeLabel: string;
  badgeTone: 'danger' | 'accent' | 'neutral';
  dangerCard: boolean;
}

const CATEGORY_ORDER: RuleCategory[] = ['redLine', 'triggered', 'boundary'];

const CATEGORY_META: Record<RuleCategory, CategoryMeta> = {
  redLine: {
    title: '桥接层红线（不可提示词覆盖）',
    subtitle: '由桥接层直接拦截并审计，不向模型注入任何红线提示词；关闭任意红线需二次确认。',
    badgeLabel: '桥接强执行',
    badgeTone: 'danger',
    dangerCard: true,
  },
  triggered: {
    title: '按轮触发规则',
    subtitle: '仅在当前轮来信命中检测条件时注入单轮指令（并在开启危机通知时私聊管理员），下一轮自动消退。',
    badgeLabel: '按轮触发',
    badgeTone: 'accent',
    dangerCard: false,
  },
  boundary: {
    title: '核心边界线',
    subtitle: '仅在开启时向提示词注入简短核心原则；关闭后完全省略，不占上下文。',
    badgeLabel: '核心边界',
    badgeTone: 'neutral',
    dangerCard: false,
  },
};

function CategoryIcon({ category }: { category: RuleCategory }) {
  if (category === 'redLine') return <ShieldAlert className="h-4 w-4 text-[var(--danger)]" />;
  if (category === 'triggered') return <Sparkles className="h-4 w-4 text-[var(--accent)]" />;
  return <Sliders className="h-4 w-4 text-[var(--text-secondary)]" />;
}

function formatAuditTime(ts?: number): string {
  if (typeof ts !== 'number' || !Number.isFinite(ts)) return '—';
  return formatDateTimeMs(ts);
}

export const RulesPage: React.FC = () => {
  const { openConfirm, pushToast, refreshLiveData } = useConsole();

  const [rules, setRules] = useState<RuleEntryView[]>([]);
  const [recentAudit, setRecentAudit] = useState<RuleAuditSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadRules = useCallback(async () => {
    setLoading(true);
    try {
      const res = await fetchRules();
      if (!mountedRef.current) return;
      setRules(Array.isArray(res.rules) ? res.rules : []);
      setRecentAudit(Array.isArray(res.recentAudit) ? res.recentAudit : []);
      setError(null);
    } catch (err) {
      if (!mountedRef.current) return;
      setError(formatErrorMessage(err, '读取规则集失败'));
    } finally {
      if (mountedRef.current) {
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    void fetchRules()
      .then((res) => {
        if (cancelled || !mountedRef.current) return;
        setRules(Array.isArray(res.rules) ? res.rules : []);
        setRecentAudit(Array.isArray(res.recentAudit) ? res.recentAudit : []);
        setError(null);
      })
      .catch((err) => {
        if (cancelled || !mountedRef.current) return;
        setError(formatErrorMessage(err, '读取规则集失败'));
      })
      .finally(() => {
        if (!cancelled && mountedRef.current) {
          setLoading(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const groupedRules = useMemo(() => {
    const groups: Record<RuleCategory, RuleEntryView[]> = {
      redLine: [],
      triggered: [],
      boundary: [],
    };
    for (const rule of rules) {
      if (groups[rule.category]) {
        groups[rule.category].push(rule);
      }
    }
    return groups;
  }, [rules]);

  const commitToggle = useCallback(
    async (rule: RuleEntryView, nextEnabled: boolean, confirm?: boolean, rethrow = false) => {
      setBusyId(rule.id);
      try {
        const res = await toggleRule({
          id: rule.id,
          enabled: nextEnabled,
          ...(confirm ? { confirm: true } : {}),
        });
        if (!mountedRef.current) return;
        setRules((prev) => prev.map((item) => (item.id === rule.id ? res.rule : item)));
        await loadRules();
        await refreshLiveData();
        if (res.mirrorError) {
          pushToast(`已写入规则开关，但同步主配置失败：${res.mirrorError}`, 'warn');
        } else {
          pushToast(`${rule.label} 已${nextEnabled ? '开启' : '关闭'}`, 'success');
        }
      } catch (err) {
        const msg = formatErrorMessage(err, `切换规则「${rule.label}」失败`);
        if (rethrow) {
          throw new Error(msg);
        }
        if (mountedRef.current) {
          pushToast(msg, 'danger');
        }
      } finally {
        if (mountedRef.current) {
          setBusyId(null);
        }
      }
    },
    [loadRules, pushToast, refreshLiveData],
  );

  const handleToggle = useCallback(
    (rule: RuleEntryView, nextEnabled: boolean) => {
      if (busyId) return;
      if (rule.requiresConfirm && !nextEnabled) {
        openConfirm({
          title: `确认关闭红线「${rule.label}」？`,
          description: `${rule.description} 关闭后桥接层将放开该项防护，且该操作会记入审计日志。`,
          confirmLabel: '确认关闭红线',
          danger: true,
          onConfirm: () => commitToggle(rule, false, true, true),
        });
        return;
      }
      void commitToggle(rule, nextEnabled, rule.requiresConfirm ? true : undefined, false);
    },
    [busyId, commitToggle, openConfirm],
  );

  const enabledCount = useMemo(() => rules.filter((r) => r.enabled).length, [rules]);

  return (
    <div className="space-y-4">
      <PageHeader
        title="规则集"
        description="集中管理桥接层强执行红线、按轮触发规则与核心边界线开关，每次变更均写入 settings.db 与审计记录。"
        badge={
          rules.length > 0 ? (
            <Badge tone={enabledCount === rules.length ? 'success' : 'warn'}>
              已启用 {enabledCount}/{rules.length}
            </Badge>
          ) : undefined
        }
        actions={
          <Button
            variant="secondary"
            size="sm"
            onClick={() => void loadRules()}
            disabled={loading || busyId !== null}
          >
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? 'animate-spin' : ''}`} />
            刷新规则
          </Button>
        }
      />

      {error && (
        <Card danger className="p-4">
          <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-[var(--danger)]">
            <span>{error}</span>
            <Button size="sm" variant="secondary" onClick={() => void loadRules()}>
              重试
            </Button>
          </div>
        </Card>
      )}

      {loading && rules.length === 0 ? (
        <Card className="p-4">
          <SkeletonLines lines={6} />
        </Card>
      ) : rules.length === 0 ? (
        <Card className="p-4">
          <EmptyState
            title="暂无可配置规则"
            description="未从后台获取到规则目录，请检查服务状态后刷新。"
          />
        </Card>
      ) : (
        CATEGORY_ORDER.map((category) => {
          const items = groupedRules[category];
          const meta = CATEGORY_META[category];
          return (
            <Card key={category} danger={meta.dangerCard}>
              <CardHeader
                title={
                  <span className="inline-flex items-center gap-2">
                    <CategoryIcon category={category} />
                    {meta.title}
                  </span>
                }
                subtitle={meta.subtitle}
                actions={<Badge tone={meta.badgeTone}>{meta.badgeLabel}</Badge>}
              />
              <div className="divide-y divide-[var(--border-hairline)]">
                {items.map((rule) => (
                  <div
                    key={rule.id}
                    className="flex flex-col gap-2 px-4 py-3 sm:flex-row sm:items-center sm:justify-between"
                  >
                    <div className="min-w-0 space-y-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="text-[13.5px] font-medium text-[var(--text-primary)]">
                          {rule.label}
                        </span>
                        <span className="font-mono text-[11px] text-[var(--text-muted)]">
                          {rule.id}
                        </span>
                        <Badge tone={rule.enabled ? 'success' : 'warn'}>
                          {rule.enabled ? '已开启' : '已关闭'}
                        </Badge>
                        {rule.enabled && rule.effectiveEnabled === false && (
                          <Badge tone="warn">未生效（前置开关关闭）</Badge>
                        )}
                        {rule.requiresConfirm && <Badge tone="danger">关闭需确认</Badge>}
                      </div>
                      <p className="text-xs leading-relaxed text-[var(--text-secondary)]">
                        {rule.description}
                      </p>
                      {rule.dependencyNote && (
                        <p className="text-xs leading-relaxed text-[var(--warn)]">
                          {rule.dependencyNote}
                        </p>
                      )}
                      {rule.lastAudit && (
                        <p className="text-[11px] text-[var(--text-muted)]">
                          最近审计：{formatAuditTime(rule.lastAudit.ts)} · 操作者{' '}
                          {rule.lastAudit.actor ?? 'administrator'} · 结果{' '}
                          {String(rule.lastAudit.newValue ?? rule.enabled)}
                        </p>
                      )}
                    </div>
                    <div className="flex shrink-0 items-center gap-3">
                      <Switch
                        id={`rule-switch-${rule.id}`}
                        label={rule.label}
                        checked={rule.enabled}
                        disabled={busyId !== null}
                        onChange={(next) => handleToggle(rule, next)}
                      />
                    </div>
                  </div>
                ))}
              </div>
            </Card>
          );
        })
      )}

      {recentAudit.length > 0 && (
        <Card>
          <CardHeader
            title="最近规则变更审计"
            subtitle="由 settings.db 记录的最近规则集开关变更"
            actions={<Badge tone="neutral">{recentAudit.length} 条</Badge>}
          />
          <div className="divide-y divide-[var(--border-hairline)]">
            {recentAudit.slice(0, 10).map((entry, idx) => (
              <div
                key={entry.id ?? `${entry.setting ?? 'rule'}-${idx}`}
                className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-xs"
              >
                <div className="flex flex-wrap items-center gap-2">
                  <span className="font-mono text-[11px] text-[var(--text-primary)]">
                    {entry.setting ?? '—'}
                  </span>
                  <Badge tone={entry.newValue === true ? 'success' : 'warn'}>
                    {String(entry.oldValue ?? '—')} → {String(entry.newValue ?? '—')}
                  </Badge>
                </div>
                <span className="font-mono text-[11px] text-[var(--text-muted)]">
                  {formatAuditTime(entry.ts)}
                </span>
              </div>
            ))}
          </div>
        </Card>
      )}
    </div>
  );
};
