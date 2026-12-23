import { act, fireEvent, waitFor, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../../stores/consoleStore';
import { ConfirmModal } from '../../components/Primitives';
import { BehaviorParamsTab } from './BehaviorParamsTab';

const voice = 'socialV2.tools.sendVoice';
const message = 'socialV2.tools.sendMessage';

function tool(key: string, value = false, group = 'tools') {
  return {
    key, group, value, default: false, kind: { type: 'switch' }, scope: 'global',
    label: key.split('.').at(-1), hint: 'Permitted by the current menu', applies: 'live',
  };
}

afterEach(() => vi.unstubAllGlobals());

function display(settings: ReturnType<typeof tool>[], storeError?: string) {
  const writes: string[] = [];
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    const path = String(input);
    if (init?.method === 'POST') writes.push(path);
    if (path === '/api/auth/status') {
      return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
    }
    if (path === '/api/settings') return Response.json({ ok: true, settings, storeError });
    if (path === '/api/status') return Response.json({ ok: true, mode: 'mimic' });
    return Response.json({ ok: true, paused: false });
  }));
  const { container } = render(<ConsoleProvider><BehaviorParamsTab /><ConfirmModal /></ConsoleProvider>);
  const ids = () => Array.from(container.querySelectorAll('[data-tool-key]'), el => el.getAttribute('data-tool-key'));
  const control = (key: string) =>
    within(container.querySelector<HTMLElement>(`[data-tool-key="${key}"]`)!).getByRole('switch');
  return { ids, control, writes };
}

it('counts only loaded tools and keeps hidden tool and mode edits when clearing by keyboard', async () => {
  const user = userEvent.setup();
  const { ids, control, writes } = display([
    tool(voice), tool(message, true), tool('socialV2.tools.future'), tool('socialV2.voice.enabled', true, 'voice'),
  ]);
  expect(await screen.findByText('显示 3 / 3 项')).toBeInTheDocument();
  const mode = screen.getByRole('combobox', { name: '选择运行模式' });
  fireEvent.change(mode, { target: { value: 'chatonly' } });
  fireEvent.click(control(voice));
  fireEvent.click(control(message));
  const search = screen.getByRole('searchbox');
  for (const query of ['工具开关 Fsyygj', '发送语音 permitted', voice.toUpperCase()]) {
    fireEvent.change(search, { target: { value: query } });
    expect(ids()).toEqual([voice]);
    expect(screen.getByText('显示 1 / 3 项')).toBeInTheDocument();
  }
  fireEvent.change(search, { target: { value: 'socialV2.voice.enabled' } });
  expect(ids()).toEqual([]);
  expect(screen.getByText('显示 0 / 3 项')).toBeInTheDocument();
  expect(screen.getByText('没有匹配的工具开关')).toBeInTheDocument();
  const clear = screen.getByRole('button', { name: '清空筛选' });
  clear.focus();
  await user.keyboard('{Enter}');
  expect(search).toHaveValue('');
  expect(control(voice)).toBeChecked();
  expect(control(message)).not.toBeChecked();
  for (const [name, expected] of [
    ['已开启', [voice]], ['已关闭', [message, 'socialV2.tools.future']], ['非默认', [message]],
  ] as const) {
    fireEvent.click(screen.getByRole('button', { name }));
    expect(ids()).toEqual(expected);
  }
  expect(mode).toHaveValue('chatonly');
  expect(writes).toEqual([]);
});

it('distinguishes an empty group from a search miss', async () => {
  const { ids } = display([tool('socialV2.voice.enabled', true, 'voice')]);
  expect(await screen.findByText('暂无工具开关')).toBeInTheDocument();
  expect(screen.queryByText('没有匹配的工具开关')).toBeNull();
  expect(ids()).toEqual([]);
});

it('does not count or edit stale tool rows after a failed catalogue read', async () => {
  const { ids, writes } = display([tool(voice)], 'unavailable');
  expect(await screen.findByText('工具设置读取失败')).toBeInTheDocument();
  expect(screen.queryByText('没有匹配的工具开关')).toBeNull();
  expect(ids()).toEqual([]);
  expect(writes).toEqual([]);
});

it.each(['全局规则集', '会话级覆盖'])('blocks %s while save-all verifies a tool and mode draft', async label => {
  window.history.replaceState({}, '', '/behavior');
  const { control } = display([tool(voice)]);
  await screen.findByText('显示 1 / 1 项');
  const mode = screen.getByRole('combobox', { name: '选择运行模式' });
  fireEvent.change(mode, { target: { value: 'chatonly' } });
  fireEvent.click(control(voice));
  const base = globalThis.fetch;
  let finish!: (response: Response) => void;
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    if (String(input) === '/api/settings') return new Promise<Response>(resolve => { finish = resolve; });
    return base(input, init);
  }));
  fireEvent.keyDown(window, { key: 's', ctrlKey: true });
  await waitFor(() => expect(finish).toBeDefined());
  const target = screen.getByRole('button', { name: label });
  try {
    expect(target).toBeDisabled();
    fireEvent.click(target);
    expect(screen.queryByText('丢弃未保存的更改？')).toBeNull();
    expect(window.location.pathname).toBe('/behavior');
  } finally {
    await act(async () => finish(Response.json({ ok: false }, { status: 503 })));
    window.history.replaceState({}, '', '/');
  }
});

it.each([
  ['全局规则集', '/rules', 'clean'],
  ['会话级覆盖', '/conversations', 'clean'],
  ['全局规则集', '/rules', 'mode'],
  ['会话级覆盖', '/conversations', 'tool'],
  ['全局规则集', '/rules', 'both'],
  ['会话级覆盖', '/conversations', 'both'],
])('navigates to %s at %s with one dirty decision for %s', async (label, destination, edits) => {
  window.history.replaceState({}, '', '/behavior');
  const user = userEvent.setup();
  const { control, writes } = display([tool(voice)]);
  await screen.findByText('显示 1 / 1 项');
  const mode = screen.getByRole('combobox', { name: '选择运行模式' });
  const changeMode = edits === 'mode' || edits === 'both';
  const changeTool = edits === 'tool' || edits === 'both';
  if (changeMode) fireEvent.change(mode, { target: { value: 'chatonly' } });
  if (changeTool) fireEvent.click(control(voice));
  const link = screen.getByRole('button', { name: label });
  const push = vi.spyOn(window.history, 'pushState');
  try {
    link.focus();
    await user.keyboard('{Enter}');
    if (edits !== 'clean') {
      expect(screen.getByText('丢弃未保存的更改？')).toBeInTheDocument();
      expect(push).not.toHaveBeenCalled();
      await user.keyboard('{Escape}');
      expect(link).toHaveFocus();
      expect(mode).toHaveValue(changeMode ? 'chatonly' : 'mimic');
      expect(control(voice).getAttribute('aria-checked')).toBe(String(changeTool));
      expect(window.location.pathname).toBe('/behavior');
      await user.keyboard('{Enter}');
      await user.click(screen.getByRole('button', { name: '放弃并离开' }));
    }
    expect(window.location.pathname).toBe(destination);
    expect(screen.queryByText('丢弃未保存的更改？')).toBeNull();
    expect(push).toHaveBeenCalledTimes(1);
    expect(writes).toEqual([]);
  } finally {
    push.mockRestore();
    window.history.replaceState({}, '', '/');
  }
});
