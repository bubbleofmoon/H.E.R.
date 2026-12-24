import { act, fireEvent, renderHook, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { SettingItemView } from '../api/client';
import * as client from '../api/client';
import { SchedulePage } from '../pages/SchedulePage';
import { MemoryLibraryTab } from '../pages/memory/MemoryLibraryTab';
import { MediaVoiceTab } from '../pages/memory/MediaVoiceTab';
import { CommandPalette } from '../components/CommandPalette';
import { InspectorDrawer } from '../components/InspectorDrawer';
import { ConfirmModal, StickySaveBar } from '../components/Primitives';
import { BehaviorParamsTab } from '../pages/behavior/BehaviorParamsTab';
import { ModelRoutesTab } from '../pages/models/ModelRoutesTab';
import { SystemPage } from '../pages/SystemPage';
import { OverviewPage } from '../pages/OverviewPage';
import { SettingsHistoryTab } from '../pages/settings/SettingsHistoryTab';
import { SettingsRegistryTab } from '../pages/settings/SettingsRegistryTab';
import { ConsoleProvider, useConsole } from './consoleStore';

const alpha: SettingItemView = {
  scope: 'global', key: 'fixture.alpha', group: 'tools', label: 'Alpha', hint: '', applies: 'live',
  value: true, default: false, kind: { type: 'switch' }, editRevision: 'v1',
};
const beta = { ...alpha, key: 'fixture.beta', label: 'Beta', value: false };
const managed = { ...beta, key: 'fixture.managed', managedBy: 'consoleAuth', kind: { type: 'password' } };
const model = { ...beta, key: 'harness.model', group: 'model and cost', kind: { type: 'string' }, value: 'fixture' };
const tool = { ...alpha, key: 'socialV2.tools.sendVoice' };
const endpoint = { ...model, key: 'harness.apiBaseUrl', value: 'https://fixture.invalid/v1', kind: { type: 'model endpoint' } };
const secret = { ...alpha, key: 'harness.apiKey', group: 'endpoint credentials', kind: { type: 'password' }, value: undefined };
const order = { ...alpha, key: 'webSearch.providerOrder', value: ['a', 'b'], kind: { type: 'ordered list', options: ['a', 'b'] } };
const timing = [
  { ...alpha, key: 'memory.digest.time', value: '01:00', kind: { type: 'daily time' } },
  { ...alpha, key: 'memory.digest.checkMinute', value: 12, kind: { type: 'integer' } },
  { ...alpha, key: 'backup.time', value: '04:00', kind: { type: 'daily time' } },
];
const items = [
  ...timing,
  alpha, beta, managed, model, tool, endpoint, secret, order,
  { ...beta, key: 'fixture.schedule', group: 'schedule', label: 'Schedule fixture' },
  { ...beta, key: 'allow.groups', group: 'security', kind: { type: 'id list' }, value: ['13', '27'] },
  { ...beta, key: 'scoped', scope: 'conversation' }, { ...beta, key: 'unscoped', scope: undefined },
];
const writes: string[] = [];

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(done => { resolve = done; });
  return { promise, resolve };
}

function Screen({ overview }: { overview: boolean }) {
  const { page, activeTabs } = useConsole();
  return <>
    {page === 'settings' && activeTabs.settings === 'registry' && <SettingsRegistryTab />}
    {page === 'settings' && activeTabs.settings === 'history' && <SettingsHistoryTab />}
    {page === 'behavior' && <BehaviorParamsTab />}
    {page === 'models' && <ModelRoutesTab />}
    <InspectorDrawer />
    {page === 'system' && <SystemPage />}
    {page === 'overview' && overview && <OverviewPage />}
    {page === 'schedule' && <SchedulePage />}
    {page === 'memory' && (activeTabs.memory === 'media' ? <MediaVoiceTab /> : <MemoryLibraryTab />)}
    <ConfirmModal />
    <StickySaveBar />
  </>;
}

async function setup(path = '/') {
  window.history.replaceState(null, '', path === '/overview' ? '/' : path);
  const catalogue = vi.fn(async () => Response.json({ ok: true, settings: items }));
  const held = deferred<Response>();
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    if (init?.method && init.method !== 'GET') {
      writes.push(String(input));
      return held.promise;
    }
    if (input === '/api/backups/settings') return Response.json({
      ok: true, settings: { dir: null, keepDays: 5, time: '01:00', includeState: true, resolvedDir: '' },
    });
    if (input === '/api/status') return Response.json({ ok: true, mode: 'mimic' });
    if (input === '/api/pending') return Response.json({ ok: true, pending: [] });
    if (input === '/api/memory/migration') return Response.json({ ok: false }, { status: 503 });
    if (input === '/api/turns') return Response.json({ ok: true, pausedCount: 0, paused: [] });
    if (input === '/api/inbound/gaps') return Response.json({ ok: true, unresolvedGaps: [] });
    if (String(input).startsWith('/api/tokens/')) return Response.json({
      ok: true, totals: { cost: 0, tokens: 0, conversations: 0 }, series: [], currency: 'CNY', symbol: '¥',
    });
    if (input === '/api/settings') return catalogue();
    if (String(input).startsWith('/api/voice/list?')) return Response.json({
      ok: true, count: 1, voices: [{ name: 'first.wav' }], limits: { maxBytes: 1024 },
    });
    if (input === '/api/settings/models') return Response.json({ ok: true, routes: [], conversations: [] });
    if (String(input).startsWith('/api/settings/history')) {
      const entries = [alpha.key, 'unknown', 'scoped'].map((setting, entry) => ({
        entry: entry + 1, scope: 'global', setting, atMs: 1000, source: 'console', old: false, new: true,
      }));
      return Response.json({ ok: true, entries });
    }
    return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
  }));
  const { result } = renderHook(useConsole, {
    wrapper: ({ children }) => <ConsoleProvider>{children}<Screen overview={path === '/overview'} /></ConsoleProvider>,
  });
  await waitFor(() => expect(result.current.settingsAvailable).toBe(true));
  const discard = vi.fn();
  const edit = (save = vi.fn()) => act(() => result.current.setDirtyEntry({
    label: '页面草稿', count: 1, onDiscard: discard, onSave: save,
  }));
  const jump = (key: string, drawer = true) => act(() => result.current.jumpToSetting(key, drawer));
  return { result, jump, edit, catalogue, held, discard };
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  expect(writes.splice(0)).toEqual([]);
});

const drawer = () => screen.getByRole('complementary');
const drawerSwitch = () => within(drawer()).getByRole('switch');
const confirm = () => fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: '放弃并定位' }));
const row = (key: string) => document.querySelector<HTMLElement>(`[data-setting-key="${key}"]`)!;

it('refuses a stale-catalogue jump that would discard a draft until a fresh read allows consent', async () => {
  const { beginScheduleWrite, finishScheduleWrite, bumpSettingsWriteGen } = await import('../api/system');
  const { result, jump, edit, discard, catalogue } = await setup();
  const refused = () => {
    expect(result.current.confirmRequest).toBeNull();
    expect(result.current.inspector).toBeNull();
    expect(discard).not.toHaveBeenCalled();
  };

  edit();

  beginScheduleWrite();
  try {
    jump(alpha.key);
    refused();
  } finally {
    finishScheduleWrite();
  }

  jump(alpha.key);
  refused();

  const delayed = deferred<Response>();
  catalogue.mockImplementationOnce(() => delayed.promise);
  await act(async () => {
    const read = result.current.refreshLiveData();
    bumpSettingsWriteGen();
    delayed.resolve(Response.json({ ok: true, settings: items }));
    await read;
  });
  jump(alpha.key);
  refused();

  await act(result.current.refreshLiveData);
  jump(alpha.key);
  expect(result.current.confirmRequest).not.toBeNull();
  expect(result.current.inspector).toBeNull();
  expect(discard).not.toHaveBeenCalled();

  confirm();
  await waitFor(() => {
    expect(result.current.confirmRequest).toBeNull();
    expect(result.current.inspector).not.toBeNull();
  });
  expect(discard).toHaveBeenCalledTimes(1);
});

it.each([false, true])('uses a verified schedule receipt immediately, including a dashboard poll during the write (%s)', async poll => {
  const { beginScheduleWrite, finishScheduleWrite, refreshSharedScheduleSettings } = await import('../api/system');
  const { result, jump } = await setup();
  beginScheduleWrite();
  try {
    await act(async () => { expect(await refreshSharedScheduleSettings()).not.toBeNull(); });
    if (poll) await act(result.current.refreshLiveData);
    jump(alpha.key);
    expect(result.current.inspector).toBeNull();
  } finally {
    finishScheduleWrite();
  }
  jump(alpha.key);
  await waitFor(() => expect(drawerSwitch()).toHaveFocus());
});

it('distinguishes a failed refresh from zero matching settings', async () => {
  const { result, catalogue } = await setup('/settings');
  fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'absent-key' } });
  expect(screen.getByText('没有匹配的设置项')).toBeInTheDocument();
  catalogue.mockRejectedValueOnce(new Error('offline'));
  await act(result.current.refreshLiveData);
  expect(screen.getByText(/设置读取失败/)).toBeInTheDocument();
  expect(screen.queryByText('没有匹配的设置项')).not.toBeInTheDocument();
});

it('keeps the source and drafts for absent, scoped, duplicate or unavailable destinations', async () => {
  const { result, jump, edit, catalogue, discard } = await setup();
  edit();
  for (const key of ['absent', 'scoped', 'unscoped', 'fixture']) jump(key);
  expect(result.current.confirmRequest).toBeNull();
  expect(result.current.inspector).toBeNull();
  for (const reply of [{ ok: true, settings: [...timing, alpha, alpha] }, { ok: false, settings: items }]) {
    catalogue.mockResolvedValueOnce(Response.json(reply));
    await act(result.current.refreshLiveData);
    jump(alpha.key);
    expect(result.current.confirmRequest).toBeNull();
    expect(result.current.inspector).toBeNull();
  }
  expect(discard).not.toHaveBeenCalled();
  expect(location.pathname).toBe('/');
});

it('never focuses an ordinary input with the draft of a previous protected field', async () => {
  const { jump } = await setup();
  jump(secret.key);
  expect(drawer()).toHaveFocus();
  fireEvent.change(drawer().querySelector('input')!, { target: { value: 'local-fixture-marker' } });
  const focused: string[] = [];
  const capture = (event: FocusEvent) => {
    const node = event.target;
    if (node instanceof HTMLInputElement && node.closest('aside')) focused.push(node.value);
  };
  document.addEventListener('focus', capture, true);
  try {
    jump(model.key);
    confirm();
    await waitFor(() => expect(focused).toEqual(['fixture']));
  } finally {
    document.removeEventListener('focus', capture, true);
  }
  jump(order.key);
  expect(within(drawer()).getByRole('list')).toHaveFocus();
});

it('accepts identical refreshes but blocks writes from hidden tool drafts after a failed read', async () => {
  const { result, jump, catalogue } = await setup('/behavior');
  const getSwitch = () => within(document.querySelector<HTMLElement>(`[data-tool-key="${tool.key}"]`)!).getByRole('switch');
  fireEvent.click(getSwitch());
  catalogue.mockRejectedValueOnce(new Error('fixture unavailable'));
  await act(result.current.refreshLiveData);
  expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
  fireEvent.keyDown(window, { key: 's', ctrlKey: true });
  expect(writes).toEqual([]);
  await act(result.current.refreshLiveData);
  expect(getSwitch()).toHaveAttribute('aria-checked', 'false');
  jump(beta.key);
  await act(result.current.refreshLiveData);
  confirm();
  await waitFor(() => expect(drawerSwitch()).toHaveFocus());
});

it.each(['/behavior', '/models'])('does not discard a direct save on %s', async path => {
  const { result, jump, held } = await setup(path);
  if (path === '/behavior') {
    fireEvent.change(screen.getByLabelText('选择运行模式'), { target: { value: 'closed-agent' } });
    fireEvent.click(screen.getByRole('button', { name: '应用运行模式' }));
  } else {
    fireEvent.change(within(row(endpoint.key)).getByRole('textbox'), { target: { value: 'https://other.invalid/v1' } });
    fireEvent.change(screen.getByLabelText(/harness\.apiKey/), { target: { value: 'local-fixture-marker' } });
    fireEvent.click(screen.getByRole('button', { name: '保存密钥' }));
  }
  await waitFor(() => expect(writes).toHaveLength(1));
  jump(beta.key);
  const prompt = result.current.confirmRequest;
  await act(async () => held.resolve(Response.json({ ok: false, error: 'fixture' }, { status: 409 })));
  expect(writes.splice(0)).toEqual([path === '/behavior' ? '/api/mode' : '/api/settings/set']);
  expect(prompt).toBeNull();
  expect(location.pathname).toBe(path);
  expect(result.current.inspector).toBeNull();
});

it.each(['/system', '/overview'])('preserves page-local drafts when cancelling on %s', async path => {
  const { result, jump } = await setup(path);
  if (path === '/system') act(() => result.current.setActiveTab('system', 'backups'));
  const control = await screen.findByLabelText(path === '/system' ? '保留天数' : '全局参与模式');
  await waitFor(() => expect(control).toBeEnabled());
  const next = path === '/system' ? '9' : 'closed-agent';
  fireEvent.change(control, { target: { value: next } });
  jump(alpha.key);
  expect(result.current.confirmRequest).not.toBeNull();
  fireEvent.keyDown(window, { key: 'Escape' });
  expect(control).toHaveValue(path === '/system' ? 9 : next);
  jump(alpha.key);
  confirm();
  await waitFor(() => expect(drawerSwitch()).toHaveFocus());
});

it.each(['/memory', '/schedule'])('keeps typed content in an unsubmitted form on %s', async path => {
  const { result, jump } = await setup(path);
  fireEvent.click(screen.getAllByRole('button', { name: path === '/memory' ? '写入记忆' : '新建提醒' })[0]);
  const control = path === '/memory'
    ? screen.getByLabelText('记忆正文')
    : screen.getByPlaceholderText(/输入到期时投递/);
  fireEvent.change(control, { target: { value: 'fixture draft' } });
  jump(alpha.key);
  expect(result.current.confirmRequest).not.toBeNull();
  fireEvent.keyDown(window, { key: 'Escape' });
  expect(control).toHaveValue('fixture draft');
  jump(alpha.key);
  confirm();
  await waitFor(() => expect(drawerSwitch()).toHaveFocus());
});

it('distinguishes the initially selected file from a typed voice path', async () => {
  const { result, jump } = await setup('/memory');
  act(() => result.current.setActiveTab('memory', 'media'));
  const path = await screen.findByDisplayValue('first.wav');
  fireEvent.change(path, { target: { value: 'draft.wav' } });
  jump(alpha.key);
  expect(result.current.confirmRequest?.description).toContain('语音');
  fireEvent.keyDown(window, { key: 'Escape' });
  expect(path).toHaveValue('draft.wav');
  fireEvent.change(path, { target: { value: 'first.wav' } });
  const recipient = screen.getByLabelText('选择语音发送目标会话');
  fireEvent.change(recipient, { target: { value: 'group:27' } });
  jump(alpha.key);
  expect(result.current.confirmRequest?.description).toContain('语音');
  fireEvent.keyDown(window, { key: 'Escape' });
  expect(recipient).toHaveValue('group:27');
  fireEvent.change(recipient, { target: { value: 'group:13' } });
  jump(alpha.key);
  expect(result.current.confirmRequest).toBeNull();
  expect(drawerSwitch()).toHaveFocus();
});

it.each(['missing', 'fallback'])('protects Schedule drafts against a %s source after refresh', async condition => {
  const { jump, result, catalogue } = await setup('/schedule');
  const field = () => screen.getByRole('switch', { name: 'Schedule fixture' });
  fireEvent.click(field());
  const response = condition === 'missing'
    ? { ok: true, settings: [...timing, alpha] }
    : { ok: true, storeError: 'offline', settings: items.map(item => ({ ...item, value: true })) };
  catalogue.mockImplementation(async () => Response.json(response));
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '刷新' })); });
  if (condition === 'fallback') expect(screen.getByText(/设置基准读取失败/)).toBeVisible();
  if (condition === 'missing') {
    jump(alpha.key);
    expect(result.current.confirmRequest?.description).toContain('日程');
    fireEvent.keyDown(window, { key: 'Escape' });
  }
  catalogue.mockImplementation(async () => Response.json({ ok: true, settings: items }));
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '刷新' })); });
  expect(field()).toHaveAttribute('aria-checked', 'true');
});

it('does not lose a Schedule draft decision to an identical poll', async () => {
  const { result, jump } = await setup('/schedule');
  fireEvent.click(screen.getByRole('switch', { name: 'Schedule fixture' }));
  jump(alpha.key);
  await act(result.current.refreshLiveData);
  confirm();
  await waitFor(() => expect(drawerSwitch()).toHaveFocus());
});

it('inhibits both credential-only save paths on a failed catalogue read', async () => {
  const { result, catalogue } = await setup('/models');
  const editor = screen.getByLabelText(/harness\.apiKey/);
  fireEvent.change(editor, { target: { value: 'test-only-marker' } });
  catalogue.mockRejectedValueOnce(new Error('offline'));
  await act(result.current.refreshLiveData);
  expect(editor).toHaveValue('test-only-marker');
  expect(screen.getByRole('button', { name: '保存密钥' })).toBeDisabled();
  expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
  fireEvent.keyDown(window, { key: 's', ctrlKey: true });
  expect(writes).toEqual([]);
});

it('never treats an unverified fallback as a saved draft', async () => {
  const { result, catalogue } = await setup('/behavior');
  const card = document.querySelector<HTMLElement>(`[data-tool-key="${tool.key}"]`)!;
  fireEvent.click(within(card).getByRole('switch'));
  catalogue.mockResolvedValueOnce(Response.json({ ok: true, storeError: 'offline', settings: [{ ...tool, value: false }] }));
  await act(result.current.refreshLiveData);
  expect(result.current.dirtyEntry?.count).toBe(1);
  expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
});

it('uses a new baseline after an explicit drawer discard', async () => {
  const { result, jump, catalogue, held } = await setup();
  jump(beta.key);
  fireEvent.click(drawerSwitch());
  const fresh = { ...beta, editRevision: 'v2' };
  catalogue.mockImplementation(async () => Response.json({ ok: true, settings: [...timing, fresh] }));
  await act(result.current.refreshLiveData);
  fireEvent.click(within(drawer()).getByRole('button', { name: '放弃' }));
  fireEvent.click(drawerSwitch());
  fireEvent.click(within(drawer()).getByRole('button', { name: '保存' }));
  await waitFor(() => expect(writes).toHaveLength(1));
  const call = vi.mocked(fetch).mock.calls.find(([, options]) => options?.method === 'POST')!;
  expect(JSON.parse(String(call[1]?.body))).toMatchObject({ setting: beta.key, expectedRevision: 'v2' });
  await act(async () => held.resolve(Response.json({ ok: false, error: 'fixture' }, { status: 409 })));
  expect(writes.splice(0)).toEqual(['/api/settings/set']);
});

it('rechecks a retained source when a refresh removes its key', async () => {
  const { result, jump, catalogue } = await setup('/behavior');
  const getSwitch = () => within(document.querySelector<HTMLElement>(`[data-tool-key="${tool.key}"]`)!).getByRole('switch');
  fireEvent.click(getSwitch());
  act(() => result.current.setInspector({ kind: 'setting', key: alpha.key }));
  fireEvent.click(drawerSwitch());
  catalogue.mockResolvedValueOnce(Response.json({ ok: true, settings: [...timing, beta] }));
  await act(result.current.refreshLiveData);
  jump(beta.key);
  expect(result.current.confirmRequest?.description).toMatch(/行为参数.*抽屉/);
  fireEvent.keyDown(window, { key: 'Escape' });
  await act(result.current.refreshLiveData);
  expect(drawerSwitch()).toHaveAttribute('aria-checked', 'false');
  expect(getSwitch()).toHaveAttribute('aria-checked', 'false');
});

it('guards a Schedule draft hidden by the history tab', async () => {
  const { result, jump } = await setup('/schedule');
  const control = () => screen.getByRole('switch', { name: 'Schedule fixture' });
  fireEvent.click(control());
  act(() => result.current.setActiveTab('schedule', 'runs'));
  expect(result.current.dirtyEntry).toBeNull();
  jump(alpha.key);
  expect(result.current.confirmRequest?.description).toContain('日程');
  fireEvent.keyDown(window, { key: 'Escape' });
  act(() => result.current.setActiveTab('schedule', 'upcoming'));
  expect(control()).toHaveAttribute('aria-checked', 'true');
});

it('hides destinations until the desktop session is confirmed', async () => {
  vi.spyOn(client, 'readDesktopBearer').mockReturnValue('fixture');
  vi.spyOn(client, 'fetchAuthStatus').mockRejectedValueOnce(new Error('offline')).mockResolvedValue({
    ok: true, passwordSet: true, authenticated: true, authKind: 'desktop',
  });
  vi.stubGlobal('fetch', vi.fn(async () => Response.json({ ok: true, settings: items })));
  const { result } = renderHook(useConsole, {
    wrapper: ({ children }) => <ConsoleProvider>{children}<CommandPalette /></ConsoleProvider>,
  });
  await waitFor(() => expect(result.current.authLoading).toBe(false));
  expect(result.current.settingsAvailable).toBe(false);
  act(() => result.current.jumpToSetting(alpha.key));
  expect(result.current.inspector).toBeNull();
  act(() => result.current.setPaletteOpen(true));
  const input = screen.getByRole('combobox', { name: '全局命令搜索' });
  fireEvent.change(input, { target: { value: '刷新' } });
  fireEvent.click(screen.getByText('立即刷新运行状态'));
  await waitFor(() => expect(result.current.settingsAvailable).toBe(true));
});

it('asks once for both editors, supports Escape and rejects a cancelled intent', async () => {
  const { result, jump, edit, discard } = await setup();
  edit();
  act(() => result.current.setInspector({ kind: 'setting', key: alpha.key }));
  fireEvent.click(drawerSwitch());
  jump(beta.key);
  const original = result.current.confirmRequest!;
  expect(original.description).toContain('页面草稿');
  expect(original.description).toContain('抽屉');
  fireEvent.keyDown(window, { key: 'Escape' });
  await act(async () => original.onConfirm());
  expect(discard).not.toHaveBeenCalled();
  expect(location.pathname).toBe('/');
  expect(drawerSwitch()).toHaveAttribute('aria-checked', 'false');
  jump(beta.key);
  confirm();
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  expect(discard).toHaveBeenCalledTimes(1);
  expect(result.current.inspector).toEqual({ kind: 'setting', key: beta.key });
  expect(drawerSwitch()).toHaveFocus();
  expect(location.pathname).toBe('/settings');
});

it.each(['page', 'drawer', 'target', 'scope', 'missing scope', 'expiry', 'pending', 'save'])(
  'rechecks %s before discarding', async change => {
    const { result, jump, edit, discard, catalogue } = await setup();
    const save = deferred<void>();
    edit(vi.fn(() => save.promise));
    act(() => result.current.setInspector({ kind: 'setting', key: beta.key }));
    fireEvent.click(drawerSwitch());
    jump(alpha.key);
    const original = result.current.confirmRequest!;
    expect(original.description).toContain('页面草稿');
    const delayed = deferred<Response>();
    if (change === 'page') edit();
    if (change === 'drawer') {
      fireEvent.click(drawerSwitch());
      fireEvent.click(drawerSwitch());
    }
    if (change === 'save') fireEvent.click(screen.getAllByText('保存').at(-1)!);
    if (change === 'pending') {
      catalogue.mockReturnValueOnce(delayed.promise);
      act(() => { void result.current.refreshLiveData(); });
    }
    if (change === 'target' || change.endsWith('scope') || change === 'expiry') {
      const stale = change.endsWith('scope') ? { scope: change === 'scope' ? 'local' : undefined } : { editRevision: 'v2' };
      catalogue.mockResolvedValueOnce(change === 'expiry'
        ? Response.json({ ok: false }, { status: 401 })
        : Response.json({ ok: true, settings: [...timing, { ...alpha, ...stale }, beta] }));
      await act(result.current.refreshLiveData);
    }
    await act(async () => original.onConfirm());
    await act(async () => {
      delayed.resolve(Response.json({ ok: true, settings: items }));
      save.resolve();
    });
    expect(discard).not.toHaveBeenCalled();
    expect(location.pathname).not.toBe('/settings');
  },
);

it('reveals the exact row, preserves compatible filters and drafts, and refocuses repeated jumps', async () => {
  const { jump } = await setup('/settings');
  const search = screen.getByPlaceholderText(/搜索设置键名/);
  const group = screen.getByLabelText('按设置分组筛选');
  const toggle = screen.getByRole('switch', { name: '仅看非默认值' });
  const control = within(row(alpha.key)).getByRole('switch');
  fireEvent.click(control);
  fireEvent.change(search, { target: { value: 'fixture' } });
  fireEvent.change(group, { target: { value: 'tools' } });
  fireEvent.click(toggle);
  jump(alpha.key, false);
  expect(control).toHaveFocus();
  expect(control).toHaveAttribute('aria-checked', 'false');
  expect(toggle).toHaveAttribute('aria-checked', 'true');
  jump(beta.key, false);
  expect(search).toHaveValue('fixture');
  expect(group).toHaveValue('tools');
  expect(screen.getByRole('status')).toHaveTextContent(/仅看非默认/);
  expect(within(row(beta.key)).getByRole('switch')).toHaveFocus();
  jump(beta.key);
  fireEvent.click(drawerSwitch());
  search.focus();
  jump(beta.key);
  expect(drawerSwitch()).toHaveFocus();
  expect(drawerSwitch()).toHaveAttribute('aria-checked', 'true');
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(control).toHaveAttribute('aria-checked', 'false');
  jump(managed.key);
  confirm();
  await waitFor(() => expect(drawer()).toHaveFocus());
  expect(within(drawer()).queryByRole('switch')).toBeNull();
  expect(control).toHaveAttribute('aria-checked', 'false');
});

it('uses history links only for known global entries', async () => {
  const { result } = await setup('/settings');
  act(() => result.current.setActiveTab('settings', 'history'));
  for (const name of ['unknown', 'scoped']) {
    fireEvent.click(await screen.findByRole('button', { name }));
    expect(result.current.activeTabs.settings).toBe('history');
    expect(result.current.inspector).toBeNull();
  }
  fireEvent.click(screen.getByRole('button', { name: alpha.key }));
  expect(result.current.activeTabs.settings).toBe('registry');
  expect(drawerSwitch()).toHaveFocus();
});

it.each([
  ['/behavior', '[data-tool-key]', tool.key],
  ['/models', '[data-setting-key]', model.key],
])('resolves the actual link on %s', async (path, selector, key) => {
  const { result } = await setup(path);
  const card = Array.from(document.querySelectorAll<HTMLElement>(selector))
    .find(item => item.dataset.toolKey === key || item.dataset.settingKey === key)!;
  fireEvent.click(within(card).getByRole('button', { name: '在设置库中定位' }));
  expect(result.current.inspector).toEqual({ kind: 'setting', key });
  expect(row(key)).toHaveClass('row-flash');
  expect(drawer().contains(document.activeElement)).toBe(true);
});
