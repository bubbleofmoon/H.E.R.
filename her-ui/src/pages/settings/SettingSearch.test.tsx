import { fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { CommandPalette } from '../../components/CommandPalette';
import { ConsoleProvider } from '../../stores/consoleStore';
import { SettingsRegistryTab } from './SettingsRegistryTab';

const permission = 'socialV2.voice.enabled';
const tool = 'socialV2.tools.sendVoice';
const synthesis = 'socialV2.voice.tts.enabled';
const catalogue = [
  { key: permission, label: 'AI voice', hint: 'Operator sends are separately authorized.', group: 'voice' },
  { key: tool, label: 'Send voice', hint: 'Requires socialV2.voice.enabled', group: 'tools' },
  { key: synthesis, label: 'Voice synthesis (TTS)', hint: 'Allows local text-to-speech synthesis.', group: 'voice' },
  { key: 'harness.model', label: 'Model', hint: 'Model id', group: 'model and cost' },
  { key: 'harness.maxTokens', label: 'Retired tokens', hint: 'Retired', group: 'model and cost' },
  { key: 'conversation.forwardLongReplies', scope: 'conversation', label: 'Scoped', hint: '', group: 'send limits' },
].map((row) => ({
  scope: 'global', ...row, applies: 'live', kind: { type: 'switch' }, default: false, value: row.key === tool,
  stored: 'hidden-stored-text', overriddenBy: { value: 'hidden-override-text', source: 'test' },
}));

afterEach(() => { vi.unstubAllGlobals(); });

function renderSearch(failed = false) {
  const fetcher = vi.fn<typeof fetch>(async (input, init) => {
    if (init?.method === 'POST') throw new Error('Search cannot write settings');
    if (String(input) === '/api/auth/status') {
      return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
    }
    if (String(input) === '/api/settings') {
      return Response.json({ ok: true, settings: catalogue, storeError: failed ? 'unavailable' : undefined });
    }
    return Response.json({ ok: true });
  });
  vi.stubGlobal('fetch', fetcher);
  const { container } = render(
    <ConsoleProvider><SettingsRegistryTab /><CommandPalette /></ConsoleProvider>,
  );
  return { container, fetcher };
}

function keys(root: Element) {
  return Array.from(root.querySelectorAll('[data-setting-key]'), el => el.getAttribute('data-setting-key')).sort();
}

it('finds the same identities in the registry and palette without indexing saved data', async () => {
  const { container, fetcher } = renderSearch();
  await screen.findByText(permission);
  const input = screen.getByRole('searchbox');
  for (const [query, expected] of [
    ['  语音合成  SyNtHeSiS\tyyhc  ', [synthesis]],
    ['local 合成 开关', [synthesis]],
    ['工具开关 voice', [tool]],
    ['权限 OPERATOR', [permission]],
    ['文字转语音', [synthesis]],
    ['fsyygj', [tool]],
    [permission.toUpperCase(), [permission]],
    ['sendVoice socialV2.voice.enabled', []],
    ['hidden-stored-text', []],
    ['hidden-override-text', []],
    ['harness.maxTokens', []],
    ['conversation.forwardLongReplies', []],
  ] as const) {
    fireEvent.change(input, { target: { value: query } });
    expect(keys(container), query).toEqual(expected);
    fireEvent.keyDown(window, { key: 'k', ctrlKey: true });
    const dialog = screen.getByRole('dialog', { name: '全局命令搜索' });
    fireEvent.change(within(dialog).getByRole('combobox'), { target: { value: query } });
    expect(keys(dialog), query).toEqual(expected);
    fireEvent.keyDown(window, { key: 'Escape' });
  }
  expect(fetcher.mock.calls.some(([, init]) => init?.method === 'POST')).toBe(false);
});

it('filters using the saved value and retains a draft hidden by search and group', async () => {
  const { container } = renderSearch();
  await screen.findByText(permission);
  const field = () => within(container.querySelector<HTMLElement>(`[data-setting-key="${permission}"]`)!).getByRole('switch');
  fireEvent.click(field());
  const filter = screen.getByRole('switch', { name: '仅看非默认值' });
  fireEvent.click(filter);
  expect(keys(container)).toEqual([tool]);
  fireEvent.change(screen.getByRole('combobox', { name: '按设置分组筛选' }), { target: { value: 'voice' } });
  fireEvent.change(screen.getByRole('searchbox'), { target: { value: '权限 operator' } });
  expect(keys(container)).toEqual([]);
  fireEvent.click(filter);
  expect(keys(container)).toEqual([permission]);
  expect(field()).toBeChecked();
});

it('reports a failed catalogue read instead of showing stale matches or an empty search', async () => {
  const { container } = renderSearch(true);
  expect(await screen.findByText('设置读取失败')).toBeInTheDocument();
  fireEvent.keyDown(window, { key: 'k', ctrlKey: true });
  const dialog = screen.getByRole('dialog', { name: '全局命令搜索' });
  fireEvent.change(within(dialog).getByRole('combobox'), { target: { value: tool } });
  expect(within(dialog).getByText(/设置读取失败/)).toBeInTheDocument();
  expect(keys(container)).toEqual([]);
  expect(screen.queryByText(/没有匹配的设置项/)).not.toBeInTheDocument();
});
