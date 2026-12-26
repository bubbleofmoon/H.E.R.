import { useId } from 'react';
import type { AutomaticVisualInputStatus, ConversationSettingsListResponse, ModelRoutesResponse } from '../api/run';
import { useConsole } from '../stores/consoleStore';
import { searchPermissions } from '../utils/searchPermissions';
import { Select } from './Primitives';

const visualKey = 'conversation.automaticVisualInput';
const fieldKeys = ['conversation.search', 'conversation.temporary', visualKey] as const;
export const routePolicyKey = 'conversation.route';
export const policyKeys = [routePolicyKey, ...fieldKeys] as const;
type FieldKey = typeof fieldKeys[number];
type PolicyKey = typeof policyKeys[number];
type PolicyValue = { stored: string; storedNone: boolean; value: string; revision?: string; visualStatus?: string };
export type PolicyDrafts = Partial<Record<PolicyKey, { choice: string; baseline: PolicyValue }>>;
export type PolicyValues = Partial<Record<PolicyKey, PolicyValue>>;

export function matchesPolicy(saved: PolicyValue | undefined, baseline: PolicyValue) {
  return saved?.stored === baseline.stored && saved.storedNone === baseline.storedNone && saved.value === baseline.value &&
    saved.revision === baseline.revision;
}

export function policyChoiceSettled(key: PolicyKey, current: PolicyValue, choice: string) {
  return current.stored === choice && (key !== routePolicyKey || choice !== '' || current.storedNone);
}

const fields: Record<FieldKey, { label: string; options: Record<string, string>; hint: string }> = {
  'conversation.search': {
    label: '单会话检索限制',
    options: { route: '跟随路由', managed: '最多 Managed', off: 'Off（关闭检索）' },
    hint: 'Native 由服务商决定查询内容，Managed 由 HER 逐条校验。全局设置、路由、任务和授权都可能进一步限制检索。',
  },
  [visualKey]: {
    label: '自动附带图片和视频',
    options: { true: '开启', false: '关闭' },
    hint: '普通聊天和管理员代理可自动附带当前消息的原图和视频。拟人模式可附带本次唤醒实际展示的未读消息附件，以及本轮首次读到的新消息附件。图片工具权限和语音转文字设置独立生效。',
  },
  'conversation.temporary': {
    label: '单会话临时模式',
    options: { true: '开启', false: '关闭' },
    hint: '开启后保留当前会话的上下文，期间的新消息不会用于长期学习。关闭后也不会追溯学习这些消息，后续学习仍需授权。',
  },
};

export function conversationRow(view: ConversationSettingsListResponse, conversation: string) {
  if (!view.ok || view.storeError != null || !Array.isArray(view.conversations)) return;
  return view.conversations.find((row) => row?.conversation === conversation);
}

export function readPolicyValues(
  view: ConversationSettingsListResponse,
  conversation: string,
  rejected: PolicyValues,
): PolicyValues {
  const row = conversationRow(view, conversation);
  if (row?.admitted !== true) return {};
  const values: PolicyValues = {};
  for (const key of policyKeys) {
    const entry = row.settings?.[key];
    if (!entry || typeof entry.storedNone !== 'boolean') continue;
    const { stored, value, storedNone } = entry;
    if (stored !== null && stored !== value) continue;
    if (key === routePolicyKey) {
      if ((value !== null && (typeof value !== 'string' || !value)) ||
          (storedNone && (stored !== null || value !== null))) continue;
    } else if (storedNone || (key === 'conversation.search'
      ? typeof value !== 'string' || !Object.hasOwn(fields[key].options, value)
      : typeof value !== 'boolean')) continue;
    const revision = view.editRevisions?.[conversation]?.[key];
    if (revision !== undefined && (typeof revision !== 'string' || !revision)) continue;
    const current: PolicyValue = { stored: String(stored ?? ''), storedNone, value: String(value ?? ''), revision };
    if (key === visualKey) {
      current.visualStatus = visualStatus(row.automaticVisualInputStatus, value);
      if (!revision || !current.visualStatus || (stored === null && value !== true)) continue;
    }
    const stale = rejected[key];
    if (!stale || !matchesPolicy(current, stale)) values[key] = current;
  }
  return values;
}

function visualStatus(status: AutomaticVisualInputStatus | undefined, value: unknown) {
  if (status === 'enabled' && value === true) return '当前生效，首选路由支持。';
  if (status === 'disabled' && value === false) return '本会话已关闭。';
  if (status === 'globalDisabled') return '未生效，全局设置已禁止图片输入。';
  if (status === 'ineligibleRoute') return '未生效，首选路由不支持。';
}

export function ConversationPolicyFields({ current, drafts, firstRoute, onChange }: {
  current: PolicyValues;
  drafts: PolicyDrafts;
  firstRoute?: ModelRoutesResponse['routes'][number];
  onChange: (key: FieldKey, value: string) => void;
}) {
  const id = useId();
  const { settingsAvailable, settingsSearchPolicy } = useConsole();
  const search = current['conversation.search'];
  const preview = firstRoute && settingsAvailable && search
    ? searchPermissions(firstRoute, settingsSearchPolicy, search.value)
    : null;
  const searchDraft = drafts['conversation.search']?.choice;
  const nextPreview = preview && firstRoute && searchDraft !== undefined
    ? searchPermissions(firstRoute, settingsSearchPolicy, searchDraft || 'route')
    : null;
  return fieldKeys.map((key) => {
    const inputId = id + key;
    const { label, options, hint } = fields[key];
    const saved = current[key];
    const selected = drafts[key]?.choice ?? saved?.stored;
    let description = '当前值暂不可用。';
    if (saved) {
      const currentLabel = options[saved.value];
      const source = saved.stored ? '本会话指定' : key === visualKey ? '默认' : '继承全局';
      if (key === 'conversation.search') {
        description = `当前限制：${currentLabel}（${source}）。首选路由互动检索上限：${preview?.interactive ?? '不可用'}。${preview?.warning ?? ''}`;
        if (nextPreview) description += `草稿上限：${nextPreview.interactive}。${nextPreview.warning}`;
      } else if (key === visualKey) {
        description = `已保存为${currentLabel}（${source}）。${saved.visualStatus}`;
      } else {
        description = `当前${currentLabel}（${source}）。`;
      }
    }
    return (
      <div className="space-y-1" key={key}>
        <label htmlFor={inputId} className="block font-medium text-fg">{label}</label>
        <Select
          id={inputId}
          aria-describedby={inputId + '-hint'}
          disabled={!saved}
          value={selected ?? 'unavailable'}
          onChange={(e) => onChange(key, e.target.value)}
        >
          {!saved && <option value="unavailable">暂不可用</option>}
          <option value="">{key === visualKey ? '使用默认值（开启）' : '继承全局设置'}</option>
          {Object.entries(options).map(([value, text]) => <option key={value} value={value}>{text}</option>)}
        </Select>
        <p id={inputId + '-hint'} className="text-micro text-fg-muted">
          {description}{hint}
          {key === visualKey && (
            <strong className="block text-compact text-warn-fg">
              HER 自动附带时会把完整原文件发给模型服务商。文件可能包含视频原声，也可能带有拍摄位置等元数据。模型只理解画面。
            </strong>
          )}
        </p>
      </div>
    );
  });
}
