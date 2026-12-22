import { type KeyboardEvent as ReactKeyboardEvent, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { ApiRequestError, getSessionRevision, fetchSettingsList, isSettingWriteLocked, resetSettingValue, saveSettingValue, SettingItemView } from '../api/client';
import { Timing, isTimingKey, publishTiming, readTiming, sameTiming, timingNotice, timingReview } from '../api/scheduleTiming';
import { useTimingRestore } from './useTimingRestore';
import { getSettingsWriteGen, subscribeSettingsRead } from '../api/system';
import { useConsole } from '../stores/consoleStore';
import { formatErrorMessage } from './format';
import {
  containsRedactedMarker,
  parseSafePositiveIntToken,
  unicodeScalarLength,
  utf8ByteLength,
  validateSettingDraft,
} from './settingValidation';

export { unicodeScalarLength, utf8ByteLength };

const SETTING_ZH_OVERRIDES: Record<string, { label: string; hint: string }> = {
  'memory.enabled': {
    label: '自动回忆',
    hint: '控制自动附带的记忆。长期记忆提取和历史摘要有各自的设置。',
  },
  'memory.autoFlush.enabled': {
    label: '计划 Digest 开关',
    hint: '控制每日 Digest 和定期积压检查。暂停的计划还需在调度页恢复。',
  },
  'memory.learning.mode': {
    label: '长期记忆提取',
    hint: '默认仅由计划 Digest 提取。允许共用时，摘要与 Digest 只有在可见范围、用途、模型和预算相容时才会合并。',
  },
  'memory.temporary': {
    label: '默认临时会话',
    hint: '保留本会话上下文，排除新消息的长期学习。',
  },
  'memory.digest.time': {
    label: '每日 Digest 时间',
    hint: '当地时间，需与备份至少相隔 30 分钟。',
  },
  'memory.digest.checkMinute': {
    label: 'Digest 检查分钟',
    hint: '每半小时内的分钟数。不得与每日重型任务同时启动。',
  },
  'memory.digest.dailyTokenCap': {
    label: 'Digest 每日用量上限',
    hint: '对 Digest 和可共用的提取应用此上限。由账本记录实际用量。',
  },
  'harness.summaries': {
    label: '历史摘要',
    hint: '为已完成的历史轮次准备摘要。关闭后保留已采用的检查点。',
  },
  'harness.preparation.enabled': {
    label: '后台检查点准备',
    hint: '空闲或窗口压力满足条件时准备检查点。会话请求不等待后台结果。',
  },
  'harness.preparation.exclusive': {
    label: '模型仅支持单个请求',
    hint: '模型一次只能处理一个请求时请开启。开启后 HER 会跳过后台检查点准备。',
  },
  'harness.preparation.dailyTokenCap': {
    label: '后台准备每日用量上限',
    hint: '同时预留估算输入和允许输出。设为 0 暂停准备；未知用量当天保留预留额度。',
  },
  'wake.turnHardCapMs': {
    label: 'Mimic 回合硬时限（毫秒）',
    hint: '恢复默认后根据观察和收尾时间计算。',
  },
  'wake.turnCeilingMs': {
    label: 'Mimic 绝对回合时限（毫秒）',
    hint: '从派发时计时。等待和重试都计入。',
  },
  'webSearch.mode': {
    label: '互动检索权限',
    hint: '继承路由选择、仅允许 Managed，或关闭。会话限制可进一步收紧。',
  },
  'webSearch.automation': {
    label: '自动唤醒检索权限',
    hint: '适用于定时和提醒。默认关闭。',
  },
  'harness.apiBaseUrl': {
    label: '模型接口地址（harness.apiBaseUrl）',
    hint: 'OpenAI 兼容接口地址，支持回环 HTTP 或 HTTPS（保留显式路径前缀如 /compatible-mode/v1，仅裸域名自动补全 /v1）；留空或恢复默认将回退至 dependencies.json。修改此地址后，原端点绑定的密钥将失效，需重新输入。',
  },
  'harness.model': {
    label: '默认会话模型（harness.model）',
    hint: '未设置 harness.routes 时回合引擎默认使用的中继模型 ID；每回合开始时读取。若两者均未设置则无法启动对话回合。',
  },
  'harness.routes': {
    label: '模型路由链（harness.routes）',
    hint: '按优先级排列的模型路由 JSON 数组（含 id、model 及可选 reasoningEffort、maxOutputTokens、retry429）。恢复默认则回退为单独使用 harness.model。',
  },
  'harness.firstRoute': {
    label: '首选起始路由（harness.firstRoute）',
    hint: '全局首选尝试的模型路由 ID，置顶于默认回退链首；对话级覆盖仍优先。',
  },
  'harness.decision.route': {
    label: '轻量决策路由（harness.decision.route）',
    hint: '用于群聊模糊消息唤醒判定与回合后好感度微调的单次低成本模型路由 ID；留空/重置则保持基线规则，不产生额外模型流量。',
  },
  'harness.decision.timeoutMs': {
    label: '决策路由单次超时（毫秒）',
    hint: '每次 Decision call 单次尝试的端到端超时上限（1000–15000 毫秒，默认 5000）。',
  },
  'harness.contextTokens': {
    label: '路由上下文窗口',
    hint: '用 JSON 对象按路由 ID 设置窗口，每条 1,000 至 10,000,000 Token。未列出的路由默认使用 64,000。',
  },
  'harness.historyShare': {
    label: '历史预算比例',
    hint: '取值 0.1 至 0.95。比例四舍五入到千分位后乘以路由窗口，再向下取整，得到上下文软阈值。',
  },
  'memory.digest.model': {
    label: '记忆摘要模型',
    hint: '记忆摘要任务使用的中继模型 ID；未设置时沿用默认会话模型，每次摘要运行时读取。',
  },
  'memory.digest.timeoutSecs': {
    label: '记忆摘要超时时间（秒）',
    hint: '单次会话记忆摘要遍历模型路由链的总超时秒数上限。',
  },
  'webSearch.model': {
    label: '网页检索辅助模型',
    hint: '用于执行网页联网搜索或摘要的指定模型 ID（留空时沿用默认配置）。',
  },
  'webSearch.provider': {
    label: '检索服务商',
    hint: '自动选择时按通道优先级尝试。指定服务商后只发送检查过的检索词。使用 Responses 需要指定网页检索辅助模型。',
  },
  'webSearch.providerOrder': {
    label: '网页检索通道优先级（webSearch.providerOrder）',
    hint: '按顺序依次尝试的网页检索通道（支持 deepseek、tavily、bing，至少保留 1 项且不可重复）；每次搜索实时读取。',
  },
  'webSearch.apiKey': {
    label: '网页检索 API 密钥（旧版兜底）',
    hint: '旧版单一 DeepSeek 检索密钥兜底（8–4096 字节可打印 ASCII，不含空格）；仅显示已设置状态，不回显原文。',
  },
  'webSearch.apiKeys.deepseek': {
    label: 'DeepSeek 检索密钥池（webSearch.apiKeys.deepseek）',
    hint: '与当前 DeepSeek 检索端点绑定的有序 API 密钥池（最多 32 个），遇到 429/401/403 自动轮换并冷却；仅显示已设置数量，不回显原文。',
  },
  'webSearch.apiKeys.tavily': {
    label: 'Tavily 检索密钥池（webSearch.apiKeys.tavily）',
    hint: '与 Tavily 检索端点绑定的有序 API 密钥池（最多 32 个），遇到 429/401/403 自动轮换并冷却；仅显示已设置数量，不回显原文。',
  },
  'harness.apiKey': {
    label: '对话模型接口 API 密钥（harness.apiKey）',
    hint: '仅写凭据（8–4096 字节可打印 ASCII，不含空格），与当前生效的模型接口地址绑定；当使用 dependencies.json 默认地址且未在设置库保存时，回退读取 config/harness-api-key。更改模型接口地址后需重新输入。',
  },
  'voiceTranscription.enabled': {
    label: '全局入站语音转文字（voiceTranscription.enabled）',
    hint: '默认对所有未单独覆盖的 mimic、chatonly 和 closed-agent 会话启用本地入站 QQ 语音转文字（默认关闭）。',
  },
  'voiceTranscription.emotionEnabled': {
    label: '入站语音情绪与事件提示（voiceTranscription.emotionEnabled）',
    hint: '启用入站语音转文字时，在模型读取消息时附带检测到的说话人语气与笑声等音频事件提示（默认开启，即时生效）。',
  },
  'voiceTranscription.helper': {
    label: '本地语音转写服务地址（voiceTranscription.helper）',
    hint: '本地语音转写助手的回环 HTTP 来源（http://<回环 IP>:<端口>，不含路径与参数）；留空或重置时回退至 dependencies.json 中的 voice 地址。',
  },
  'voiceTranscription.maxBytes': {
    label: '入站语音最大下载字节数（voiceTranscription.maxBytes）',
    hint: '允许下载进行转写的入站 QQ 语音文件体积上限（64 KiB–4 MiB，默认 1 MiB）。',
  },
  'voiceTranscription.maxSeconds': {
    label: '入站语音最长秒数（voiceTranscription.maxSeconds）',
    hint: '允许转写的入站 SILK 语音最长时长上限（1–60 秒，默认 60 秒）。',
  },
  'voiceTranscription.timeoutMs': {
    label: '入站语音转写超时（voiceTranscription.timeoutMs）',
    hint: '单条语音下载与本地转写的总超时毫秒数上限（1000–20000 毫秒，默认 8000 毫秒）。',
  },
  'socialV2.voice.tts.enabled': {
    label: '全局语音合成开关（socialV2.voice.tts.enabled）',
    hint: '默认对所有未单独覆盖的二代仿真会话开启本地语音合成（默认关闭）。',
  },
  'socialV2.voice.tts.endpoint': {
    label: '本地语音合成服务地址（socialV2.voice.tts.endpoint）',
    hint: '本地 GPT-SoVITS 服务的回环 HTTP 来源（如 http://127.0.0.1:9880，仅限本机回环 IP）。',
  },
  'socialV2.voice.tts.maxChars': {
    label: '语音合成最大字数（socialV2.voice.tts.maxChars）',
    hint: '单条合成语音允许的最大字符数上限（10–500，默认 200）；超出时自动退回文本发送。',
  },
  'socialV2.voice.tts.timeoutMs': {
    label: '语音合成超时（socialV2.voice.tts.timeoutMs）',
    hint: '单次本地语音合成请求的总超时毫秒数上限（2000–60000 毫秒，默认 30000 毫秒）。',
  },
  'socialV2.voice.tts.refAudioPath': {
    label: '合成参考音频路径（socialV2.voice.tts.refAudioPath）',
    hint: '位于当前运行时语音库或 resources 目录内的参考音频相对路径（禁止越界路径）。',
  },
  'socialV2.voice.tts.promptText': {
    label: '参考音频提示文本（socialV2.voice.tts.promptText）',
    hint: '与参考音频对应的文字内容，供本地语音合成引擎对齐音色与断句。',
  },
  'socialV2.voice.tts.promptLang': {
    label: '参考音频语种（socialV2.voice.tts.promptLang）',
    hint: '参考音频提示文本的语言代码（zh / en / ja / yue / ko，默认 zh）。',
  },
  'socialV2.voice.tts.textLang': {
    label: '合成文本目标语种（socialV2.voice.tts.textLang）',
    hint: '待合成语音正文的目标语言代码（auto / zh / en / ja / yue / ko，默认 auto）。',
  },
  'socialV2.voice.tts.emotionRefs': {
    label: '情绪参考音频映射（socialV2.voice.tts.emotionRefs）',
    hint: '按情绪（neutral / happy / sad / angry / gentle / playful）映射参考音频 { refAudioPath, promptText, promptLang? }；路径须位于语音库或 resources 目录内。',
  },
};

export function localizeSettingItem(item: SettingItemView): SettingItemView {
  const override = SETTING_ZH_OVERRIDES[item.key];
  if (!override) return item;
  return {
    ...item,
    label: override.label,
    hint: override.hint,
  };
}

export function normalizeEndpointDraftValue(
  item: Pick<SettingItemView, 'key' | 'kind'> | undefined,
  rawValue: unknown,
): unknown {
  if (
    (item?.kind.type === 'model endpoint' || item?.key === MODEL_ENDPOINT_KEY) &&
    typeof rawValue === 'string' &&
    rawValue === ''
  ) {
    return null;
  }
  return rawValue;
}

export function parseSettingDraftForSave(item: SettingItemView | undefined, rawValue: unknown): unknown {
  if (!item) return rawValue;
  if (item.kind.type === 'model endpoint' || item.key === MODEL_ENDPOINT_KEY) {
    return normalizeEndpointDraftValue(item, rawValue);
  }
  if (item.kind.type === 'loopback origin' && typeof rawValue === 'string' && rawValue === '') {
    return null;
  }
  if (
    (item.kind.type === 'integer' ||
      item.kind.type === 'number' ||
      item.kind.type === 'probability') &&
    typeof rawValue === 'string'
  ) {
    const trimmed = rawValue.trim();
    if (!trimmed) return rawValue;
    const n = Number(trimmed);
    return Number.isFinite(n) ? n : rawValue;
  }
  if (item.kind.type === 'owner id' && typeof rawValue === 'string') {
    const parsed = parseSafePositiveIntToken(rawValue.trim());
    return parsed !== null ? parsed : rawValue;
  }
  if (item.kind.type === 'route list') {
    let resolved: unknown = rawValue;
    if (typeof rawValue === 'string') {
      const text = rawValue.trim();
      if (!text) {
        throw new Error('请填写完整的路由 JSON 数组（如需清空请使用恢复默认）');
      }
      try {
        resolved = JSON.parse(text);
      } catch {
        throw new Error('路由配置必须是合法的 JSON 数组');
      }
      if (!Array.isArray(resolved)) {
        throw new Error('路由配置顶层必须是 JSON 数组 [...]');
      }
    }
    if (containsRedactedMarker(resolved)) {
      throw new Error('不能提交包含 [REDACTED] 脱敏占位符的路由配置，请填写完整数组');
    }
    return resolved;
  }
  if (item.kind.type === 'id list' && typeof rawValue === 'string') {
    return rawValue
      .split(/[\s,]+/)
      .map((s) => s.trim())
      .filter(Boolean)
      .map((token) => parseSafePositiveIntToken(token) ?? token);
  }
  if (item.kind.type === 'conversation list' && typeof rawValue === 'string') {
    return rawValue
      .split(/[\s,]+/)
      .map((s) => s.trim())
      .filter(Boolean);
  }
  if (item.kind.type === 'route tokens' || item.kind.type === 'emotion refs') {
    let resolved: unknown = rawValue;
    if (typeof rawValue === 'string') {
      const text = rawValue.trim();
      if (!text) {
        throw new Error('请输入合法的 JSON 对象（如 {}）');
      }
      try {
        resolved = JSON.parse(text);
      } catch {
        throw new Error(
          item.kind.type === 'emotion refs'
            ? '情绪参考映射必须是合法的 JSON 对象 {...}'
            : '上下文窗口配置必须是合法的 JSON 对象 {...}',
        );
      }
    }
    if (!resolved || typeof resolved !== 'object' || Array.isArray(resolved)) {
      throw new Error(
        item.kind.type === 'emotion refs'
          ? '情绪参考映射必须是情绪名到参考对象的 JSON 对象 {...}'
          : '上下文窗口配置必须是路由 ID 到整数的 JSON 对象 {...}',
      );
    }
    return resolved;
  }
  if (item.kind.type === 'ordered list' && Array.isArray(rawValue)) {
    return rawValue;
  }
  if (item.kind.type === 'password list' && Array.isArray(rawValue)) {
    return rawValue;
  }
  return rawValue;
}

export function isSettingDraftDirty(item: SettingItemView, draftValue: unknown): boolean {
  if (draftValue === undefined) return false;
  if (item.kind.type === 'password list') {
    return Array.isArray(draftValue) && draftValue.length > 0;
  }
  if (item.redacted && item.kind.type === 'route list') {
    return typeof draftValue === 'string' ? draftValue.trim().length > 0 : true;
  }
  if (item.kind.type === 'route tokens' || item.kind.type === 'emotion refs') {
    try {
      return !settingValuesEqual(parseSettingDraftForSave(item, draftValue), item.value);
    } catch {
      return true;
    }
  }
  if (
    item.kind.type === 'id list' ||
    item.kind.type === 'conversation list' ||
    item.kind.type === 'integer' ||
    item.kind.type === 'number' ||
    item.kind.type === 'probability' ||
    item.kind.type === 'owner id'
  ) {
    return !settingValuesEqual(parseSettingDraftForSave(item, draftValue), item.value);
  }
  return !settingValuesEqual(draftValue, item.value);
}

export interface ExtraDirtySource {
  count: number;
  label: string;
  hasValidationErrors?: boolean;
  prepareSave?: () => ((resolvedEndpoint?: string | null) => Promise<void>) | null;
  onSave: (resolvedEndpoint?: string | null) => Promise<void>;
  onDiscard: () => void;
}

export const MODEL_ENDPOINT_KEY = 'harness.apiBaseUrl';
export const MODEL_CREDENTIAL_KEYS = new Set(['harness.apiKey']);

export function canonicalModelEndpoint(url: unknown): string | undefined {
  if (typeof url !== 'string') return undefined;
  const trimmed = url.replace(/\/+$/, '');
  return trimmed.length > 0 ? trimmed : undefined;
}

export function resolveActiveModelEndpoint(
  items: SettingItemView[],
  overrideEndpoint?: unknown,
): string | undefined {
  const endpointItem = items.find((s) => s.key === MODEL_ENDPOINT_KEY);
  const fallback = canonicalModelEndpoint(endpointItem?.fallback?.value);
  if (overrideEndpoint !== undefined) {
    return canonicalModelEndpoint(overrideEndpoint) ?? fallback;
  }
  return canonicalModelEndpoint(endpointItem?.value) ?? fallback;
}

export function utf16Length(value: string): number {
  return value.length;
}

function hasControlOrLineSeparator(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code <= 0x1f || code === 0x7f || code === 0x2028 || code === 0x2029) {
      return true;
    }
  }
  return false;
}

export function isSingleLineWithin(value: string, maxUnits: number): boolean {
  return !hasControlOrLineSeparator(value) && utf16Length(value) <= maxUnits;
}

export function useLatestCallback<Args extends unknown[], R>(
  fn: (...args: Args) => R,
): (...args: Args) => R {
  const fnRef = useRef(fn);
  useLayoutEffect(() => {
    fnRef.current = fn;
  });
  return useCallback((...args: Args) => fnRef.current(...args), []);
}

function normalizeForSettingCompare(value: unknown): unknown {
  if (value === undefined || value === null || value === '') {
    return null;
  }
  if (Array.isArray(value)) {
    return value.map(normalizeForSettingCompare);
  }
  if (typeof value === 'object') {
    const obj = value as Record<string, unknown>;
    const sorted: Record<string, unknown> = {};
    for (const key of Object.keys(obj).sort()) {
      const normalized = normalizeForSettingCompare(obj[key]);
      if (normalized !== null) {
        sorted[key] = normalized;
      }
    }
    return sorted;
  }
  return value;
}

export function settingValuesEqual(a: unknown, b: unknown): boolean {
  return (
    JSON.stringify(normalizeForSettingCompare(a)) ===
    JSON.stringify(normalizeForSettingCompare(b))
  );
}

export async function haveCurrentSettings(items: SettingItemView[]): Promise<boolean> {
  const current = await fetchSettingsList();
  if (!current.ok || current.storeError || !Array.isArray(current.settings)) return false;
  return items.every((prior) => {
    const live = current.settings.find(({ key }) => key === prior.key);
    return live && prior.editRevision === live.editRevision && prior.source === live.source && Boolean(prior.redacted) === Boolean(live.redacted) &&
      settingValuesEqual(prior.stored, live.stored) && settingValuesEqual(prior.value, live.value);
  });
}

export async function requireCurrentSetting(baseline: SettingItemView | undefined): Promise<void> {
  if (!baseline || !await haveCurrentSettings([baseline])) {
    throw new Error('设置已在别处更改或暂不可读取。草稿已保留，请核对当前值。');
  }
}

export function formatSettingWriteError(item: SettingItemView | undefined, error: unknown, fallback: string) {
  if (error instanceof ApiRequestError && error.status === 409) {
    return '设置或模型接口已在别处更改。草稿已保留，请核对当前值。';
  }
  return item?.kind.type === 'password' || item?.kind.type === 'password list'
    ? fallback
    : formatErrorMessage(error, fallback);
}

export function useSettingsDrafts(
  items: SettingItemView[],
  labelPrefix: string,
  options: {
    manageDirtyBar?: boolean;
    extraDirty?: ExtraDirtySource | null;
    onSettled?: (keys: string[]) => void | Promise<void>;
    activeEndpoint?: string | null;
    checkLiveBaseline?: boolean;
  } = {},
) {
  const { settings, settingsAvailable, resetSetting, openConfirm, pushToast, refreshLiveData, setDirtyEntry } = useConsole();
  const currentTiming = useMemo(() => settingsAvailable ? readTiming(settings) : null, [settings, settingsAvailable]);
  const timingBase = useRef<Timing | null>(null);
  const editVersion = useRef(0);
  const [drafts, setDrafts] = useState<Record<string, unknown>>({});
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  const mountedRef = useRef(true);
  const itemsRef = useRef(items);
  const activeEndpointRef = useRef(options.activeEndpoint);
  const draftRevRef = useRef<Record<string, number>>({});
  const draftBaseRef = useRef<Record<string, SettingItemView>>({});
  const credentialEndpointRef = useRef<string | null>(null);
  const checkLiveBaseline = options.checkLiveBaseline === true;
  const manageDirtyBar = options.manageDirtyBar !== false;
  const extraDirty = options.extraDirty ?? null;
  const onSettledRef = useRef(options.onSettled);

  // An edit can arrive as soon as a newly loaded control is visible.
  useLayoutEffect(() => {
    itemsRef.current = items;
    activeEndpointRef.current = options.activeEndpoint;
    onSettledRef.current = options.onSettled;
  }, [items, options.activeEndpoint, options.onSettled]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (manageDirtyBar) {
        setDirtyEntry(null);
      }
    };
  }, [manageDirtyBar, setDirtyEntry]);

  const dirtyKeys = useMemo(
    () =>
      Object.entries(drafts)
        .filter(([key, val]) => {
          const item = items.find((s) => s.key === key);
          return item ? isSettingDraftDirty(item, val) : false;
        })
        .map(([key]) => key),
    [drafts, items],
  );

  const validationErrors = useMemo(() => {
    const errors: Record<string, string> = {};
    for (const key of dirtyKeys) {
      const item = items.find((s) => s.key === key);
      if (!item) continue;
      const err = validateSettingDraft(item, drafts[key]);
      if (err) {
        errors[key] = err;
      }
    }
    return errors;
  }, [dirtyKeys, drafts, items]);

  const hasValidationErrors = Object.keys(validationErrors).length > 0;

  const setDraft = useLatestCallback((key: string, value: unknown) => {
    const item = itemsRef.current.find((setting) => setting.key === key);
    if (isTimingKey(key) && !dirtyKeys.some(isTimingKey)) {
      if (!currentTiming) {
        pushToast('请刷新并核对三个日程时间再编辑', 'warn');
        return;
      }
      timingBase.current = currentTiming;
    }
    editVersion.current += 1;
    if (checkLiveBaseline && item) {
      if (!isSettingDraftDirty(item, value)) delete draftBaseRef.current[key];
      else if (!draftBaseRef.current[key]) {
        draftBaseRef.current[key] = item;
        if (MODEL_CREDENTIAL_KEYS.has(key)) {
          credentialEndpointRef.current = activeEndpointRef.current !== undefined
            ? activeEndpointRef.current
            : resolveActiveModelEndpoint(itemsRef.current) ?? null;
        }
      }
    }
    draftRevRef.current[key] = (draftRevRef.current[key] ?? 0) + 1;
    setDrafts((prev) => ({ ...prev, [key]: value }));
  });

  const getDraftBaseline = useCallback((key: string) => draftBaseRef.current[key], []);

  const clearDraft = useCallback((key: string) => {
    delete draftBaseRef.current[key];
    editVersion.current += 1;
    draftRevRef.current[key] = (draftRevRef.current[key] ?? 0) + 1;
    setDrafts((prev) => {
      if (!(key in prev)) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
  }, []);

  // A later, trusted refresh can be the first acknowledgement of an interrupted save.
  const reconcileTiming = useLatestCallback((rows: SettingItemView[] | null, writing: boolean) => {
    if (writing || !rows) return;
    for (const item of rows) {
      if (item.scope === 'global' && isTimingKey(item.key) && item.key in drafts &&
          !isSettingDraftDirty(item, drafts[item.key])) clearDraft(item.key);
    }
  });
  useLayoutEffect(() => subscribeSettingsRead(reconcileTiming), [reconcileTiming]);

  const discardAll = useCallback(() => {
    editVersion.current += 1;
    timingBase.current = null;
    for (const key of Object.keys(draftRevRef.current)) {
      draftRevRef.current[key] = (draftRevRef.current[key] ?? 0) + 1;
    }
    draftBaseRef.current = {};
    setDrafts({});
  }, []);

  const executeSaveBatch = useCallback(
    async (
      snapshots: {
        key: string;
        value: unknown;
        rev: number;
        confirm: boolean;
        item?: SettingItemView;
        expectedRevision?: string;
        credentialEndpoint?: string | null;
      }[],
      captured: {
        initialEndpoint: string | null;
        defaultEndpoint: string | null;
        suppressErrorToast?: boolean;
        timing?: { expected: Timing; changes: Record<string, unknown>; valid: () => boolean };
      },
    ): Promise<{ saved: number; failed: string[]; resolvedEndpoint?: string | null }> => {
      if (snapshots.length === 0) {
        return { saved: 0, failed: [] };
      }

      const stillCurrentDraft = ({ key, rev }: { key: string; rev: number }) =>
        (draftRevRef.current[key] ?? 0) === rev;
      const session = getSessionRevision();
      const { timing } = captured;
      const stale = () => timing && !timing.valid();
      const abort = () => {
        const reason = '草稿或日程已变化，请重新核对';
        if (!captured.suppressErrorToast) pushToast(reason, 'warn');
        return { saved: 0, failed: [reason] };
      };
      if (stale()) return abort();
      let active = snapshots.filter(stillCurrentDraft);
      if (active.length === 0) return { saved: 0, failed: [] };

      const standalone = active.filter(({ key }) => !isTimingKey(key));
      if (checkLiveBaseline && standalone.length) {
        const baselines = standalone.flatMap(({ key }) =>
          draftBaseRef.current[key] ? [draftBaseRef.current[key]] : [],
        );
        let reason: string | null = null;
        try {
          if (baselines.length !== standalone.length || !await haveCurrentSettings(baselines)) {
            reason = '设置已在别处更改或暂不可读取。草稿已保留，请核对当前值后重新编辑。';
          }
        } catch {
          reason = '无法验证当前设置。草稿已保留。';
        }
        if (reason) {
          if (!captured?.suppressErrorToast) pushToast(reason, 'warn');
          return { saved: 0, failed: [reason] };
        }
        if (stale() || session !== getSessionRevision()) return abort();
        active = active.filter(stillCurrentDraft);
        if (active.length === 0) return { saved: 0, failed: [] };
      }

      const saveOne = async ({
        key,
        value,
        rev,
        confirm,
        item,
        expectedEndpoint,
        expectedRevision,
      }: {
        key: string;
        value: unknown;
        rev: number;
        confirm: boolean;
        item?: SettingItemView;
        expectedEndpoint?: string;
        expectedRevision?: string;
      }) => {
        try {
          if (item) {
            const validationError = validateSettingDraft(item, value);
            if (validationError) {
              return {
                key,
                rev,
                ok: false as const,
                error: `${key}: ${validationError}`,
              };
            }
          }
          const parsedValue = parseSettingDraftForSave(item, value);
          const isClearedEndpoint =
            (item?.kind.type === 'model endpoint' || key === MODEL_ENDPOINT_KEY) &&
            parsedValue === null;
          const res = isClearedEndpoint
            ? await resetSettingValue(key, confirm, expectedRevision)
            : await saveSettingValue(key, parsedValue, confirm, expectedEndpoint, expectedRevision);
          const warn = typeof res.wakeRefreshError === 'string' ? res.wakeRefreshError : null;
          return { key, rev, ok: true as const, warn, value: res.value };
        } catch (err) {
          return {
            key,
            rev,
            ok: false as const,
            error: `${key}: ${formatSettingWriteError(item, err, '保存失败')}`,
          };
        }
      };

      const endpointEntry = active.find((entry) => entry.key === MODEL_ENDPOINT_KEY);
      const otherEntries = active.filter(({ key }) => key !== MODEL_ENDPOINT_KEY && !isTimingKey(key));
      const outcomes: Awaited<ReturnType<typeof saveOne>>[] = [];
      const fallbackEndpoint = captured.defaultEndpoint;
      let resolvedEndpoint = captured.initialEndpoint;

      if (endpointEntry) {
        const epOutcome = await saveOne(endpointEntry);
        outcomes.push(epOutcome);
        if (!epOutcome.ok) {
          if (!captured?.suppressErrorToast) {
            pushToast(`部分${labelPrefix}保存失败：${epOutcome.error}`, 'danger');
          }
          return { saved: 0, failed: [epOutcome.error], resolvedEndpoint };
        }
        resolvedEndpoint =
          epOutcome.value === null || epOutcome.value === undefined
            ? fallbackEndpoint
            : typeof epOutcome.value === 'string'
              ? canonicalModelEndpoint(epOutcome.value) ?? epOutcome.value
              : fallbackEndpoint;
      }

      if (session !== getSessionRevision()) return abort();
      // Register the whole timing group before starting independent, per-key writes.
      const publishing = timing && !stale() ? publishTiming(timing.changes, timing.expected) : null;
      const restOutcomes = await Promise.all(otherEntries.filter(stillCurrentDraft).map((entry) => {
        if (!MODEL_CREDENTIAL_KEYS.has(entry.key)) return saveOne(entry);
        const endpoint = endpointEntry || entry.credentialEndpoint === undefined
          ? resolvedEndpoint : entry.credentialEndpoint;
        if (!endpoint || endpoint !== resolvedEndpoint) {
          return {
            key: entry.key,
            rev: entry.rev,
            ok: false as const,
            error: `${entry.key}: 模型接口地址已更改或不可用。密钥草稿已保留。`,
          };
        }
        if (endpointEntry) credentialEndpointRef.current = endpoint;
        return saveOne({ ...entry, expectedEndpoint: endpoint });
      }));
      outcomes.push(...restOutcomes);

      const failed: string[] = [];
      const warnings: string[] = [];
      const settled: { key: string; rev: number }[] = [];
      let saved = 0;
      const result = await publishing;
      if (session !== getSessionRevision()) return abort();
      if (timing) {
        if (result?.state === 'committed') {
          settled.push(...active.filter(({ key }) => isTimingKey(key)));
          saved = settled.length;
          timingBase.current = { ...timing.expected, ...timing.changes };
        } else if (result?.state === 'uncertain' && result.current) {
          // A matching readback retires the draft without claiming this write succeeded.
          const current = result.current;
          settled.push(...active.filter(({ key }) => isTimingKey(key) && current[key] === timing.changes[key]));
        }
        const message = result ? timingNotice(result) : '草稿或日程已变化，请重新核对';
        if (message) failed.push(message);
      }

      for (const out of outcomes) {
        if (out.ok) {
          settled.push({ key: out.key, rev: out.rev });
          saved += 1;
          if (out.warn) warnings.push(`${out.key}: ${out.warn}`);
        } else {
          failed.push(out.error);
        }
      }

      if (settled.length || result) await refreshLiveData();
      if (session !== getSessionRevision()) return abort();
      if (settled.length > 0) {
        for (const { key, rev } of settled) {
          if ((draftRevRef.current[key] ?? 0) === rev) delete draftBaseRef.current[key];
        }
        await onSettledRef.current?.(settled.map((e) => e.key));
        if (mountedRef.current) {
          setDrafts((prev) => {
            let changed = false;
            const next = { ...prev };
            for (const { key, rev } of settled) {
              if (key in next && (draftRevRef.current[key] ?? 0) === rev) {
                delete next[key];
                changed = true;
              }
            }
            return changed ? next : prev;
          });
        }
      }

      if (failed.length > 0) {
        if (saved) failed[0] = `已保存 ${saved} 项${labelPrefix}。${failed[0]}`;
        if (!captured.suppressErrorToast) pushToast(failed.join('。'), 'danger');
      } else if (warnings.length > 0) {
        pushToast(
          `已保存 ${saved} 项${labelPrefix}（唤醒计划刷新失败：${warnings.join('；')}）`,
          'warn',
        );
      } else if (saved > 0) {
        pushToast(`已保存 ${saved} 项${labelPrefix}`, 'success');
      }

      return { saved, failed, resolvedEndpoint };
    },
    [checkLiveBaseline, refreshLiveData, pushToast, labelPrefix],
  );

  const saveAll = useCallback(
    async (
      afterExtraSave?: (resolvedEndpoint?: string | null) => Promise<void>,
    ): Promise<{
      saved: number;
      failed: string[];
      deferred?: boolean;
      resolvedEndpoint?: string | null;
    }> => {
      if (dirtyKeys.length === 0) {
        return { saved: 0, failed: [] };
      }
      const invalidMessages: string[] = [];
      for (const key of dirtyKeys) {
        const item = itemsRef.current.find((s) => s.key === key);
        const err = item ? validateSettingDraft(item, drafts[key]) : null;
        if (err) {
          invalidMessages.push(`${key}: ${err}`);
        }
      }
      if (invalidMessages.length > 0) {
        pushToast(`存在无效设置草稿：${invalidMessages[0]}`, 'warn');
        return { saved: 0, failed: invalidMessages };
      }
      const capturedEndpoint: string | null =
        activeEndpointRef.current !== undefined
          ? activeEndpointRef.current
          : (resolveActiveModelEndpoint(itemsRef.current) ?? null);
      const capturedDefaultEndpoint: string | null =
        resolveActiveModelEndpoint(itemsRef.current, null) ?? null;
      const snapshots = dirtyKeys.map((key) => {
        const item = itemsRef.current.find((s) => s.key === key);
        return {
          key,
          value: drafts[key],
          rev: draftRevRef.current[key] ?? 0,
          confirm: Boolean(item?.confirm),
          expectedRevision: draftBaseRef.current[key]?.editRevision,
          credentialEndpoint: checkLiveBaseline ? credentialEndpointRef.current : undefined,
          item,
        };
      });
      const timed = snapshots.filter(({ key }) => isTimingKey(key));
      const version = editVersion.current;
      const generation = getSettingsWriteGen();
      const original = timingBase.current;
      if (timed.length && (!currentTiming || !original)) {
        await refreshLiveData();
        const reason = '请核对刷新后的日程时间再保存';
        pushToast(reason, 'warn');
        return { saved: 0, failed: [reason] };
      }
      const timing = timed.length && currentTiming ? {
        expected: currentTiming,
        changes: Object.fromEntries(timed.map(({ item, key, value }) => [key, parseSettingDraftForSave(item, value)])),
        valid: () => mountedRef.current && version === editVersion.current && generation === getSettingsWriteGen(),
      } : undefined;
      const review = timing && original && !sameTiming(original, timing.expected)
        ? timingReview(original, timing.expected, timing.changes) : null;
      const confirmKeys = snapshots.filter((s) => s.confirm).map((s) => s.key);
      const decisionRouteItem = itemsRef.current.find((s) => s.key === 'harness.decision.route');
      const decisionRouteDraft = snapshots.find((s) => s.key === 'harness.decision.route')?.value;
      const activeDecisionRoute =
        typeof decisionRouteDraft === 'string' && decisionRouteDraft.trim()
          ? decisionRouteDraft.trim()
          : typeof decisionRouteItem?.value === 'string' && decisionRouteItem.value.trim()
            ? decisionRouteItem.value.trim()
            : null;
      const routesSnapshot = snapshots.find((s) => s.key === 'harness.routes');
      let removedDecisionRoute: string | null = null;
      if (activeDecisionRoute && routesSnapshot) {
        let nextRoutes: unknown = routesSnapshot.value;
        if (typeof nextRoutes === 'string') {
          try {
            nextRoutes = JSON.parse(nextRoutes);
          } catch {
            nextRoutes = null;
          }
        }
        if (Array.isArray(nextRoutes)) {
          const keepsDecision = nextRoutes.some(
            (r) => r && typeof r === 'object' && (r as Record<string, unknown>).id === activeDecisionRoute,
          );
          if (!keepsDecision) {
            removedDecisionRoute = activeDecisionRoute;
          }
        }
      }
      if (confirmKeys.length > 0 || removedDecisionRoute || review) {
        const title =
          confirmKeys.length > 0
            ? `确认修改 ${confirmKeys.length} 项安全设置？`
            : removedDecisionRoute ? `确认从路由链中移除决策路由 ${removedDecisionRoute}？` : '确认日程时间变更';
        const descParts: string[] = review ? [review] : [];
        if (confirmKeys.length > 0) {
          descParts.push(
            `待保存的受保护设置：${confirmKeys.join('、')}。\n确认后将立即生效，并在必要时重新评估访问权限。`,
          );
        }
        if (removedDecisionRoute) {
          descParts.push(
            `当前决策路由 harness.decision.route 引用了 "${removedDecisionRoute}"。移除后 Decision call 将处于失效状态，直到恢复该路由或更新决策路由设置。`,
          );
        }
        openConfirm({
          title,
          description: descParts.join('\n\n'),
          confirmLabel: review ? '确认并保存' : '确认保存',
          danger: confirmKeys.length > 0 || Boolean(removedDecisionRoute),
          onConfirm: async () => {
            if (mountedRef.current) setSaving(true);
            try {
              const batch = await executeSaveBatch(snapshots, {
                initialEndpoint: capturedEndpoint,
                defaultEndpoint: capturedDefaultEndpoint,
                timing,
                suppressErrorToast: true,
              });
              if (batch.failed.length > 0) {
                if (!timing) throw new Error(batch.failed.join('；'));
                pushToast(batch.failed.join('。'), 'danger');
                return;
              }
              if (afterExtraSave) {
                await afterExtraSave(batch.resolvedEndpoint);
              }
            } finally {
              if (mountedRef.current) setSaving(false);
            }
          },
        });
        return { saved: 0, failed: [], deferred: true };
      }
      return executeSaveBatch(snapshots, {
        initialEndpoint: capturedEndpoint,
        timing,
        defaultEndpoint: capturedDefaultEndpoint,
      });
    },
    [checkLiveBaseline, currentTiming, dirtyKeys, drafts, executeSaveBatch, openConfirm, pushToast, refreshLiveData],
  );

  useLayoutEffect(() => {
    if (!manageDirtyBar) return;
    const extraCount = extraDirty?.count ?? 0;
    const totalCount = dirtyKeys.length + extraCount;
    if (totalCount > 0) {
      const label =
        dirtyKeys.length > 0 && extraCount > 0
          ? `${labelPrefix}有 ${dirtyKeys.length} 项设置与 ${extraDirty?.label}`
          : dirtyKeys.length > 0
            ? `${labelPrefix}有 ${dirtyKeys.length} 项未保存更改`
            : extraDirty?.label || `有 ${totalCount} 项未保存更改`;
      setDirtyEntry({
        count: totalCount,
        label,
        hasValidationErrors: hasValidationErrors || Boolean(extraDirty?.hasValidationErrors),
        onSave: async () => {
          if (savingRef.current) return;
          const runExtra = extraDirty?.prepareSave
            ? extraDirty.prepareSave()
            : extraDirty && extraDirty.count > 0
              ? extraDirty.onSave
              : undefined;
          if (extraDirty?.prepareSave && !runExtra) {
            return;
          }
          savingRef.current = true;
          if (mountedRef.current) setSaving(true);
          try {
            let resolvedEndpoint: string | null | undefined;
            if (dirtyKeys.length > 0) {
              const outcome = await saveAll(runExtra ?? undefined);
              if (outcome.deferred || outcome.failed.length > 0) {
                return;
              }
              resolvedEndpoint = outcome.resolvedEndpoint;
            }
            if (runExtra) {
              await runExtra(resolvedEndpoint);
            }
          } finally {
            savingRef.current = false;
            if (mountedRef.current) setSaving(false);
          }
        },
        onDiscard: () => {
          discardAll();
          extraDirty?.onDiscard();
        },
      });
    } else {
      setDirtyEntry(null);
    }
  }, [
    manageDirtyBar,
    dirtyKeys.length,
    hasValidationErrors,
    labelPrefix,
    extraDirty,
    setDirtyEntry,
    saveAll,
    discardAll,
  ]);

  const confirmTimingRestore = useTimingRestore();
  const handleReset = useCallback(
    (key: string) => {
      const item = itemsRef.current.find((s) => s.key === key);
      if (item && isTimingKey(key)) {
        const rev = draftRevRef.current[key];
        confirmTimingRestore({
          item,
          expected: currentTiming,
          stillCurrent: () => mountedRef.current && draftRevRef.current[key] === rev,
          onCommitted: () => clearDraft(key),
        });
        return;
      }
      const baseline = checkLiveBaseline ? draftBaseRef.current[key] ?? item : undefined;
      const needsConfirm = Boolean(item?.confirm);
      const decisionRouteVal = itemsRef.current.find(
        (s) => s.key === 'harness.decision.route',
      )?.value;
      const warnsDecisionRoute =
        key === 'harness.routes' &&
        typeof decisionRouteVal === 'string' &&
        decisionRouteVal.trim().length > 0;
      openConfirm({
        title: needsConfirm
          ? `确认恢复安全设置 ${key} 为默认值？`
          : warnsDecisionRoute
            ? `确认重置路由链（当前决策路由为 ${decisionRouteVal}）？`
            : `确认恢复 ${key} 为默认值？`,
        description: needsConfirm
          ? '此操作会重置受保护的安全设置并移除未保存草稿，在必要时重新评估访问权限。'
          : warnsDecisionRoute
            ? `当前决策路由 harness.decision.route 引用了 "${decisionRouteVal}"。重置路由链后 Decision call 将失效，直到重新配置路由。`
            : '恢复后将清除该设置项的自定义值，并同步移除未保存草稿。',
        confirmLabel: '确认恢复',
        danger: needsConfirm || warnsDecisionRoute,
        onConfirm: async () => {
          if (isSettingWriteLocked(key)) {
            pushToast(`${key} 正在写入中，请稍后再恢复默认`, 'warn');
            return;
          }
          const rev = draftRevRef.current[key] ?? 0;
          if (mountedRef.current) setSaving(true);
          try {
            if (checkLiveBaseline) await requireCurrentSetting(baseline);
            await resetSetting(key, needsConfirm, baseline?.editRevision);
            await onSettledRef.current?.([key]);
            if (!mountedRef.current) return;
            if ((draftRevRef.current[key] ?? 0) === rev) delete draftBaseRef.current[key];
            setDrafts((prev) => {
              if (!(key in prev) || (draftRevRef.current[key] ?? 0) !== rev) {
                return prev;
              }
              const next = { ...prev };
              delete next[key];
              return next;
            });
          } catch (err) {
            throw new Error(formatSettingWriteError(item, err, `恢复 ${key} 默认值失败`));
          } finally {
            if (mountedRef.current) setSaving(false);
          }
        },
      });
    },
    [checkLiveBaseline, clearDraft, confirmTimingRestore, currentTiming, openConfirm, resetSetting, pushToast],
  );

  return {
    drafts,
    dirtyKeys,
    validationErrors,
    hasValidationErrors,
    saving,
    setDraft,
    clearDraft,
    getDraftBaseline,
    discardAll,
    saveAll,
    handleReset,
  };
}

export function useGuardedTab<T extends string>(
  pageId: string,
  defaultTab: T,
  validTabs: readonly T[],
): [T, (nextTab: string) => void] {
  const { activeTabs, setActiveTab, dirtyEntry, openConfirm } = useConsole();
  const rawTab = activeTabs[pageId];
  const currentTab = validTabs.includes(rawTab as T) ? (rawTab as T) : defaultTab;

  const handleTabChange = useCallback(
    (nextTab: string) => {
      if (nextTab === currentTab || !validTabs.includes(nextTab as T)) return;
      if (dirtyEntry && dirtyEntry.count > 0) {
        openConfirm({
          title: '丢弃未保存的更改？',
          description: `${dirtyEntry.label || '当前标签页有未保存的更改'}，切换标签页将会丢失这些修改。`,
          confirmLabel: '放弃并切换',
          danger: true,
          onConfirm: () => {
            dirtyEntry.onDiscard();
            setActiveTab(pageId, nextTab);
          },
        });
        return;
      }
      setActiveTab(pageId, nextTab);
    },
    [currentTab, validTabs, dirtyEntry, openConfirm, setActiveTab, pageId],
  );

  return [currentTab, handleTabChange];
}

/** Keyboard Enter/Space activation handler for clickable table rows, skipping nested interactive elements. */
export function handleInteractiveRowKeyDown(
  event: ReactKeyboardEvent<HTMLTableRowElement>,
  onActivate: () => void,
) {
  if (
    event.target instanceof HTMLElement &&
    event.target !== event.currentTarget &&
    event.target.closest('button,a,input,select,textarea,[role="button"],[role="link"]')
  ) {
    return;
  }
  if (event.key === 'Enter' || event.key === ' ') {
    event.preventDefault();
    onActivate();
  }
}
