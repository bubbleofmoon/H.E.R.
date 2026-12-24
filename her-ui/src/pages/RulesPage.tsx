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
  Callout,
  Card,
  CardHeader,
  PageHeader,
  Switch,
} from '../components/Primitives';
import { useConsole, usePageEditor } from '../stores/consoleStore';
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
  if (category === 'redLine') return <ShieldAlert className="h-4 w-4 text-danger-fg" aria-hidden={true} />;
  if (category === 'triggered') return <Sparkles className="h-4 w-4 text-accent-fg" aria-hidden={true} />;
  return <Sliders className="h-4 w-4 text-fg-secondary" aria-hidden={true} />;
}

function auditValue(value: boolean | null, storedNone: boolean) {
  if (value === null) return storedNone ? '空值' : '未设置';
  return value ? '开启' : '关闭';
}

function AuditDetails({ entry }: { entry: RuleAuditSummary }) {
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 break-all text-micro text-fg-muted">
      <span className="font-mono">#{entry.entry}</span>
      <span className="tabular-nums">{formatDateTimeMs(entry.atMs)}</span>
      <span>{entry.actor || '未知操作者'} · {entry.source || '未知来源'}</span>
      <span className="text-fg">
        {auditValue(entry.old, entry.oldStoredNone)} → {auditValue(entry.new, entry.newStoredNone)}
      </span>
    </div>
  );
}

export const RulesPage: React.FC = () => {
  const { settingsMutationSeq, openConfirm, pushToast, refreshLiveData } = useConsole();

  const [rules, setRules] = useState<RuleEntryView[]>([]);
  const [recentAudit, setRecentAudit] = useState<RuleAuditSummary[] | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  usePageEditor(busyId !== null);
  const mountedRef = useRef(true);
  const requestId = useRef(0);

  const readRules = useCallback(() => {
    const current = ++requestId.current;
    return fetchRules()
      .then(res => {
        if (current !== requestId.current) return;
        setRules(res.rules);
        setRecentAudit(res.historyAvailable ? res.recentAudit : null);
        setError(null);
      })
      .catch(err => {
        if (current !== requestId.current) return;
        setRecentAudit(null);
        setError(formatErrorMessage(err, '读取规则集失败'));
      })
      .finally(() => {
        if (current === requestId.current) setLoading(false);
      });
  }, []);
  const loadRules = useCallback(() => {
    setLoading(true);
    return readRules();
  }, [readRules]);

  useEffect(() => {
    mountedRef.current = true;
    void readRules();
    return () => {
      mountedRef.current = false;
      requestId.current += 1;
    };
  }, [readRules, settingsMutationSeq]);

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
        setRecentAudit(null);
        pushToast(`${rule.label} 已${res.rule.enabled ? '开启' : '关闭'}`, 'success');
        await loadRules();
        if (!mountedRef.current) return;
        try {
          await refreshLiveData();
        } catch (err) {
          if (mountedRef.current) pushToast(formatErrorMessage(err, '变更已保存，实时状态刷新失败'), 'warn');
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
      if (busyId || loading) return;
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
    [busyId, loading, commitToggle, openConfirm],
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
        <Callout
          tone="danger"
          role="alert"
          actions={
            <Button size="sm" variant="secondary" disabled={loading || busyId !== null} onClick={() => void loadRules()}>
              重试
            </Button>
          }
        >
          {error}
        </Callout>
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
              <div className="divide-y divide-hairline">
                {items.map((rule) => (
                  <div
                    key={rule.id}
                    className="flex flex-col gap-2 px-4 py-3 sm:flex-row sm:items-center sm:justify-between"
                  >
                    <div className="min-w-0 space-y-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="text-body font-medium text-fg">
                          {rule.label}
                        </span>
                        <span className="font-mono text-micro text-fg-muted">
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
                      <p className="text-compact leading-relaxed text-fg-secondary">
                        {rule.description}
                      </p>
                      {rule.dependencyNote && (
                        <p className="text-compact leading-relaxed text-warn-fg">
                          {rule.dependencyNote}
                        </p>
                      )}
                      {recentAudit && rule.lastAudit && (
                        <div className="mt-1">
                          <span className="text-micro text-fg-muted">最近变更</span>
                          <AuditDetails entry={rule.lastAudit} />
                        </div>
                      )}
                    </div>
                    <div className="flex shrink-0 items-center gap-3">
                      <Switch
                        id={`rule-switch-${rule.id}`}
                        label={rule.label}
                        checked={rule.enabled}
                        disabled={loading || busyId !== null}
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

      {rules.length > 0 && (
        <Card>
          <CardHeader
            title="最近规则变更"
            subtitle="按全局规则的记录顺序排列，最多显示 20 条"
            actions={recentAudit && <Badge tone="neutral">{recentAudit.length} 条</Badge>}
          />
          {recentAudit === null ? (
            <p role="status" className="px-4 py-3 text-compact text-fg-muted">
              {loading ? '正在读取规则变更历史…' : '规则变更历史暂不可用，开关显示上次确认的状态。'}
            </p>
          ) : recentAudit.length === 0 ? (
            <p role="status" className="px-4 py-3 text-compact text-fg-muted">暂无规则变更记录。</p>
          ) : (
            <ol aria-label="最近规则变更" className="divide-y divide-hairline">
              {recentAudit.map(entry => (
                <li key={entry.entry} className="space-y-1 px-4 py-2.5 text-compact">
                  <div className="break-all text-fg">{rules.find(rule => rule.id === entry.setting)?.label ?? entry.setting}</div>
                  <AuditDetails entry={entry} />
                </li>
              ))}
            </ol>
          )}
        </Card>
      )}
    </div>
  );
};
