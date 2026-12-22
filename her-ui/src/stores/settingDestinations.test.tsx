import { act, fireEvent, renderHook, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { SettingItemView } from '../api/client';
import { InspectorDrawer } from '../components/InspectorDrawer';
import { ConfirmModal, StickySaveBar } from '../components/Primitives';
import { BehaviorParamsTab } from '../pages/behavior/BehaviorParamsTab';
import { ModelRoutesTab } from '../pages/models/ModelRoutesTab';
import { SettingsHistoryTab } from '../pages/settings/SettingsHistoryTab';
import { SettingsRegistryTab } from '../pages/settings/SettingsRegistryTab';
import { ConsoleProvider, useConsole } from './consoleStore';

const alpha: SettingItemView = {
  key: 'fixture.alpha', group: 'tools', label: 'Alpha', hint: '', applies: 'live',
  value: true, default: false, kind: { type: 'switch' }, editRevision: 'v1',
};
const beta = { ...alpha, key: 'fixture.beta', label: 'Beta', value: false };
const managed = { ...beta, key: 'fixture.managed', managedBy: 'consoleAuth', kind: { type: 'password' } };
const model = { ...beta, key: 'harness.model', group: 'model and cost', kind: { type: 'string' }, value: 'fixture' };
const tool = { ...alpha, key: 'socialV2.tools.sendVoice' };
const items = [alpha, beta, managed, model, tool, { ...beta, key: 'scoped', scope: 'conversation' }];
const writes: string[] = [];

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(done => { resolve = done; });
  return { promise, resolve };
}

function Screen() {
  const { page, activeTabs } = useConsole();
  return <>
    {page === 'settings' && activeTabs.settings === 'registry' && <SettingsRegistryTab />}
    {page === 'settings' && activeTabs.settings === 'history' && <SettingsHistoryTab />}
    {page === 'behavior' && <BehaviorParamsTab />}
    {page === 'models' && <ModelRoutesTab />}
    <InspectorDrawer />
    <ConfirmModal />
    <StickySaveBar />
  </>;
}

async function setup(path = '/') {
  window.history.replaceState(null, '', path);
  const catalogue = vi.fn(async () => Response.json({ ok: true, settings: items }));
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    if (init?.method && init.method !== 'GET') writes.push(String(input));
    if (input === '/api/settings') return catalogue();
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
    wrapper: ({ children }) => <ConsoleProvider>{children}<Screen /></ConsoleProvider>,
  });
  await waitFor(() => expect(result.current.settingsAvailable).toBe(true));
  const discard = vi.fn();
  const edit = (save = vi.fn()) => act(() => result.current.setDirtyEntry({
    label: '页面草稿', count: 1, onDiscard: discard, onSave: save,
  }));
  const jump = (key: string, drawer = true) => act(() => result.current.jumpToSetting(key, drawer));
  return { result, jump, edit, catalogue, discard };
}

afterEach(() => {
  vi.unstubAllGlobals();
  expect(writes.splice(0)).toEqual([]);
});

const drawer = () => screen.getByRole('complementary');
const drawerSwitch = () => within(drawer()).getByRole('switch');
const confirm = () => fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: '放弃并定位' }));
const row = (key: string) => document.querySelector<HTMLElement>(`[data-setting-key="${key}"]`)!;

it('keeps the source and drafts for absent, scoped, duplicate or unavailable destinations', async () => {
  const { result, jump, edit, catalogue, discard } = await setup();
  edit();
  for (const key of ['absent', 'scoped', 'fixture']) jump(key);
  expect(result.current.confirmRequest).toBeNull();
  expect(result.current.inspector).toBeNull();
  for (const reply of [{ ok: true, settings: [alpha, alpha] }, { ok: false, settings: items }]) {
    catalogue.mockResolvedValueOnce(Response.json(reply));
    await act(result.current.refreshLiveData);
    jump(alpha.key);
    expect(result.current.confirmRequest).toBeNull();
    expect(result.current.inspector).toBeNull();
  }
  expect(discard).not.toHaveBeenCalled();
  expect(location.pathname).toBe('/');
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

it.each(['page', 'drawer', 'target', 'scope', 'expiry', 'pending', 'save'])(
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
    if (change === 'target' || change === 'scope' || change === 'expiry') {
      const stale = change === 'scope' ? { scope: 'local' } : { editRevision: 'v2' };
      catalogue.mockResolvedValueOnce(change === 'expiry'
        ? Response.json({ ok: false }, { status: 401 })
        : Response.json({ ok: true, settings: [{ ...alpha, ...stale }, beta] }));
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
