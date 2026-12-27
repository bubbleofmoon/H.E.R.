import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { markSessionChanged } from '../../api/client';
import { hasActiveScheduleWrites } from '../../api/system';
import { InspectorDrawer } from '../../components/InspectorDrawer';
import { ConfirmModal, StickySaveBar, ToastHost } from '../../components/Primitives';
import { ConsoleProvider } from '../../stores/consoleStore';
import { MemoryLibraryTab } from '../memory/MemoryLibraryTab';
import { ModelRoutesTab } from '../models/ModelRoutesTab';
import { SettingsRegistryTab } from './SettingsRegistryTab';

vi.mock('../memory/MemoryMigrationCard', () => ({ MemoryMigrationCard: () => null }));

const DIGEST = 'memory.digest.time';
const BACKUP = 'backup.time';
const CHECK = 'memory.digest.checkMinute';
const CAP = 'reminders.maxTotal';
const BATCH = '/api/settings/schedule';

type Values = Record<string, string | number | boolean>;

function receipt(settings: Values) {
  return { ok: true, applied: Object.entries(settings).map(([setting, value], i) =>
    ({ setting, value, revision: i + 1, changed: true })).reverse() };
}

const PROTECTED = 'fixture.protected';
const INITIAL = { [DIGEST]: '03:00', [BACKUP]: '04:00', [CHECK]: 21 };

async function fixture(surface: 'settings' | 'memory' | 'models' = 'settings') {
  const saved: Values = { ...INITIAL, [CAP]: 20, [PROTECTED]: false };
  const requests: { path: string; body: Record<string, unknown> }[] = [];
  const write = vi.fn(async (settings: Values) => {
    Object.assign(saved, settings);
    return Response.json(receipt(settings));
  });
  const reset = vi.fn(async () => {
    saved[DIGEST] = '02:24';
    return Response.json({ ok: true, setting: DIGEST, value: saved[DIGEST], changed: true, revision: 2 });
  });
  function read(values: Values = saved, extra: Record<string, unknown> = {}) {
    return Response.json({
      ok: true,
      ...extra,
      settings: Object.entries(values).map(([key, value]) => ({
        key, value, default: key === DIGEST ? '02:24' : value, group: 'schedule', scope: 'global', applies: 'live', label: key, hint: '',
        confirm: key === PROTECTED,
        kind: key === PROTECTED ? { type: 'switch' } : typeof value === 'string' ? { type: 'daily time' }
          : { type: 'integer', min: 0, max: key === CHECK ? 29 : 10000 },
      })),
    });
  }

  const reads = vi.fn<() => Response | Promise<Response>>(() => read());
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    const path = String(input);
    if (path === '/api/auth/status') return Response.json({ ok: true, authenticated: true, passwordSet: true });
    if (path === '/api/settings') return reads();
    if (path === '/api/settings/models') return Response.json({ ok: true, routes: [], conversations: [] });
    if (init?.method === 'POST' && path.startsWith('/api/settings/')) {
      const body = JSON.parse(String(init.body));
      requests.push({ path, body });
      if (path === BATCH) return write(body.settings);
      if (path === '/api/settings/reset') return reset();
      if (path === '/api/settings/set' && [CAP, PROTECTED].includes(body.setting)) {
        saved[body.setting] = body.value;
        return Response.json({ ok: true, ...body, changed: true, revision: 2 });
      }
      return Response.json({ ok: false, error: 'standalone timing write' }, { status: 400 });
    }
    return Response.json({ ok: true });
  }));
  window.history.replaceState(null, '', '/' + surface);
  render(<ConsoleProvider>
    {surface === 'settings' ? <SettingsRegistryTab /> : surface === 'models' ? <ModelRoutesTab /> : <MemoryLibraryTab />}
    <InspectorDrawer /><StickySaveBar /><ToastHost /><ConfirmModal />
  </ConsoleProvider>);
  await waitFor(() => expect(field(DIGEST)).toHaveValue(INITIAL[DIGEST]));
  async function refresh() {
    const before = reads.mock.calls.length;
    await act(async () => { document.dispatchEvent(new Event('visibilitychange')); });
    expect(reads.mock.calls.length).toBeGreaterThan(before);
  }
  return { requests, saved, write, reads, reset, read, refresh };
}

function card(key: string) {
  return document.querySelector<HTMLElement>(`[data-setting-key="${key}"]`);
}

function field(key: string) {
  return card(key)?.querySelector('input') ?? screen.getByLabelText(key);
}

function edit(values: Values) {
  for (const [key, value] of Object.entries(values)) {
    if (typeof value === 'boolean') fireEvent.click(within(card(key)!).getByRole('switch'));
    else fireEvent.change(field(key), { target: { value: String(value) } });
  }
}

function save() {
  fireEvent.keyDown(window, { key: 's', ctrlKey: true });
}

afterEach(() => {
  vi.unstubAllGlobals();
  expect(hasActiveScheduleWrites()).toBe(false);
});

it('groups times hidden by registry filtering', async () => {
  const { requests, saved } = await fixture();
  edit({ [DIGEST]: '04:00' });
  fireEvent.change(screen.getByPlaceholderText(/搜索设置/), { target: { value: BACKUP } });
  await waitFor(() => expect(card(DIGEST)).toBeNull());
  edit({ [BACKUP]: '03:00' });
  save();
  const settings = { [DIGEST]: '04:00', [BACKUP]: '03:00' };
  await waitFor(() => expect(saved).toMatchObject(settings));
  expect(requests).toEqual([{ path: BATCH, body: { settings, expectedTiming: INITIAL } }]);
});

it('saves the drawer before a page draft and keeps the page draft', async () => {
  const { requests, saved } = await fixture();
  edit({ [DIGEST]: '02:18' });
  fireEvent.click(within(card(BACKUP)!).getByRole('button', { name: /详情抽屉/ }));
  const drawer = await screen.findByRole('complementary');
  fireEvent.change(drawer.querySelector('input')!, { target: { value: '06:10' } });
  save();
  await waitFor(() => expect(saved[BACKUP]).toBe('06:10'));
  expect(requests).toEqual([{ path: BATCH, body: { settings: { [BACKUP]: '06:10' }, expectedTiming: INITIAL } }]);
  expect(field(DIGEST)).toHaveValue('02:18');
  expect(saved[DIGEST]).toBe('03:00');
});

it('aborts a stale confirmation without writing any key and keeps the later draft', async () => {
  const { requests, saved, write } = await fixture('settings');
  edit({ [DIGEST]: '02:17', [PROTECTED]: true, [CAP]: 19 });
  save();
  expect(screen.getByRole('button', { name: '确认保存' })).toBeInTheDocument();
  edit({ [CHECK]: 20 });
  fireEvent.click(screen.getByRole('button', { name: '确认保存' }));
  await screen.findByText(/草稿或日程已变化/);
  expect(write).not.toHaveBeenCalled();
  expect(requests).toEqual([]);
  expect(saved).toMatchObject({ ...INITIAL, [CAP]: 20 });
  expect(saved).not.toHaveProperty(PROTECTED, true);
  expect(field(DIGEST)).toHaveValue('02:17');
  expect(field(CHECK)).toHaveDisplayValue('20');
});

it('does not announce an old-session timing save after the session changes', async () => {
  const { write } = await fixture('settings');
  let begin!: () => void;
  let finish!: () => void;
  const started = new Promise<void>(resolve => { begin = resolve; });
  const pending = new Promise<void>(resolve => { finish = resolve; });
  write.mockImplementationOnce(async settings => {
    begin();
    await pending;
    return Response.json(receipt(settings));
  });
  edit({ [DIGEST]: '02:17' });
  const saveButton = screen.getByRole('button', { name: '保存' });
  save();
  await act(async () => {
    await started;
    expect(saveButton).toBeDisabled();
    markSessionChanged();
    finish();
    await pending;
  });
  await waitFor(() => expect(saveButton).not.toBeDisabled());
  expect(write).toHaveBeenCalledOnce();
  expect(screen.queryByText(/草稿或日程已变化/)).toBeNull();
  expect(screen.queryByText(/已保存 1 项/)).toBeNull();
});

it('does not report a changed-session preflight failure', async () => {
  const { reads, requests } = await fixture();
  edit({ [CAP]: 30 });
  const saveButton = screen.getByRole('button', { name: '保存' });
  let begin!: () => void;
  let finish!: () => void;
  const started = new Promise<void>(resolve => { begin = resolve; });
  const pending = new Promise<void>(resolve => { finish = resolve; });
  reads.mockImplementationOnce(async () => {
    begin();
    await pending;
    return Response.json({ ok: false }, { status: 503 });
  });

  save();
  await act(async () => {
    await started;
    expect(saveButton).toBeDisabled();
    markSessionChanged();
    finish();
    await pending;
  });
  await waitFor(() => expect(saveButton).not.toBeDisabled());
  expect(requests).toEqual([]);
  expect(screen.queryByText(/无法验证当前设置/)).toBeNull();
  expect(screen.queryByText(/草稿或日程已变化/)).toBeNull();
});

it('keeps a drawer timing draft silent when the session changes during refresh', async () => {
  const { reads, read } = await fixture();
  fireEvent.click(within(card(BACKUP)!).getByRole('button', { name: /详情抽屉/ }));
  const drawer = await screen.findByRole('complementary');
  const input = drawer.querySelector('input')!;
  fireEvent.change(input, { target: { value: '06:10' } });
  let begin!: () => void;
  let finish!: () => void;
  const started = new Promise<void>(resolve => { begin = resolve; });
  const pending = new Promise<void>(resolve => { finish = resolve; });
  reads.mockImplementationOnce(() => read());
  reads.mockImplementationOnce(async () => {
    begin();
    await pending;
    return read();
  });

  save();
  await act(async () => {
    await started;
    expect(drawer).toHaveAttribute('aria-busy', 'true');
    markSessionChanged();
    finish();
    await pending;
  });
  await waitFor(() => expect(drawer).toHaveAttribute('aria-busy', 'false'));
  expect(input).toHaveValue('06:10');
  expect(screen.queryByText(/已保存日程时间/)).toBeNull();
});

it('sends exact timing, warns on a lost response, and never replays', async () => {
  const { requests, saved, write } = await fixture('memory');
  write.mockImplementationOnce(async () => {
    Object.assign(saved, { [DIGEST]: '02:17', [CHECK]: 20 });
    throw new Error('lost');
  });
  edit({ [DIGEST]: '02:17', [CHECK]: 20 });
  save();
  await waitFor(() => expect(screen.getByText(/结果未确认/)).toBeInTheDocument());
  expect(requests).toHaveLength(1);
  expect(requests[0]).toEqual({
    path: BATCH,
    body: { expectedTiming: INITIAL, settings: { [DIGEST]: '02:17', [CHECK]: 20 } },
  });
  const warning = screen.getByText(/结果未确认/);
  expect(warning).toHaveTextContent(/读取|重读|刷新|核对/);
  expect(write).toHaveBeenCalledTimes(1);
});

it('keeps cap after a timing collision and retries only timing', async () => {
  const { requests, saved, write } = await fixture('settings');
  write.mockImplementationOnce(async () => Response.json({ error: 'collision' }, { status: 409 }));
  edit({ [DIGEST]: '02:17', [CAP]: 19 });
  save();
  await screen.findByText(/已保存 1 项.*保存被拒绝/);
  expect(saved[CAP]).toBe(19);
  expect(saved[DIGEST]).toBe('03:00');
  save();
  await waitFor(() => expect(saved[DIGEST]).toBe('02:17'));
  expect(requests).toHaveLength(3);
  expect(requests[2]).toEqual({
    path: BATCH,
    body: { expectedTiming: INITIAL, settings: { [DIGEST]: '02:17' } },
  });
});

it('uses a fresh confirmation after another browser wins during review', async () => {
  const { requests, saved, write } = await fixture();
  const stale = (time: string) => async () => {
    saved[BACKUP] = time;
    return Response.json({ ok: false, code: 'scheduleTimingConflict', error: 'stale' }, { status: 409 });
  };
  write.mockImplementationOnce(stale('05:00')).mockImplementationOnce(stale('06:00'));
  edit({ [DIGEST]: '02:17' });
  save();
  await screen.findByText(/日程时间已在别处更改/);
  save();
  const confirm = () => screen.getByRole('button', { name: '确认并保存' });
  expect(screen.getByText(/原值为摘要/)).toHaveTextContent(/04:00.*05:00.*02:17/);
  fireEvent.click(confirm());
  await waitFor(() => expect(screen.queryByRole('button', { name: '确认并保存' })).toBeNull());
  expect(requests).toHaveLength(2);
  save();
  expect(screen.getByText(/原值为摘要/)).toHaveTextContent(/04:00.*06:00.*02:17/);
  fireEvent.click(confirm());
  await waitFor(() => expect(saved[DIGEST]).toBe('02:17'));
  expect(requests[2].body.expectedTiming).toEqual({ ...INITIAL, [BACKUP]: '06:00' });
});

it('keeps a newer edit and serializes writes when the drawer and page compete', async () => {
  const { requests, saved, write } = await fixture();
  let reply!: () => void;
  const pending = new Promise<void>(resolve => { reply = resolve; });
  write.mockImplementationOnce(async settings => {
    await pending;
    Object.assign(saved, settings);
    return Response.json(receipt(settings));
  });
  edit({ [DIGEST]: '02:18' });
  save();
  await waitFor(() => expect(requests).toHaveLength(1));
  edit({ [DIGEST]: '02:19' });
  fireEvent.click(within(card(BACKUP)!).getByRole('button', { name: /详情抽屉/ }));
  const drawer = await screen.findByRole('complementary');
  fireEvent.change(drawer.querySelector('input')!, { target: { value: '06:10' } });
  save();
  await screen.findByText(/已有日程设置写入/);
  expect(requests).toHaveLength(1);
  reply();
  await screen.findByText(/已保存 1 项/);
  expect(field(DIGEST)).toHaveValue('02:19');
  expect(drawer.querySelector('input')).toHaveValue('06:10');
  expect(saved).toMatchObject({ ...INITIAL, [DIGEST]: '02:18' });
});

it.each(['complete', 'incomplete', 'unavailable', 'first-only'])(
  'reports the verified timing refresh after drawer Save (%s)', async status => {
    const { reads, read, saved, requests } = await fixture();
    const input = await drawerField(DIGEST);
    fireEvent.change(input, { target: { value: '02:17' } });
    const failed = () => read(saved, { storeError: 'offline' });
    reads.mockClear().mockImplementationOnce(status === 'first-only' ? () => read() : failed);
    if (status === 'incomplete') reads.mockImplementationOnce(() => read({ [DIGEST]: saved[DIGEST] }));
    if (status === 'unavailable' || status === 'first-only') reads.mockImplementationOnce(failed);
    save();
    const toast = await screen.findByText(/已保存日程时间|日程时间已保存/);
    expect(requests).toEqual([{ path: BATCH, body: { settings: { [DIGEST]: '02:17' }, expectedTiming: INITIAL } }]);
    expect(reads).toHaveBeenCalledTimes(2);
    const verified = status === 'complete' || status === 'first-only';
    expect(toast).toHaveTextContent(verified ? /^已保存日程时间$/ : /刷新失败/);
    expect(toast.closest('[role="status"]')?.querySelector(verified ? '.text-success-fg' : '.text-warn-fg')).toBeTruthy();
  },
);

it('advances the drawer baseline after a commit that preserves a later edit', async () => {
  const { requests, saved, write } = await fixture();
  let reply!: () => void;
  const pending = new Promise<void>(resolve => { reply = resolve; });
  write.mockImplementationOnce(async settings => {
    await pending;
    Object.assign(saved, settings);
    return Response.json(receipt(settings));
  });
  fireEvent.click(within(card(DIGEST)!).getByRole('button', { name: /详情抽屉/ }));
  const drawer = await screen.findByRole('complementary');
  const input = drawer.querySelector('input')!;
  fireEvent.change(input, { target: { value: '02:17' } });
  save();
  await waitFor(() => expect(requests).toHaveLength(1));
  fireEvent.change(input, { target: { value: '02:18' } });
  reply();
  await waitFor(() => expect(drawer).toHaveAttribute('aria-busy', 'false'));
  expect(saved[DIGEST]).toBe('02:17');

  save();
  await waitFor(() => expect(requests).toHaveLength(2));
  expect(screen.queryByRole('button', { name: '确认并保存' })).toBeNull();
  expect(requests[1]).toEqual({
    path: BATCH,
    body: {
      settings: { [DIGEST]: '02:18' },
      expectedTiming: { ...INITIAL, [DIGEST]: '02:17' },
    },
  });
});

it.each([true, false])('uses the follow-up settings read after Reset (recovered=%s)', async recovered => {
  const { reads, read, saved, requests } = await fixture();
  fireEvent.click(within(card(DIGEST)!).getByRole('button', { name: '恢复默认' }));
  const confirm = await screen.findByRole('button', { name: '确认恢复' });
  const failed = () => read(saved, { storeError: 'offline' });
  reads.mockClear().mockImplementationOnce(failed);
  if (!recovered) reads.mockImplementationOnce(failed);
  fireEvent.click(confirm);
  const toast = await screen.findByText(/已恢复默认/);
  expect(toast).toHaveTextContent(recovered ? /^已恢复默认 memory\.digest\.time$/ : /刷新失败/);
  expect(toast.closest('[role="status"]')?.querySelector(recovered ? '.text-success-fg' : '.text-warn-fg')).toBeTruthy();
  expect(requests).toEqual([{ path: '/api/settings/reset', body: { setting: DIGEST, expectedTiming: INITIAL } }]);
  expect(reads).toHaveBeenCalledTimes(2);
});

it.each(['settings', 'memory', 'drawer'] as const)('resets just the selected setting in %s', async surface => {
  const { requests, saved } = await fixture(surface === 'memory' ? surface : 'settings');
  edit({ [DIGEST]: '02:18', [CHECK]: 20 });
  if (surface === 'drawer') {
    fireEvent.click(within(card(DIGEST)!).getByRole('button', { name: /详情抽屉/ }));
  }
  const target = surface === 'drawer' ? await screen.findByRole('complementary') : card(DIGEST)!;
  fireEvent.click(within(target).getByRole('button', { name: '恢复默认' }));
  fireEvent.click(await screen.findByRole('button', { name: '确认恢复' }));
  await screen.findByText(/已恢复默认/);
  expect(requests).toEqual([{ path: '/api/settings/reset', body: { setting: DIGEST, expectedTiming: INITIAL } }]);
  expect(saved).toMatchObject({ ...INITIAL, [DIGEST]: '02:24' });
  expect(field(CHECK)).toHaveValue(20);
  expect(field(DIGEST)).toHaveValue(surface === 'drawer' ? '02:18' : '02:24');
});

it('reads back a dropped reset response without overwriting a later edit', async () => {
  const { reset, reads, saved, requests } = await fixture();
  let reply!: () => void;
  const pending = new Promise<void>(resolve => { reply = resolve; });
  reset.mockImplementationOnce(async () => {
    await pending;
    saved[DIGEST] = '02:24';
    throw new Error('lost response');
  });
  fireEvent.click(within(card(DIGEST)!).getByRole('button', { name: '恢复默认' }));
  fireEvent.click(await screen.findByRole('button', { name: '确认恢复' }));
  await waitFor(() => expect(reset).toHaveBeenCalledTimes(1));
  expect(hasActiveScheduleWrites()).toBe(true);
  edit({ [DIGEST]: '02:27' });
  reads.mockClear();
  reply();
  await screen.findByText(/结果未确认/);
  expect(reads).toHaveBeenCalled();
  expect(field(DIGEST)).toHaveValue('02:27');
  expect(requests).toHaveLength(1);
});

async function drawerField(key: string) {
  fireEvent.click(within(card(key)!).getByRole('button', { name: /详情抽屉/ }));
  return (await screen.findByRole('complementary')).querySelector('input')!;
}

it.each([
  ['settings', false], ['drawer', false], ['settings', true], ['drawer', true],
] as const)('retires a lost save before external revert in %s with delayed readback %s', async (surface, delayed) => {
  const { requests, saved, write, reads, refresh } = await fixture();
  const input = surface === 'drawer' ? await drawerField(DIGEST) : field(DIGEST);
  write.mockImplementationOnce(async settings => {
    Object.assign(saved, settings);
    reads.mockClear();
    if (delayed) {
      const unavailable = () => Response.json({ ok: false }, { status: 503 });
      reads.mockImplementationOnce(unavailable).mockImplementationOnce(unavailable);
    }
    throw new Error('lost response');
  });
  fireEvent.change(input, { target: { value: '05:00' } });
  save();
  await screen.findByText(/结果未确认/);
  expect(reads).toHaveBeenCalled();
  if (delayed) await refresh();
  expect(input).toHaveValue('05:00');

  saved[DIGEST] = INITIAL[DIGEST];
  await refresh();
  expect(input).toHaveValue(INITIAL[DIGEST]);
  edit({ [CHECK]: 22 });
  save();
  await waitFor(() => expect(saved[CHECK]).toBe(22));
  expect(requests).toHaveLength(2);
  expect(requests[1]).toEqual({ path: BATCH, body: { settings: { [CHECK]: 22 }, expectedTiming: INITIAL } });
});

it('keeps an untrusted refresh from redirecting the drawer shortcut to a page draft', async () => {
  const { requests, saved, reads, read, refresh } = await fixture();
  edit({ [CAP]: 25 });
  const input = await drawerField(BACKUP);
  fireEvent.change(input, { target: { value: '06:10' } });

  reads.mockReturnValueOnce(read({ ...saved, [BACKUP]: '06:10' }, { storeError: 'unavailable' }));
  await refresh();
  const withoutBackup = Object.fromEntries(Object.entries(saved).filter(([key]) => key !== BACKUP));
  reads.mockReturnValueOnce(read(withoutBackup));
  await refresh();
  expect(input).toHaveValue('06:10');
  expect(field(CAP)).toHaveDisplayValue('25');
  save();
  await screen.findByText(/请核对刷新后的日程时间再保存/);
  expect(requests).toHaveLength(0);
  save();
  await waitFor(() => expect(saved[BACKUP]).toBe('06:10'));
  expect(saved[CAP]).toBe(20);
  expect(requests).toEqual([{
    path: BATCH, body: { settings: { [BACKUP]: '06:10' }, expectedTiming: INITIAL },
  }]);
});

it.each(['models', 'drawer'] as const)('reviews a winning change before retry from %s', async surface => {
  const { requests, saved, write } = await fixture(surface === 'models' ? surface : 'settings');
  const input = surface === 'drawer' ? await drawerField(DIGEST) : field(DIGEST);
  write.mockImplementationOnce(async () => {
    saved[BACKUP] = '05:00';
    return Response.json({ ok: false, code: 'scheduleTimingConflict', error: 'stale' }, { status: 409 });
  });
  fireEvent.change(input, { target: { value: '02:17' } });
  save();
  await screen.findByText(/日程时间已在别处更改/);
  expect(input).toHaveValue('02:17');
  save();
  expect(screen.getByText(/原值为摘要/)).toHaveTextContent(/04:00.*05:00.*02:17/);
  expect(requests).toHaveLength(1);
  fireEvent.click(screen.getByRole('button', { name: '确认并保存' }));
  await waitFor(() => expect(saved[DIGEST]).toBe('02:17'));
  expect(requests[1]).toEqual({
    path: BATCH, body: { settings: { [DIGEST]: '02:17' }, expectedTiming: { ...INITIAL, [BACKUP]: '05:00' } },
  });
});

it.each(['settings', 'drawer'] as const)('shows the verified time when the dashboard read fails in %s', async surface => {
  const { saved, write, reads, read } = await fixture();
  const input = surface === 'drawer' ? await drawerField(DIGEST) : field(DIGEST);
  write.mockImplementationOnce(async settings => {
    Object.assign(saved, settings);
    reads.mockImplementationOnce(() => read())
      .mockImplementationOnce(() => read({ ...saved, ...INITIAL }, { storeError: 'unavailable' }));
    return Response.json(receipt(settings));
  });
  fireEvent.change(input, { target: { value: '05:00' } });
  save();
  await screen.findByText(/已保存( 1 项|日程时间)/);
  expect(input).toHaveValue('05:00');
  expect(field(DIGEST)).toHaveValue('05:00');
});
