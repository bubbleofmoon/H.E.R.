import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ChevronDown, ChevronRight, Eye, RefreshCw } from 'lucide-react';
import { SocialV2PromptPreview, fetchSocialV2Prompt } from '../../api/her';
import {
  Badge,
  Button,
  Callout,
  Card,
  CardHeader,
  Select,
  SettingField,
} from '../../components/Primitives';
import { useConsole } from '../../stores/consoleStore';
import { formatErrorMessage } from '../../utils/format';
import { useSettingsDrafts } from '../../utils/herHelpers';

export const SimPromptTab: React.FC = () => {
  const { settings, conversations, globalMode } = useConsole();

  // Effective prompt preview
  const [manualPreviewKey, setManualPreviewKey] = useState('');
  const previewKey = manualPreviewKey || conversations[0]?.key || '';
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [previewData, setPreviewData] = useState<SocialV2PromptPreview | null>(null);
  const [openSections, setOpenSections] = useState<Record<string, boolean>>({
    modePrompt: true,
    participation: true,
    memory: true,
  });

  const mountedRef = useRef(true);
  const previewGenRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const promptSettings = useMemo(
    () => settings.filter((s) => s.group === 'prompt text' || s.key.startsWith('prompt.')),
    [settings],
  );

  const {
    drafts: settingDrafts,
    setDraft: setSettingDraft,
    handleReset: handleResetPromptSetting,
  } = useSettingsDrafts(promptSettings, '模式/行为提示词');

  const loadPreview = useCallback(async (key: string) => {
    const trimmed = key.trim();
    if (!trimmed) return;
    const gen = ++previewGenRef.current;
    setPreviewLoading(true);
    setPreviewError(null);
    try {
      const res = await fetchSocialV2Prompt(trimmed);
      if (!mountedRef.current || gen !== previewGenRef.current) return;
      setPreviewData(res);
    } catch (err) {
      if (!mountedRef.current || gen !== previewGenRef.current) return;
      setPreviewData(null);
      setPreviewError(formatErrorMessage(err, '获取生效提示词预览失败'));
    } finally {
      if (mountedRef.current && gen === previewGenRef.current) {
        setPreviewLoading(false);
      }
    }
  }, []);

  const resolvedModePrompt = useMemo(() => {
    if (!previewData) return null;
    const ownerItem = settings.find((s) => s.key === 'ownerQQ');
    const ownerRaw = ownerItem?.overriddenBy?.value ?? ownerItem?.value;
    const ownerStr =
      typeof ownerRaw === 'number' || typeof ownerRaw === 'string' ? String(ownerRaw).trim() : '';
    const isOwnerPrivate = Boolean(ownerStr && previewData.key === `private:${ownerStr}`);

    let settingKey: string | null = null;
    if (globalMode === 'chat') {
      settingKey = isOwnerPrivate ? 'prompt.mode.ownerPrivate' : 'prompt.mode.chat';
    } else if (globalMode === 'reserved2' || globalMode === 'simulation') {
      settingKey = isOwnerPrivate ? 'prompt.mode.reserved2Owner' : 'prompt.mode.reserved2';
    } else if (globalMode === 'closed-agent') {
      settingKey = isOwnerPrivate ? 'prompt.mode.closedAgent' : null;
    }
    if (!settingKey) {
      return {
        settingKey: null,
        isDraft: false,
        text:
          globalMode === 'closed-agent'
            ? `管理员代理模式 (${globalMode}) 仅向管理员私聊注入 prompt.mode.closedAgent，该会话不注入`
            : `当前模式 (${globalMode}) 不注入自有引擎 prompt.mode.* 文本`,
      };
    }
    const item = settings.find((s) => s.key === settingKey);
    const val = settingKey in settingDrafts ? settingDrafts[settingKey] : item?.value;
    const text = typeof val === 'string' && val.trim() ? val : '（未配置自定义模式提示词）';
    return {
      settingKey,
      isDraft: settingKey in settingDrafts,
      text,
    };
  }, [previewData, settings, globalMode, settingDrafts]);

  const toggleSection = (sec: string) => {
    setOpenSections((prev) => ({ ...prev, [sec]: !prev[sec] }));
  };

  return (
    <div className="space-y-4">
      <Card>
        <CardHeader
          title="模式提示词与行为规则文本 (/api/settings)"
          subtitle="HER 自有引擎及简报公共行为规则文本；修改后将在底部栏统一保存。"
        />
        <div className="grid grid-cols-1 gap-4 p-4 lg:grid-cols-2">
          {promptSettings.map((setting) => {
            const currentDraft =
              setting.key in settingDrafts ? settingDrafts[setting.key] : setting.value;
            return (
              <div
                key={setting.key}
                className="rounded-md border border-hairline p-3"
              >
                <SettingField
                  setting={setting}
                  draftValue={currentDraft}
                  onDraftChange={(val) => setSettingDraft(setting.key, val)}
                  onReset={() => handleResetPromptSetting(setting.key)}
                />
              </div>
            );
          })}
        </div>
      </Card>

      <Card>
        <CardHeader
          title={
            <span className="flex items-center gap-2">
              <Eye className="h-4 w-4 text-accent-fg" aria-hidden={true} />
              <span>当前生效提示词与上下文预览 (/api/socialV2/prompt)</span>
            </span>
          }
          subtitle="查看指定会话当前生效的 Mode prompt、参与规则、记忆摘要、黑话与表情包策略。"
          actions={
            <div className="flex items-center gap-2">
              <div className="shrink-0">
                <Select
                  controlSize="sm"
                  value={previewKey}
                  aria-label="选择提示词预览会话"
                  onChange={(e) => setManualPreviewKey(e.target.value)}
                >
                  {conversations.length === 0 && <option value="">暂无会话</option>}
                  {conversations.map((c) => (
                    <option key={c.key} value={c.key}>
                      {c.name ? `${c.name} (${c.key})` : c.key}
                    </option>
                  ))}
                </Select>
              </div>
              <Button
                size="sm"
                variant="secondary"
                disabled={previewLoading || !previewKey}
                onClick={() => void loadPreview(previewKey)}
              >
                <RefreshCw className={`h-3.5 w-3.5 ${previewLoading ? 'animate-spin' : ''}`} aria-hidden={true} />
                加载预览
              </Button>
            </div>
          }
        />
        <div className="space-y-2.5 p-4 text-compact">
          {previewError && (
            <Callout tone="danger" role="alert" compact>
              {previewError}
            </Callout>
          )}
          {!previewData ? (
            <div className="text-fg-muted">
              选择会话后点击「加载预览」以查看当前运行时拼接结果。
            </div>
          ) : (
            <div className="space-y-2">
              <div className="flex flex-wrap items-center gap-2 text-micro text-fg-secondary">
                <Badge tone="accent">{previewData.key}</Badge>
                <Badge tone="neutral">模式 {globalMode}</Badge>
                <span>时间：{previewData.time}</span>
                <span>角色：{previewData.role?.name || '（默认）'}</span>
                <span>未读 {previewData.unreadCount} · 近期 {previewData.recentCount}</span>
                <span>已启用工具 {previewData.enabledTools.length} 个</span>
              </div>

              {(
                [
                  {
                    id: 'modePrompt',
                    title: resolvedModePrompt?.settingKey
                      ? `当前模式提示词 (${resolvedModePrompt.settingKey}${resolvedModePrompt.isDraft ? ' · 草稿未保存' : ''})`
                      : '当前模式提示词 (prompt.mode.*)',
                    body: resolvedModePrompt?.text ?? '（无）',
                  },
                  { id: 'participation', title: '参与规则与会话上下文', body: previewData.participation },
                  { id: 'memory', title: '注入记忆块', body: previewData.memory || '（空）' },
                  {
                    id: 'slang',
                    title: `黑话词库提示 (${previewData.slang.enabled ? '启用' : '关闭'})`,
                    body: previewData.slang.block || '（空）',
                  },
                  {
                    id: 'stickers',
                    title: `表情包策略 (${previewData.stickers.total} 个)`,
                    body: `${previewData.stickers.strategy}\n\n${previewData.stickers.context}`.trim(),
                  },
                  {
                    id: 'tools',
                    title: '已启用工具与回复节奏',
                    body: JSON.stringify(
                      {
                        enabledTools: previewData.enabledTools,
                        replyTiming: previewData.replyTiming,
                        voices: previewData.voices,
                      },
                      null,
                      2,
                    ),
                  },
                ] as const
              ).map((sec) => {
                const isOpen = Boolean(openSections[sec.id]);
                return (
                  <div
                    key={sec.id}
                    className="rounded-md border border-hairline bg-subtle/30"
                  >
                    <button
                      type="button"
                      aria-expanded={isOpen}
                      onClick={() => toggleSection(sec.id)}
                      className="flex w-full items-center justify-between px-3 py-2 text-left font-medium text-fg"
                    >
                      <span>{sec.title}</span>
                      {isOpen ? (
                        <ChevronDown className="h-3.5 w-3.5 text-fg-muted" aria-hidden={true} />
                      ) : (
                        <ChevronRight className="h-3.5 w-3.5 text-fg-muted" aria-hidden={true} />
                      )}
                    </button>
                    {isOpen && (
                      <pre className="max-h-72 overflow-auto border-t border-hairline p-3 font-mono text-micro whitespace-pre-wrap text-fg-secondary">
                        {sec.body}
                      </pre>
                    )}
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </Card>
    </div>
  );
};
