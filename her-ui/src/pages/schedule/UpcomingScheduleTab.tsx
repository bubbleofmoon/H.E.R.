import React, { useId, useMemo, useState } from 'react';
import { CalendarClock, History, Pause, Play, Search, Trash2 } from 'lucide-react';
import {
  ConversationStateSummary,
  SettingItemView,
  getSessionRevision,
} from '../../api/client';
import {
  ScheduleActionName,
  ScheduleEntry,
  ScheduleHistoryRow,
  ScheduleRepeat,
  createScheduleReminder,
  makeRequestId,
  runScheduleAction,
} from '../../api/system';
import { EmptyState, SkeletonRows } from '../../components/ConsoleWidgets';
import { Badge, Button, Card, CardHeader, Select, SettingField, TextInput } from '../../components/Primitives';
import { useConsole, usePageEditor } from '../../stores/consoleStore';
import {
  RuntimeZoneInfo,
  formatErrorMessage,
  formatRuntimeTime,
  unicodeScalarLength,
} from '../../utils/systemFormat';

const KIND_LABELS: Record<string, string> = {
  job: '系统任务',
  reminder: '提醒',
  reminderApproval: '群聊提醒待批',
  sleep: '潜水定时',
  replyCheck: '回复检查',
  reachOut: '主动冒泡',
};

interface UpcomingScheduleTabProps {
  loading: boolean;
  busy: boolean;
  setBusy: React.Dispatch<React.SetStateAction<boolean>>;
  entries: ScheduleEntry[];
  history: ScheduleHistoryRow[];
  timeZone: RuntimeZoneInfo | null;
  conversations: ConversationStateSummary[];
  scheduleSettings: SettingItemView[];
  dirtyDrafts: Record<string, unknown>;
  onDraftChange: (key: string, value: unknown) => void;
  onResetSetting: (setting: SettingItemView) => void;
  createOpen: boolean;
  setCreateOpen: React.Dispatch<React.SetStateAction<boolean>>;
  createGenRef: React.MutableRefObject<number>;
  mountedRef: React.MutableRefObject<boolean>;
  onRefreshUpcoming: () => Promise<void>;
}

export const UpcomingScheduleTab: React.FC<UpcomingScheduleTabProps> = ({
  loading,
  busy,
  setBusy,
  entries,
  history,
  timeZone,
  conversations,
  scheduleSettings,
  dirtyDrafts,
  onDraftChange,
  onResetSetting,
  createOpen,
  setCreateOpen,
  createGenRef,
  mountedRef,
  onRefreshUpcoming,
}) => {
  const { openConfirm, pushToast, refreshAfterDecision, runScheduleDecision } = useConsole();
  const fieldIdPrefix = useId();

  const [kindFilter, setKindFilter] = useState<string>('all');
  const [search, setSearch] = useState('');

  const [remConv, setRemConv] = useState('');
  const [remText, setRemText] = useState('');
  const [remLocalAt, setRemLocalAt] = useState('');
  const [remRepeatKind, setRemRepeatKind] = useState<'once' | 'every' | 'daily'>('once');
  const [remEveryMinutes, setRemEveryMinutes] = useState('60');
  const [remDailyHour, setRemDailyHour] = useState('9');
  const [remDailyMinute, setRemDailyMinute] = useState('0');

  const [editingEntry, setEditingEntry] = useState<ScheduleEntry | null>(null);
  const [editText, setEditText] = useState('');
  const [editLocalAt, setEditLocalAt] = useState('');
  usePageEditor(false, React.useMemo(() => {
    const creating = remText || (createOpen && (remConv || remLocalAt || remRepeatKind !== 'once' ||
      remEveryMinutes !== '60' || remDailyHour !== '9' || remDailyMinute !== '0'));
    const editing = editingEntry && (editText !== (editingEntry.action || '') || editLocalAt);
    return creating || editing ? { label: '提醒草稿' } : null;
  }, [createOpen, remConv, remText, remLocalAt, remRepeatKind, remEveryMinutes, remDailyHour, remDailyMinute,
    editingEntry, editText, editLocalAt]));

  const tabMountedRef = React.useRef(true);
  React.useEffect(() => {
    tabMountedRef.current = true;
    return () => {
      tabMountedRef.current = false;
    };
  }, []);
  const editGenRef = React.useRef(0);

  const zoneLabel = timeZone?.label || '未配置';

  const handleScheduleAction = (entry: ScheduleEntry, action: ScheduleActionName) => {
    if (busy) return;
    if (action === 'edit') {
      setEditingEntry(entry);
      setEditText(entry.action || '');
      setEditLocalAt('');
      return;
    }

    const execute = async (rethrow = false) => {
      const session = getSessionRevision();
      setBusy(true);
      try {
        const body: Record<string, unknown> = {};
        if (entry.creator === 'system') {
          body.confirm = true;
          if (action === 'run') {
            body.requestId = makeRequestId(`sched-${entry.id}`);
          }
        } else if (
          (entry.kind === 'replyCheck' || entry.kind === 'reachOut') &&
          action === 'cancel'
        ) {
          if (typeof entry.nextRunAt !== 'number') {
            const msg = '缺少该计时器的计划触发时间戳，请先刷新列表';
            if (rethrow) {
              throw new Error(msg);
            }
            pushToast(msg, 'warn');
            return;
          }
          body.at = entry.nextRunAt;
        }
        const submit = () => runScheduleAction(entry.id, action, body);
        if (action === 'approve' || action === 'deny') {
          if (!await runScheduleDecision(entry.id, submit)) return;
          pushToast(action === 'approve' ? '已批准提醒' : '已拒绝提醒', 'success');
          await refreshAfterDecision();
          return;
        }
        await submit();
        if (session !== getSessionRevision()) return;
        pushToast(`已提交操作：${entry.id} -> ${action}`, 'success');
        await onRefreshUpcoming();
      } catch (err) {
        if (session !== getSessionRevision()) return;
        const msg = formatErrorMessage(err, '执行日程操作失败');
        if (rethrow) {
          throw new Error(msg);
        }
        pushToast(msg, 'danger');
      } finally {
        if (mountedRef.current) setBusy(false);
      }
    };

    const needsConfirm = entry.creator === 'system' || action === 'cancel' || action === 'deny';
    if (needsConfirm) {
      openConfirm({
        title: `确认对 ${entry.id} 执行「${action}」？`,
        description:
          action === 'deny'
            ? '拒绝该条群聊提醒审批请求后，该请求将被移除且不会触发。'
            : entry.kind === 'reachOut' && action === 'cancel'
              ? '取消本次主动冒泡机会后，下一次机会会在之后重新安排。'
              : entry.creator === 'system'
                ? '系统任务控制需要显式确认。'
                : '此操作将取消该条日程/计时器，无法撤回。',
        confirmLabel: '确认执行',
        danger: action === 'cancel' || action === 'deny',
        onConfirm: () => execute(true),
      });
      return;
    }
    void execute(false);
  };

  const handleSaveEdit = async () => {
    if (!editingEntry || busy) return;
    const body: Record<string, unknown> = {};
    if (editingEntry.kind === 'reminder') {
      const trimmedText = editText.trim();
      if (!trimmedText) {
        pushToast('提醒内容不能为空', 'warn');
        return;
      }
      if (unicodeScalarLength(trimmedText) > 500) {
        pushToast('提醒内容最多 500 个 Unicode 字符', 'warn');
        return;
      }
      body.text = trimmedText;
      if (editLocalAt.trim()) body.localAt = editLocalAt.trim();
    } else if (editingEntry.kind === 'sleep') {
      if (!editLocalAt.trim()) {
        pushToast('修改潜水结束时间需选择目标本地时间', 'warn');
        return;
      }
      body.localAt = editLocalAt.trim();
    }
    const startEditGen = editGenRef.current;
    setBusy(true);
    try {
      await runScheduleAction(editingEntry.id, 'edit', body);
      pushToast(`已更新日程 ${editingEntry.id}`, 'success');
      if (mountedRef.current && editGenRef.current === startEditGen) {
        setEditingEntry(null);
      }
      await onRefreshUpcoming();
    } catch (err) {
      pushToast(formatErrorMessage(err, '更新日程失败'), 'danger');
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const handleCreateReminder = async () => {
    if (busy) return;
    const conv = remConv.trim();
    const text = remText.trim();
    const localAt = remLocalAt.trim();
    if (!/^(group|private):\d+$/.test(conv)) {
      pushToast('请先选中或填入格式合规的会话标识（群聊 group:<群ID> 或单聊 private:<账号>）', 'warn');
      return;
    }
    const scalarCount = unicodeScalarLength(text);
    if (scalarCount === 0 || scalarCount > 500) {
      pushToast('提醒内容需为 1-500 个 Unicode 字符', 'warn');
      return;
    }
    if (!/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/.test(localAt)) {
      pushToast('请选择有效的执行时间', 'warn');
      return;
    }

    let repeat: ScheduleRepeat = { kind: 'once' };
    if (remRepeatKind === 'every') {
      const mins = Number(remEveryMinutes);
      if (!Number.isInteger(mins) || mins < 15) {
        pushToast('间隔重复至少需要 15 分钟的整数', 'warn');
        return;
      }
      repeat = { kind: 'every', minutes: mins };
    } else if (remRepeatKind === 'daily') {
      if (!remDailyHour.trim() || !remDailyMinute.trim()) {
        pushToast('每日重复需填写有效的小时 (0-23) 与分钟 (0-59)', 'warn');
        return;
      }
      const hour = Number(remDailyHour);
      const minute = Number(remDailyMinute);
      if (
        !Number.isInteger(hour) ||
        hour < 0 ||
        hour > 23 ||
        !Number.isInteger(minute) ||
        minute < 0 ||
        minute > 59
      ) {
        pushToast('每日重复时间需为合法的小时 (0-23) 与分钟 (0-59)', 'warn');
        return;
      }
      repeat = { kind: 'daily', hour, minute };
    }

    const startCreateGen = createGenRef.current;
    setBusy(true);
    try {
      await createScheduleReminder({ conversation: conv, text, localAt, repeat });
      pushToast('已创建新提醒', 'success');
      if (createGenRef.current === startCreateGen) {
        if (tabMountedRef.current) setRemText('');
        if (mountedRef.current) setCreateOpen(false);
      }
      await onRefreshUpcoming();
    } catch (err) {
      pushToast(formatErrorMessage(err, '创建提醒失败'), 'danger');
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const filteredEntries = useMemo(() => {
    const needle = search.trim().toLowerCase();
    return entries.filter((entry) => {
      if (kindFilter !== 'all' && entry.kind !== kindFilter) return false;
      if (!needle) return true;
      return (
        entry.id.toLowerCase().includes(needle) ||
        (entry.conversation || '').toLowerCase().includes(needle) ||
        entry.action.toLowerCase().includes(needle)
      );
    });
  }, [entries, kindFilter, search]);

  return (
    <div className="space-y-4">
      {createOpen && (
        <Card className="space-y-3 p-4 text-compact">
          <div className="font-semibold text-fg">创建定时提醒</div>
          <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
            <div className="space-y-1">
              <label htmlFor={`${fieldIdPrefix}-rem-conv`} className="block text-fg-secondary">
                目标会话
              </label>
              <TextInput
                id={`${fieldIdPrefix}-rem-conv`}
                type="text"
                mono
                list="sched-conversations"
                value={remConv}
                onChange={(e) => {
                  createGenRef.current += 1;
                  setRemConv(e.target.value);
                }}
                placeholder="group:<群号> 或 private:<QQ号>"
              />
              <datalist id="sched-conversations">
                {conversations.map((c) => (
                  <option key={c.key} value={c.key} />
                ))}
              </datalist>
            </div>
            <div className="space-y-1">
              <label htmlFor={`${fieldIdPrefix}-rem-at`} className="block text-fg-secondary">
                首次执行（按运行区 {zoneLabel}）
              </label>
              <TextInput
                id={`${fieldIdPrefix}-rem-at`}
                type="datetime-local"
                value={remLocalAt}
                onChange={(e) => {
                  createGenRef.current += 1;
                  setRemLocalAt(e.target.value);
                }}
              />
            </div>
            <div className="space-y-1">
              <label htmlFor={`${fieldIdPrefix}-rem-repeat`} className="block text-fg-secondary">
                重复规则
              </label>
              <Select
                id={`${fieldIdPrefix}-rem-repeat`}
                value={remRepeatKind}
                onChange={(e) => {
                  createGenRef.current += 1;
                  setRemRepeatKind(
                    e.target.value === 'every' || e.target.value === 'daily'
                      ? e.target.value
                      : 'once',
                  );
                }}
              >
                <option value="once">仅一次</option>
                <option value="every">每隔 N 分钟（≥15）</option>
                <option value="daily">每日定时</option>
              </Select>
            </div>
            {remRepeatKind === 'every' && (
              <div className="space-y-1">
                <label htmlFor={`${fieldIdPrefix}-rem-every`} className="block text-fg-secondary">
                  间隔分钟数
                </label>
                <TextInput
                  id={`${fieldIdPrefix}-rem-every`}
                  type="number"
                  min={15}
                  value={remEveryMinutes}
                  onChange={(e) => {
                    createGenRef.current += 1;
                    setRemEveryMinutes(e.target.value);
                  }}
                />
              </div>
            )}
            {remRepeatKind === 'daily' && (
              <div className="grid grid-cols-2 gap-2">
                <div className="space-y-1">
                  <label htmlFor={`${fieldIdPrefix}-rem-hour`} className="block text-fg-secondary">
                    小时 (0-23)
                  </label>
                  <TextInput
                    id={`${fieldIdPrefix}-rem-hour`}
                    type="number"
                    min={0}
                    max={23}
                    value={remDailyHour}
                    onChange={(e) => {
                      createGenRef.current += 1;
                      setRemDailyHour(e.target.value);
                    }}
                  />
                </div>
                <div className="space-y-1">
                  <label htmlFor={`${fieldIdPrefix}-rem-min`} className="block text-fg-secondary">
                    分钟 (0-59)
                  </label>
                  <TextInput
                    id={`${fieldIdPrefix}-rem-min`}
                    type="number"
                    min={0}
                    max={59}
                    value={remDailyMinute}
                    onChange={(e) => {
                      createGenRef.current += 1;
                      setRemDailyMinute(e.target.value);
                    }}
                  />
                </div>
              </div>
            )}
          </div>
          <div className="block space-y-1">
            <label htmlFor={`${fieldIdPrefix}-rem-text`} className="block text-fg-secondary">
              提醒内容（{unicodeScalarLength(remText.trim())} / 500 Unicode 字符）
            </label>
            <TextInput
              id={`${fieldIdPrefix}-rem-text`}
              type="text"
              value={remText}
              onChange={(e) => {
                createGenRef.current += 1;
                setRemText(e.target.value);
              }}
              placeholder="输入到期时投递给 HER 的提醒事项…"
            />
          </div>
          <div className="flex justify-end gap-2">
            <Button size="sm" variant="ghost" onClick={() => setCreateOpen(false)}>
              取消
            </Button>
            <Button
              size="sm"
              variant="primary"
              disabled={busy}
              onClick={() => void handleCreateReminder()}
            >
              确认创建
            </Button>
          </div>
        </Card>
      )}

      {editingEntry && (
        <Card className="space-y-3 border-accent-border bg-accent-soft/30 p-4 text-compact">
          <div className="font-semibold text-fg">
            编辑日程：{editingEntry.id}
          </div>
          <div className="grid gap-3 sm:grid-cols-2">
            {editingEntry.kind === 'reminder' && (
              <div className="space-y-1">
                <label htmlFor={`${fieldIdPrefix}-edit-text`} className="block text-fg-secondary">
                  提醒文本（{unicodeScalarLength(editText.trim())} / 500）
                </label>
                <TextInput
                  id={`${fieldIdPrefix}-edit-text`}
                  type="text"
                  value={editText}
                  onChange={(e) => {
                    editGenRef.current += 1;
                    setEditText(e.target.value);
                  }}
                />
              </div>
            )}
            <div className="space-y-1">
              <label htmlFor={`${fieldIdPrefix}-edit-at`} className="block text-fg-secondary">
                新触发时间（按运行区 {zoneLabel}）
              </label>
              <TextInput
                id={`${fieldIdPrefix}-edit-at`}
                type="datetime-local"
                value={editLocalAt}
                onChange={(e) => {
                  editGenRef.current += 1;
                  setEditLocalAt(e.target.value);
                }}
              />
            </div>
          </div>
          <div className="flex justify-end gap-2">
            <Button size="sm" variant="ghost" onClick={() => setEditingEntry(null)}>
              取消
            </Button>
            <Button size="sm" variant="primary" disabled={busy} onClick={() => void handleSaveEdit()}>
              保存修改
            </Button>
          </div>
        </Card>
      )}

      <Card>
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-hairline px-4 py-2.5">
          <div className="flex flex-wrap items-center gap-1.5 text-compact">
            {[
              ['all', '全部'],
              ['job', '系统任务'],
              ['reminder', '提醒'],
              ['reminderApproval', '群聊提醒待批'],
              ['sleep', '潜水定时'],
              ['replyCheck', '回复检查'],
              ['reachOut', '主动冒泡'],
            ].map(([id, label]) => (
              <button
                key={id}
                type="button"
                aria-pressed={kindFilter === id}
                onClick={() => setKindFilter(id)}
                className={`rounded-md px-2.5 py-1 text-compact ${
                  kindFilter === id
                    ? 'bg-accent-soft font-medium text-accent-fg'
                    : 'text-fg-secondary hover:bg-hover'
                }`}
              >
                {label}
              </button>
            ))}
          </div>
          <div className="relative w-full sm:w-64">
            <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-fg-muted" />
            <TextInput
              controlSize="sm"
              type="search"
              aria-label="搜索日程 ID、会话或动作"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder="搜索日程 ID、会话或动作…"
              className="pl-8"
            />
          </div>
        </div>
        <div className="relative overflow-x-auto">
          <table aria-label="即将执行与提醒" className="stacked-table w-full border-collapse text-left text-compact">
            <thead className="border-b border-hairline bg-subtle text-fg-muted max-md:sr-only">
              <tr>
                <th scope="col" className="px-4 py-2.5 font-medium">ID / 类别</th>
                <th scope="col" className="px-3 py-2.5 font-medium">创建方 / 会话</th>
                <th scope="col" className="px-3 py-2.5 font-medium">内容 / 动作</th>
                <th scope="col" className="px-3 py-2.5 font-medium">
                  下次执行 ({zoneLabel})<span className="sr-only"> / 重复</span>
                </th>
                <th scope="col" className="px-3 py-2.5 font-medium">
                  状态<span className="sr-only"> / 上次结果</span>
                </th>
                <th scope="col" className="px-4 py-2.5 text-right font-medium">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-hairline">
              {loading && entries.length === 0 ? (
                <SkeletonRows rows={4} cols={6} />
              ) : entries.length === 0 ? (
                <tr>
                  <td colSpan={6} className="p-4">
                    <EmptyState
                      title="暂无日程条目"
                      description="当前没有计划中的系统任务、提醒或会话计时器。"
                      action={
                        <Button size="sm" variant="primary" onClick={() => setCreateOpen(true)}>
                          新建提醒
                        </Button>
                      }
                    />
                  </td>
                </tr>
              ) : filteredEntries.length === 0 ? (
                <tr>
                  <td colSpan={6} className="p-4">
                    <EmptyState
                      title="没有匹配的日程条目"
                      description="尝试清空搜索词或重置类别筛选。"
                      action={
                        <Button
                          size="sm"
                          variant="secondary"
                          onClick={() => {
                            setKindFilter('all');
                            setSearch('');
                          }}
                        >
                          清空筛选
                        </Button>
                      }
                    />
                  </td>
                </tr>
              ) : (
                filteredEntries.map((entry) => (
                  <tr key={entry.id} className="hover:bg-hover/60">
                    <td className="px-4 py-2.5">
                      <div className="font-mono font-medium text-fg">
                        {entry.id}
                      </div>
                      <div className="text-micro text-fg-muted">
                        {KIND_LABELS[entry.kind] || entry.kind}
                      </div>
                    </td>
                    <td className="px-3 py-2.5">
                      <Badge tone={entry.creator === 'her' ? 'accent' : 'neutral'}>
                        {entry.creator === 'her' ? 'HER' : entry.creator}
                      </Badge>
                      <div className="mt-1 font-mono text-micro text-fg-secondary">
                        {entry.conversation || '全局'}
                      </div>
                      {(entry.targetName || entry.targetUserId) && (
                        <div className="mt-0.5 text-micro text-fg-muted">
                          @{entry.targetName || entry.targetUserId}
                          {entry.targetName && entry.targetUserId ? ` (${entry.targetUserId})` : ''}
                        </div>
                      )}
                    </td>
                    <td className="col-span-2 max-w-xs wrap-anywhere px-3 py-2.5 text-fg md:min-w-36">
                      {entry.action}
                    </td>
                    <td data-label={`下次执行 (${zoneLabel})`} className="px-3 py-2.5 text-micro">
                      <div className="tabular-nums text-fg">
                        {formatRuntimeTime(entry.nextRunAt, timeZone)}
                      </div>
                      <div className="text-fg-muted">{entry.repeat}</div>
                    </td>
                    <td data-label="状态" className="px-3 py-2.5">
                      <Badge
                        tone={
                          entry.status === 'running' || entry.status === 'active'
                            ? 'success'
                            : entry.status === 'paused' || entry.status === 'disabled'
                              ? 'neutral'
                              : 'warn'
                        }
                      >
                        {entry.status}
                      </Badge>
                      {entry.lastResult && (
                        <div className="mt-1 text-micro text-fg-muted">
                          {entry.lastResult.summary}
                        </div>
                      )}
                    </td>
                    <td className="col-span-2 px-4 py-2.5 text-right">
                      <div className="inline-flex items-center justify-end gap-1 max-md:flex-wrap md:whitespace-nowrap">
                        {entry.actions.includes('approve') && (
                          <Button
                            size="sm"
                            variant="primary"
                            disabled={busy}
                            onClick={() => handleScheduleAction(entry, 'approve')}
                          >
                            批准
                          </Button>
                        )}
                        {entry.actions.includes('deny') && (
                          <Button
                            size="sm"
                            variant="danger"
                            disabled={busy}
                            onClick={() => handleScheduleAction(entry, 'deny')}
                          >
                            拒绝
                          </Button>
                        )}
                        {entry.actions.includes('run') &&
                          entry.id !== 'system:console-restart' && (
                            <Button
                              size="sm"
                              variant="secondary"
                              disabled={busy}
                              onClick={() => handleScheduleAction(entry, 'run')}
                            >
                              <Play className="h-3 w-3" />
                              立即运行
                            </Button>
                          )}
                        {entry.actions.includes('pause') && (
                          <Button
                            size="sm"
                            variant="ghost"
                            disabled={busy}
                            onClick={() => handleScheduleAction(entry, 'pause')}
                          >
                            <Pause className="h-3 w-3" />
                            暂停
                          </Button>
                        )}
                        {entry.actions.includes('resume') && (
                          <Button
                            size="sm"
                            variant="ghost"
                            disabled={busy}
                            onClick={() => handleScheduleAction(entry, 'resume')}
                          >
                            恢复
                          </Button>
                        )}
                        {entry.actions.includes('edit') && (
                          <Button
                            size="sm"
                            variant="ghost"
                            disabled={busy}
                            onClick={() => handleScheduleAction(entry, 'edit')}
                          >
                            编辑
                          </Button>
                        )}
                        {entry.actions.includes('cancel') && (
                          <Button
                            size="sm"
                            variant="danger"
                            disabled={busy}
                            onClick={() => handleScheduleAction(entry, 'cancel')}
                          >
                            <Trash2 className="h-3 w-3" />
                            取消
                          </Button>
                        )}
                      </div>
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      </Card>

      <div className="grid gap-4 lg:grid-cols-2">
        <Card>
          <CardHeader
            title={
              <span className="inline-flex items-center gap-1.5">
                <History className="h-4 w-4 text-fg-secondary" />
                近期提醒历史 ({zoneLabel})
              </span>
            }
            subtitle="已触发提醒与迟到情况摘要"
          />
          <div className="max-h-72 divide-y divide-hairline overflow-y-auto text-compact">
            {history.length === 0 ? (
              <div className="px-4 py-6 text-center text-fg-muted">暂无提醒执行历史</div>
            ) : (
              history.map((h, i) => (
                <div key={`${h.id}-${h.at}-${i}`} className="space-y-1 px-4 py-2.5">
                  <div className="flex items-center justify-between gap-2">
                    <span className="font-mono text-fg">{h.conversation}</span>
                    <span className="tabular-nums text-micro text-fg-muted">
                      {formatRuntimeTime(h.at, timeZone)}
                    </span>
                  </div>
                  <div className="flex items-center justify-between gap-2">
                    <span className="break-all text-fg-secondary">{h.summary}</span>
                    {h.late && <Badge tone="warn">延迟触发</Badge>}
                  </div>
                </div>
              ))
            )}
          </div>
        </Card>

        <Card>
          <CardHeader
            title={
              <span className="inline-flex items-center gap-1.5">
                <CalendarClock className="h-4 w-4 text-accent-fg" />
                日程与时区实时设置
              </span>
            }
            subtitle="对应 schedule 分组注册设置项，修改后通过底部栏统一保存"
          />
          <div className="divide-y divide-hairline">
            {scheduleSettings.length === 0 ? (
              <div className="px-4 py-6 text-center text-compact text-fg-muted">未加载到 schedule 设置项</div>
            ) : (
              scheduleSettings.map((setting) => (
                <div
                  key={setting.key}
                  className="p-4"
                >
                  <SettingField
                    setting={setting}
                    draftValue={dirtyDrafts[setting.key]}
                    onDraftChange={(val) => onDraftChange(setting.key, val)}
                    onReset={() => onResetSetting(setting)}
                  />
                </div>
              ))
            )}
          </div>
        </Card>
      </div>
    </div>
  );
};
