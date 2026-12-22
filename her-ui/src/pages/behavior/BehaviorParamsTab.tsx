import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { AlertTriangle, ChevronDown, ChevronRight, RefreshCw, Sliders } from 'lucide-react';
import { SettingItemView } from '../../api/client';
import {
  fetchSocialV2Activity,
  fetchStatusDetail,
  resetSocialV2,
  saveMode,
  saveRoleMode,
  setSocialV2Activity,
  StatusDetail,
} from '../../api/config';
import { EmptyState, SearchInput, SegmentedControl } from '../../components/ConsoleWidgets';
import {
  Badge,
  Button,
  Callout,
  Card,
  CardHeader,
  Select,
  SettingField,
  Switch,
  TextInput,
} from '../../components/Primitives';
import { useConsole, usePageEditor } from '../../stores/consoleStore';
import { formatAppliesLabel, formatErrorMessage } from '../../utils/format';
import {
  ExtraDirtySource,
  settingValuesEqual,
  useSettingsDrafts,
} from '../../utils/herHelpers';
import { indexSettings, settingMatcher } from '../../utils/settingSearch';
import { MODE_OPTIONS } from '../../utils/participationMode';

function isAdvancedBehaviorSetting(item: SettingItemView): boolean {
  if (item.group === 'turn engine' || item.group === 'alerts') return true;
  return item.key.startsWith('proactive.');
}

export const BehaviorParamsTab: React.FC = () => {
  const {
    settings, settingsAvailable, authLoading, navigate, jumpToSetting, refreshLiveData, openConfirm, pushToast,
  } = useConsole();

  const [statusDetail, setStatusDetail] = useState<StatusDetail | null>(null);
  const [socialPaused, setSocialPaused] = useState<boolean | null>(null);
  const [loadingRuntime, setLoadingRuntime] = useState(true);
  const [runtimeError, setRuntimeError] = useState<string | null>(null);

  const [modeDraft, setModeDraft] = useState<string>('mimic');
  const [presetDraft, setPresetDraft] = useState<string>('');
  const [savingMode, setSavingMode] = useState(false);
  const [togglingRoleMode, setTogglingRoleMode] = useState(false);
  const [togglingActivity, setTogglingActivity] = useState(false);
  usePageEditor(savingMode || togglingRoleMode || togglingActivity);

  const [toolSearch, setToolSearch] = useState('');
  const [toolFilter, setToolFilter] = useState<'all' | 'on' | 'off' | 'modified'>('all');
  const [showAdvanced, setShowAdvanced] = useState(false);

  const mountedRef = useRef(true);
  const loadSeqRef = useRef(0);
  const statusDetailRef = useRef<StatusDetail | null>(null);
  const modeDraftRef = useRef(modeDraft);
  const presetDraftRef = useRef(presetDraft);

  useEffect(() => {
    statusDetailRef.current = statusDetail;
    modeDraftRef.current = modeDraft;
    presetDraftRef.current = presetDraft;
  }, [statusDetail, modeDraft, presetDraft]);

  const loadRuntimeState = useCallback(
    async (opts?: { preserveDrafts?: boolean }) => {
      const seq = ++loadSeqRef.current;
      setLoadingRuntime(true);
      try {
        const [statusRes, activityRes] = await Promise.allSettled([
          fetchStatusDetail(),
          fetchSocialV2Activity(),
        ]);
        if (!mountedRef.current || seq !== loadSeqRef.current) return;

        const errors: string[] = [];
        if (statusRes.status === 'fulfilled') {
          const s = statusRes.value;
          const prevStatus = statusDetailRef.current;
          const wasModeDirty =
            prevStatus !== null &&
            (modeDraftRef.current !== prevStatus.mode ||
              (modeDraftRef.current === 'closed-agent' &&
                presetDraftRef.current !== (prevStatus.closedAgentPreset || '')));

          setStatusDetail(s);
          if (!opts?.preserveDrafts || !wasModeDirty) {
            setModeDraft(s.mode);
            setPresetDraft(s.closedAgentPreset || '');
          }
          if (activityRes.status !== 'fulfilled') {
            setSocialPaused(Boolean(s.socialV2Paused));
          }
        } else {
          errors.push(`状态读取失败：${formatErrorMessage(statusRes.reason)}`);
        }

        if (activityRes.status === 'fulfilled') {
          setSocialPaused(Boolean(activityRes.value.paused));
        } else {
          errors.push(`暂停状态读取失败：${formatErrorMessage(activityRes.reason)}`);
        }

        if (errors.length > 0) {
          const msg = errors.join('；');
          setRuntimeError(msg);
          pushToast(msg, 'danger');
        } else {
          setRuntimeError(null);
        }
      } finally {
        if (mountedRef.current && seq === loadSeqRef.current) {
          setLoadingRuntime(false);
        }
      }
    },
    [pushToast],
  );

  useEffect(() => {
    mountedRef.current = true;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadRuntimeState({ preserveDrafts: false });
      }
    });
    return () => {
      cancelled = true;
      mountedRef.current = false;
    };
  }, [loadRuntimeState]);

  const modeDirty =
    statusDetail !== null &&
    (modeDraft !== statusDetail.mode ||
      (modeDraft === 'closed-agent' && presetDraft !== (statusDetail.closedAgentPreset || '')));

  const handleSaveMode = useCallback(async () => {
    if (savingMode || statusDetail === null) return;
    setSavingMode(true);
    try {
      const preset = modeDraft === 'closed-agent' ? presetDraft.trim() : undefined;
      const res = await saveMode(modeDraft, preset);
      if (!mountedRef.current) return;
      pushToast(`运行模式已切换为 ${res.mode}`, 'success');
      await Promise.all([loadRuntimeState({ preserveDrafts: false }), refreshLiveData()]);
    } catch (err) {
      if (mountedRef.current) {
        pushToast(formatErrorMessage(err, '切换运行模式失败'), 'danger');
      }
    } finally {
      if (mountedRef.current) {
        setSavingMode(false);
      }
    }
  }, [savingMode, statusDetail, modeDraft, presetDraft, pushToast, loadRuntimeState, refreshLiveData]);

  const discardModeDraft = useCallback(() => {
    if (!statusDetailRef.current) return;
    setModeDraft(statusDetailRef.current.mode);
    setPresetDraft(statusDetailRef.current.closedAgentPreset || '');
  }, []);

  const extraModeDirty = useMemo<ExtraDirtySource | null>(() => {
    if (!modeDirty) return null;
    return {
      count: 1,
      label: '未应用的运行模式变更',
      onSave: handleSaveMode,
      onDiscard: discardModeDraft,
    };
  }, [modeDirty, handleSaveMode, discardModeDraft]);

  const index = useMemo(() => indexSettings(settings), [settings]);
  const behaviorSettings = useMemo(() => {
    const allowedGroups = new Set([
      'wake',
      'reply rhythm',
      'send limits',
      'tools',
      'media',
      'voice',
      'stickers',
      'alerts',
    ]);
    return index.map(({ item }) => item).filter((item) => allowedGroups.has(item.group));
  }, [index]);

  const { drafts, setDraft, handleReset } = useSettingsDrafts(behaviorSettings, '行为参数', {
    extraDirty: extraModeDirty,
    checkLiveBaseline: true,
  });

  const wakeAndReplySettings = useMemo(
    () =>
      behaviorSettings.filter(
        (s) => !isAdvancedBehaviorSetting(s) && (s.group === 'wake' || s.group === 'reply rhythm'),
      ),
    [behaviorSettings],
  );

  const sendSettings = useMemo(
    () =>
      behaviorSettings.filter((s) => !isAdvancedBehaviorSetting(s) && s.group === 'send limits'),
    [behaviorSettings],
  );

  const toolIndex = useMemo(
    () => index.filter(({ item }) => item.group === 'tools'),
    [index],
  );
  const toolSettings = useMemo(() => {
    const matches = settingMatcher(index, toolSearch);
    return toolIndex
      .filter((entry) => {
        const { item } = entry;
        const effectiveVal =
          drafts[item.key] !== undefined ? drafts[item.key] : item.value;
        if (toolFilter === 'on' && effectiveVal !== true) return false;
        if (toolFilter === 'off' && effectiveVal !== false) return false;
        if (toolFilter === 'modified' && settingValuesEqual(item.value, item.default)) return false;
        return matches(entry);
      })
      .map((entry) => entry.item);
  }, [index, toolIndex, toolSearch, drafts, toolFilter]);

  const mediaVoiceStickerSettings = useMemo(
    () =>
      behaviorSettings.filter(
        (s) => s.group === 'media' || s.group === 'voice' || s.group === 'stickers',
      ),
    [behaviorSettings],
  );

  const advancedSettings = useMemo(
    () => behaviorSettings.filter((s) => isAdvancedBehaviorSetting(s)),
    [behaviorSettings],
  );

  const handleRoleModeChange = async (next: 'silent' | 'active') => {
    if (togglingRoleMode || statusDetail === null || statusDetail.roleMode === next) return;
    setTogglingRoleMode(true);
    try {
      const res = await saveRoleMode(next);
      if (!mountedRef.current) return;
      pushToast(`角色参与度已切换为 ${res.roleMode ?? next}`, 'success');
      await Promise.all([loadRuntimeState({ preserveDrafts: true }), refreshLiveData()]);
    } catch (err) {
      if (mountedRef.current) {
        pushToast(formatErrorMessage(err, '切换角色参与度失败'), 'danger');
      }
    } finally {
      if (mountedRef.current) {
        setTogglingRoleMode(false);
      }
    }
  };

  const handleToggleActivity = async (nextPaused: boolean) => {
    if (togglingActivity) return;
    setTogglingActivity(true);
    try {
      const res = await setSocialV2Activity(nextPaused);
      if (!mountedRef.current) return;
      setSocialPaused(res.paused);
      pushToast(res.paused ? '已暂停社交运行时调度' : '已恢复社交运行时调度', 'success');
      await refreshLiveData();
    } catch (err) {
      if (mountedRef.current) {
        pushToast(formatErrorMessage(err, '更新暂停状态失败'), 'danger');
      }
    } finally {
      if (mountedRef.current) {
        setTogglingActivity(false);
      }
    }
  };

  const handleResetSocialV2 = () => {
    openConfirm({
      title: '确认重置社交状态（socialV2）？',
      description:
        '此操作将调用 POST /api/socialV2/reset：\n• 清空社交状态记录与唤醒排程缓存\n• 丢弃已入队的待处理提示词\n• 结束并注销全部活动会话及会话令牌\n• 解除当前社交暂停状态（仅选定运行时可用）\n\n确定要继续执行重置吗？',
      confirmLabel: '确认重置',
      danger: true,
      onConfirm: async () => {
        try {
          await resetSocialV2();
          if (!mountedRef.current) return;
          pushToast('已重置社交运行时状态', 'success');
          await Promise.all([loadRuntimeState({ preserveDrafts: true }), refreshLiveData()]);
        } catch (err) {
          if (mountedRef.current) {
            pushToast(formatErrorMessage(err, '重置社交状态失败'), 'danger');
          }
        }
      },
    });
  };

  const renderSettingCardItem = (item: SettingItemView) => (
    <div
      key={item.key}
      data-tool-key={item.group === 'tools' ? item.key : undefined}
      className="rounded-md border border-hairline bg-subtle/35 p-3"
    >
      <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          <Badge tone="neutral">{formatAppliesLabel(item.applies)}</Badge>
          {!settingValuesEqual(item.value, item.default) && (
            <Badge tone="accent">已自定义</Badge>
          )}
          {item.overriddenBy?.source && (
            <Badge tone="warn">覆盖: {item.overriddenBy.source}</Badge>
          )}
        </div>
        <button
          type="button"
          onClick={() => jumpToSetting(item.key)}
          className="text-micro font-medium text-accent-fg hover:underline"
        >
          在设置库中定位
        </button>
      </div>
      <SettingField
        setting={item}
        draftValue={drafts[item.key]}
        onDraftChange={(next) => setDraft(item.key, next)}
        onReset={() => handleReset(item.key)}
      />
    </div>
  );

  const currentRoleMode = statusDetail?.roleMode === 'silent' ? 'silent' : 'active';
  const hasKnownModeOption = MODE_OPTIONS.some((opt) => opt.value === modeDraft);

  return (
    <div className="space-y-4">
      <Card className="p-4">
        <CardHeader
          title="运行模式、参与度与活动状态"
          subtitle="实时控制运行时模式、角色是否主动发言，以及社交调度暂停开关"
          actions={
            <Button
              size="sm"
              variant="secondary"
              disabled={loadingRuntime}
              onClick={() => void loadRuntimeState({ preserveDrafts: true })}
            >
              <RefreshCw className={`h-3.5 w-3.5 ${loadingRuntime ? 'animate-spin' : ''}`} />
              刷新状态
            </Button>
          }
        />

        {runtimeError && (
          <Callout tone="danger" role="alert" compact className="mb-3">
            {runtimeError}
          </Callout>
        )}

        <div className="grid gap-4 md:grid-cols-2">
          <div className="space-y-3 rounded-md border border-hairline bg-subtle/30 p-3">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span className="text-compact font-semibold text-fg">运行模式</span>
              <div className="flex items-center gap-1.5">
                <Badge tone="accent">{statusDetail?.mode || '—'}</Badge>
              </div>
            </div>

            <div className="space-y-2">
              <Select
                aria-label="选择运行模式"
                value={modeDraft}
                disabled={savingMode || statusDetail === null}
                onChange={(e) => setModeDraft(e.target.value)}
              >
                {!hasKnownModeOption && (
                  <option value={modeDraft}>{modeDraft}</option>
                )}
                {MODE_OPTIONS.map((opt) => (
                  <option key={opt.value} value={opt.value}>
                    {opt.label}
                  </option>
                ))}
              </Select>

              {modeDraft === 'closed-agent' && (
                <div>
                  <label
                    htmlFor="behavior-closed-agent-preset"
                    className="mb-1 block text-micro text-fg-muted"
                  >
                    closed-agent 预设
                  </label>
                  <TextInput
                    id="behavior-closed-agent-preset"
                    type="text"
                    value={presetDraft}
                    disabled={savingMode || statusDetail === null}
                    onChange={(e) => setPresetDraft(e.target.value)}
                    placeholder="输入预设 ID（可选）"
                  />
                </div>
              )}

              <div className="flex items-center justify-between gap-2 pt-1">
                <span className="text-micro text-fg-muted">
                  通过 POST /api/mode 立即下发。
                </span>
                <Button
                  size="sm"
                  variant="primary"
                  disabled={savingMode || statusDetail === null || !modeDirty}
                  onClick={() => void handleSaveMode()}
                >
                  {savingMode ? '应用中…' : '应用运行模式'}
                </Button>
              </div>
            </div>
          </div>

          <div className="space-y-3 rounded-md border border-hairline bg-subtle/30 p-3">
            <div className="space-y-1.5">
              <div className="flex items-center justify-between gap-2">
                <span className="text-compact font-semibold text-fg">
                  角色参与模式（roleMode）
                </span>
                <Badge tone={currentRoleMode === 'active' ? 'success' : 'warn'}>
                  {currentRoleMode === 'active' ? '主动参与' : '静默观察'}
                </Badge>
              </div>
              <SegmentedControl
                value={currentRoleMode}
                disabled={togglingRoleMode || statusDetail === null}
                onChange={(next) => void handleRoleModeChange(next)}
                options={[
                  { value: 'active', label: 'active · 主动发言' },
                  { value: 'silent', label: 'silent · 静默观察' },
                ]}
              />
            </div>

            <div className="flex items-center justify-between gap-3 border-t border-hairline pt-2.5">
              <div>
                <div className="text-compact font-semibold text-fg">
                  暂停社交调度（socialV2）
                </div>
                <div className="text-micro text-fg-muted">
                  {socialPaused
                    ? '当前处于暂停状态，仅保留人工与控制面操作。'
                    : '当前正常监听并响应会话。'}
                </div>
              </div>
              <Switch
                checked={socialPaused === true}
                disabled={togglingActivity || socialPaused === null}
                onChange={(next) => void handleToggleActivity(next)}
                label="暂停社交调度"
              />
            </div>
          </div>
        </div>
      </Card>

      <Card className="p-4">
        <CardHeader
          title="规则集（即将推出 · #22）"
          subtitle="计划用于按群组/好友编排可复用规则集；当前可先在下方参数区按全局设置调优。"
          actions={<Badge tone="neutral">规划占位</Badge>}
        />
        <p className="text-compact leading-relaxed text-fg-secondary">
          该卡位预留给即将到来的规则集功能（#22）。在此之前，对话级覆盖请在{' '}
          <button
            type="button"
            onClick={() => navigate('conversations')}
            className="font-medium text-accent-fg hover:underline"
          >
            会话面板
          </button>{' '}
          调整，全局参数可直接在下方各分组保存。
        </p>
      </Card>

      <Card className="p-4">
        <CardHeader
          title="唤醒与回复节奏"
          subtitle="wait.*、wake.* 与 reply rhythm 分组设置"
          actions={<Badge tone="neutral">{wakeAndReplySettings.length} 项</Badge>}
        />
        {wakeAndReplySettings.length === 0 ? (
          <EmptyState title="暂无唤醒或回复设置" description="请确认后端设置索引已就绪。" />
        ) : (
          <div className="grid gap-3 md:grid-cols-2">
            {wakeAndReplySettings.map(renderSettingCardItem)}
          </div>
        )}
      </Card>

      <Card className="p-4">
        <CardHeader
          title="发送与限流配额"
          subtitle="send limits 分组消息分段与速率上限设置"
          actions={<Badge tone="neutral">{sendSettings.length} 项</Badge>}
        />
        {sendSettings.length === 0 ? (
          <EmptyState title="暂无发送设置" />
        ) : (
          <div className="grid gap-3 md:grid-cols-2">
            {sendSettings.map(renderSettingCardItem)}
          </div>
        )}
      </Card>

      <Card className="p-4">
        <CardHeader
          title="工具开关（tools.*）"
          subtitle="按中英文名称、键名、说明或开关状态筛选"
          actions={
            <SegmentedControl
              value={toolFilter}
              onChange={setToolFilter}
              options={[
                { value: 'all', label: '全部' },
                { value: 'on', label: '已开启' },
                { value: 'off', label: '已关闭' },
                { value: 'modified', label: '非默认' },
              ]}
            />
          }
        />
        <div className="mb-3 max-w-sm">
          <SearchInput
            value={toolSearch}
            onChange={setToolSearch}
            placeholder="搜索 tools.* 键名或说明…"
          />
        </div>
        {settingsAvailable && (
          <p className="mb-3 text-compact text-fg-muted" aria-live="polite">
            显示 {toolSettings.length} / {toolIndex.length} 项
          </p>
        )}
        {!settingsAvailable && authLoading ? (
          <EmptyState title="正在加载工具开关" description="正在读取工具目录，请稍候。" />
        ) : !settingsAvailable ? (
          <EmptyState title="工具设置读取失败" description="暂时无法读取工具开关，请稍后重试。" />
        ) : toolIndex.length === 0 ? (
          <EmptyState title="暂无工具开关" description="当前设置目录中没有工具开关。" />
        ) : toolSettings.length === 0 ? (
          <EmptyState
            title="没有匹配的工具开关"
            description="尝试清空搜索词或切换状态筛选。"
            action={
              toolSearch || toolFilter !== 'all' ? (
                <Button
                  size="sm"
                  variant="secondary"
                  onClick={() => {
                    setToolSearch('');
                    setToolFilter('all');
                  }}
                >
                  清空筛选
                </Button>
              ) : undefined
            }
          />
        ) : (
          <div className="grid gap-3 md:grid-cols-2">
            {toolSettings.map(renderSettingCardItem)}
          </div>
        )}
      </Card>

      <Card className="p-4">
        <CardHeader
          title="媒体、语音与表情包参数"
          subtitle="media.*、voice.* 与 sticker.* 全局运行参数"
          actions={
            <Button
              size="sm"
              variant="secondary"
              onClick={() => navigate('memory', 'media')}
            >
              打开媒体与语音库
            </Button>
          }
        />
        {mediaVoiceStickerSettings.length === 0 ? (
          <EmptyState title="暂无媒体、语音或表情包设置" />
        ) : (
          <div className="grid gap-3 md:grid-cols-2">
            {mediaVoiceStickerSettings.map(renderSettingCardItem)}
          </div>
        )}
      </Card>

      <Card className="p-4">
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <Sliders className="h-4 w-4 text-fg-muted" />
            <div>
              <h2 className="text-section font-semibold text-fg">
                高级参数（主动发言与告警）
              </h2>
              <p className="text-compact text-fg-muted">
                包含 proactive.* 与 alerts 组共 {advancedSettings.length} 项设置
              </p>
            </div>
          </div>
          <Button
            size="sm"
            variant="ghost"
            onClick={() => setShowAdvanced((prev) => !prev)}
          >
            {showAdvanced ? (
              <>
                <ChevronDown className="h-3.5 w-3.5" />
                收起高级参数
              </>
            ) : (
              <>
                <ChevronRight className="h-3.5 w-3.5" />
                展开高级参数
              </>
            )}
          </Button>
        </div>
        {showAdvanced && (
          <div className="mt-4 grid gap-3 md:grid-cols-2">
            {advancedSettings.map(renderSettingCardItem)}
          </div>
        )}
      </Card>

      <Card danger className="p-4">
        <CardHeader
          title="危险操作"
          subtitle="重置 socialV2 运行时状态（不会删除持久化记忆库与设置）"
          actions={<AlertTriangle className="h-4 w-4 text-danger-fg" />}
        />
        <div className="flex flex-wrap items-center justify-between gap-3">
          <p className="text-compact leading-relaxed text-fg-secondary">
            将清空运行时缓存、丢弃待处理提示词、注销活动会话并恢复暂停开关。该端点仅在选定运行时模式下可用。
          </p>
          <Button size="sm" variant="danger" onClick={handleResetSocialV2}>
            重置 socialV2 状态
          </Button>
        </div>
      </Card>
    </div>
  );
};
