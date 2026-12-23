import type { SettingItemView } from '../api/client';
import catalogue from '../catalog/settingNames.json';

const groupNames = new Map(catalogue.groups.map(({ key, label }) => [key, label]));
const settingNames = new Map(catalogue.settings.map(entry => [entry.key, entry]));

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
  const label = groupNames.get(group);
  return label ? `${label} (${group})` : `${group}（待翻译）`;
}

export function hasSettingName(key: string): boolean {
  return settingNames.has(key);
}

export function localizeSettingItem(item: SettingItemView): SettingItemView {
  const name = settingNames.get(item.key);
  return name ? { ...item, label: name.label, hint: name.hint ?? item.hint } : item;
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
      item.label, item.hint, settingNames.get(original.key)?.initials,
      CURATED_ALIASES.get(original.key), ...aliases,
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
