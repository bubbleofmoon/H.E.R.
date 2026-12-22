import type { SettingItemView } from '../api/client';
import { localizeSettingItem } from './herHelpers';

const GROUP_LABELS: Record<string, string> = {
  'reply rhythm': '回复节奏',
  wake: '唤醒与等待',
  'send limits': '发送限制与拟真',
  'model and cost': '模型与成本',
  'prompt text': '人设与提示词文本',
  rules: '规则集开关（红线需确认）',
  security: '安全与准入（需确认）',
  'turn engine': '回合引擎',
  'memory and digest': '记忆与摘要',
  schedule: '日程调度',
  'endpoint credentials': '外部端点凭据',
  'console authentication': '控制台鉴权',
  tools: '工具开关',
  voice: '语音合成与转写',
  stickers: '表情包',
  media: '媒体与图片',
  alerts: '告警与通知',
};

const KEY_PINYIN_ALIASES: Record<string, string> = {
  reply: 'hf hq huanxing jingmo',
  wake: 'hx hxpl zdhx',
  send: 'fs dxfs fy',
  voice: 'yy yylb yyfs',
  sticker: 'bqb',
  media: 'mt',
  memory: 'jy',
  model: 'mx',
  harness: 'mxly ly',
  security: 'aq',
  backup: 'bf hy',
  allow: 'bmd yx',
  deny: 'hmd jj',
  owner: 'gl yz',
  prompt: 'tsc ms',
  rules: 'gz gzj',
  schedule: 'rc',
};

const CURATED_ALIASES = new Map<string, string>([
  ['socialV2.voice.enabled', '语音发送权限 发送语音 yyfsqx'],
  ['socialV2.tools.sendVoice', '发送语音工具 语音工具 fsyygj'],
  ['socialV2.voice.tts.enabled', '文本转语音 文字转语音 语音合成 yyhc'],
  ['voiceTranscription.enabled', '语音转文字 语音识别 stt asr yysb'],
]);

export function groupLabel(group: string): string {
  const label = Object.hasOwn(GROUP_LABELS, group) ? GROUP_LABELS[group] : undefined;
  return label ? `${label} (${group})` : group;
}

export type SettingSearchEntry = {
  item: SettingItemView;
  searchBlob: string;
};

export function indexSettings(settings: SettingItemView[]): SettingSearchEntry[] {
  return settings.map((original) => {
    const item = localizeSettingItem(original);
    const key = original.key.toLowerCase();
    const aliases = Object.entries(KEY_PINYIN_ALIASES)
      .filter(([token]) => key.includes(token))
      .map(([, initials]) => initials);
    const searchBlob = [
      original.key, original.label, original.hint, groupLabel(original.group),
      item.label, item.hint, CURATED_ALIASES.get(original.key), ...aliases,
    ].join(' ').toLowerCase();
    return { item, searchBlob };
  });
}

export function settingMatcher(index: SettingSearchEntry[], query: string) {
  const terms = query.toLowerCase().split(/\s+/).filter(Boolean);
  const keys = new Set(index.map((entry) => entry.item.key.toLowerCase()));
  return (entry: SettingSearchEntry) => {
    const key = entry.item.key.toLowerCase();
    return terms.every((term) =>
      keys.has(term) ? key === term : entry.searchBlob.includes(term),
    );
  };
}
