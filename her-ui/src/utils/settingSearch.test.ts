import { expect, it } from 'vitest';
import type { SettingItemView } from '../api/client';
import catalogue from '../catalog/settingNames.json';
import { groupLabel, hasSettingName, indexSettings, localizeSettingItem, settingMatcher } from './settingSearch';

function row(key: string, group = 'tools'): SettingItemView {
  return {
    key, group, label: 'Original label', hint: 'Original hint', applies: 'live',
    kind: { type: 'switch' }, value: false, default: false,
  };
}

it('defines each key and group once with a Chinese title and searchable initials', () => {
  for (const entries of [catalogue.settings, catalogue.groups]) {
    expect(new Set(entries.map(entry => entry.key)).size).toBe(entries.length);
    for (const entry of entries) expect(entry.label, entry.key).toMatch(/\p{Script=Han}/u);
  }
  const index = indexSettings(catalogue.settings.map(({ key }) => row(key)));
  for (const { key, initials } of catalogue.settings) {
    expect(initials, key).toMatch(/^[a-z0-9]+$/);
    const match = settingMatcher(index, initials);
    expect(index.some(entry => entry.item.key === key && match(entry)), key).toBe(true);
  }
});

it('keeps the source wording while indexing a Chinese title and initials', () => {
  const voice = row('socialV2.tools.sendVoice');
  const index = indexSettings([voice, row('socialV2.tools.sendMessage')]);
  expect(localizeSettingItem(voice).label).toBe('发送语音');
  expect(index.filter(settingMatcher(index, 'fsyy 发送语音 LABEL hint 工具开关')).map(({ item }) => item.key))
    .toEqual([voice.key]);
  expect(voice.label).toBe('Original label');
});

it('identifies untranslated metadata without mistaking inherited names for translations', () => {
  for (const key of ['future.setting', 'constructor', '__proto__']) {
    const source = row(key);
    expect(hasSettingName(key)).toBe(false);
    expect(localizeSettingItem(source).label).toBe('Original label');
    expect(localizeSettingItem(source).hint).toBe('Original hint');
  }
  expect(groupLabel('new group')).toBe('new group（待翻译）');
});

it('keeps read-only credentials in the catalogue and preserves their protection', () => {
  const password = {
    ...row('console.administratorPassword', 'console authentication'), managedBy: 'consoleAuth',
    kind: { type: 'password' }, redacted: true, isSet: true, value: 'fixture-secret-marker',
  };
  const index = indexSettings([password]);
  expect(index[0].item).toMatchObject({ label: '管理员密码', managedBy: 'consoleAuth', redacted: true });
  expect(index.filter(settingMatcher(index, '管理员密码 authentication'))).toHaveLength(1);
  expect(index.filter(settingMatcher(index, 'fixture-secret-marker'))).toHaveLength(0);
});
