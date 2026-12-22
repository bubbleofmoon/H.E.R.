import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { markSessionChanged } from '../api/client';
import { hasActiveScheduleWrites } from '../api/system';
import { ConfirmModal, StickySaveBar, ToastHost } from '../components/Primitives';
import { ConsoleProvider } from '../stores/consoleStore';
import { SchedulePage } from './SchedulePage';

const DIGEST = 'memory.digest.time';
const BACKUP = 'backup.time';
const CHECK = 'memory.digest.checkMinute';
const CAP = 'reminders.maxTotal';
const BATCH = '/api/settings/schedule';
const INITIAL = { [DIGEST]: '03:00', [BACKUP]: '04:00', [CHECK]: 21 };
const conflict = () => Response.json(
  { ok: false, code: 'scheduleTimingConflict', error: 'changed' }, { status: 409 });

type Values = Record<string, string | number>;

function receipt(settings: Values) {
  return { ok: true, applied: Object.entries(settings).map(([setting, value], i) =>
    ({ setting, value, revision: i + 1, changed: true })).reverse() };
}

async function fixture(initial: Values = {}) {
  const saved: Values = { ...INITIAL, [CAP]: 20, ...initial };
  const requests: { path: string; body: Record<string, unknown> }[] = [];
  const write = vi.fn(async (settings: Values) => {
    Object.assign(saved, settings);
    return Response.json(receipt(settings));
  });
  let readError = false;
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    const path = String(input);
    if (path === '/api/auth/status') return Response.json({ ok: true, authenticated: true, passwordSet: true });
    if (path === '/api/settings') {
      const settings = Object.entries(saved).map(([key, value]) => ({
        key, value, default: key === DIGEST ? INITIAL[DIGEST] : value, group: 'schedule', scope: 'global', applies: 'live', label: key, hint: '',
        kind: typeof value === 'string' ? { type: 'daily time' } : { type: 'integer', min: 0, max: key === CHECK ? 29 : 10000 },
      }));
      return Response.json({ ok: true, settings, storeError: readError ? 'offline' : undefined });
    }
    if (init?.method === 'POST') {
      const body = JSON.parse(String(init.body));
      requests.push({ path, body });
      if (path === BATCH) return write(body.settings);
      if (path === '/api/settings/reset' && body.setting === DIGEST) {
        saved[DIGEST] = INITIAL[DIGEST];
        return Response.json({ ok: true, setting: DIGEST, value: INITIAL[DIGEST], revision: 2, changed: true });
      }
      if (path === '/api/settings/set' && body.setting === CAP) {
        saved[CAP] = body.value;
        return Response.json({ ok: true, setting: CAP, value: body.value, changed: true, revision: 2 });
      }
      return Response.json({ ok: false, error: 'unexpected standalone timing write' }, { status: 400 });
    }
    return Response.json({ ok: true });
  }));
  window.history.replaceState(null, '', '/schedule');
  const mount = () => render(<ConsoleProvider><SchedulePage /><StickySaveBar /><ToastHost /><ConfirmModal /></ConsoleProvider>);
  const page = mount();
  await waitFor(() => expect(screen.getByLabelText(DIGEST)).toHaveValue(saved[DIGEST]));
  return { page, mount, requests, saved, write,
    failReads: () => { readError = true; }, enableReads: () => { readError = false; } };
}

function edit(values: Values) {
  for (const [key, value] of Object.entries(values)) {
    fireEvent.change(screen.getByLabelText(key), { target: { value: String(value) } });
  }
}

function save() {
  fireEvent.keyDown(window, { key: 's', ctrlKey: true });
}

afterEach(() => {
  vi.unstubAllGlobals();
  expect(hasActiveScheduleWrites()).toBe(false);
});

it.each<{ before: Values; changes: Values }>([
  { before: {}, changes: { [DIGEST]: '04:00', [BACKUP]: '03:00' } },
  { before: { [DIGEST]: '04:00', [BACKUP]: '04:00', [CHECK]: 0 },
    changes: { [DIGEST]: '02:30', [BACKUP]: '03:00', [CHECK]: 11 } },
])('submits only changed timing fields in one atomic batch', async ({ before, changes }) => {
  const { requests, saved } = await fixture(before);
  edit(changes);
  save();
  await waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0]).toEqual({ path: BATCH, body: { settings: changes, expectedTiming: { ...INITIAL, ...before } } });
  expect(saved).toMatchObject(changes);
  await waitFor(() => expect(screen.queryByRole('button', { name: '保存' })).toBeNull());
});

it('preserves rejected drafts and a successful unrelated write, then retries only the draft', async () => {
  const { requests, saved, write } = await fixture();
  write.mockResolvedValueOnce(Response.json({ ok: false, error: 'collision' }, { status: 409 }));
  edit({ [DIGEST]: '03:31', [CAP]: 30 });
  save();
  await screen.findByText(/collision/);
  expect(saved[CAP]).toBe(30);
  expect(saved[DIGEST]).toBe('03:00');
  expect(screen.getByLabelText(DIGEST)).toHaveValue('03:31');
  expect(screen.getByLabelText(CAP)).toHaveValue(30);
  edit({ [DIGEST]: '03:30' });
  save();
  await waitFor(() => expect(saved[DIGEST]).toBe('03:30'));
  expect(requests.map(r => r.path)).toEqual([BATCH, '/api/settings/set', BATCH]);
});

it('preserves later edits while a batch is pending and ignores repeated Save', async () => {
  const { write, saved, requests } = await fixture();
  let finish!: () => void;
  write.mockImplementationOnce(settings => new Promise<Response>(resolve => {
    finish = () => {
      Object.assign(saved, settings);
      resolve(Response.json(receipt(settings)));
    };
  }));
  edit({ [DIGEST]: '01:01' });
  save();
  await waitFor(() => expect(write).toHaveBeenCalledOnce());
  edit({ [DIGEST]: '01:02' });
  save();
  await act(async () => finish());
  expect(requests).toHaveLength(1);
  expect(screen.getByLabelText(DIGEST)).toHaveValue('01:02');
  expect(saved[DIGEST]).toBe('01:01');
});

it('reports a committed mutation separately from a failed refresh', async () => {
  const { failReads, write, requests } = await fixture();
  write.mockImplementationOnce(async settings => {
    failReads();
    return Response.json(receipt(settings));
  });
  edit({ [CHECK]: 15 });
  save();
  await screen.findByText(/已保存.*刷新失败/);
  expect(requests).toHaveLength(1);
});

it('reads back an interrupted response without replaying a write', async () => {
  const { saved, write, requests } = await fixture();
  write.mockImplementationOnce(async settings => {
    Object.assign(saved, settings);
    throw new Error('interrupted');
  });
  edit({ [DIGEST]: '02:17' });
  save();
  await screen.findByText(/结果未确认/);
  expect(requests).toHaveLength(1);
  expect(saved[DIGEST]).toBe('02:17');
  expect(screen.getByLabelText(DIGEST)).toHaveValue('02:17');
});

it('blocks a remounted editor during a pending save and refreshes the new page without replay', async () => {
  const { page, mount, requests, saved, write } = await fixture();
  let finish!: () => void;
  write.mockImplementationOnce(settings => new Promise<Response>(resolve => {
    finish = () => {
      Object.assign(saved, settings);
      resolve(Response.json(receipt(settings)));
    };
  }));
  edit({ [DIGEST]: '02:20' });
  save();
  await waitFor(() => expect(write).toHaveBeenCalledOnce());
  page.unmount();
  mount();
  await waitFor(() => expect(screen.getByLabelText(BACKUP)).toHaveValue('04:00'));
  edit({ [CHECK]: 12 });
  save();
  expect(requests).toHaveLength(1);
  await act(async () => finish());
  expect(screen.getByLabelText(DIGEST)).toHaveValue('02:20');
  expect(screen.getByLabelText(CHECK)).toHaveValue(12);
  save();
  await waitFor(() => expect(saved[CHECK]).toBe(12));
  expect(requests).toHaveLength(2);
});

it('holds all three original times until a trusted refresh and explicit conflict review', async () => {
  const { requests, saved, write } = await fixture();
  edit({ [DIGEST]: '02:13' });
  saved[BACKUP] = '06:00';
  write.mockResolvedValueOnce(conflict());
  save();
  const review = await screen.findByText(/日程时间冲突。原值/);
  expect(review.closest('[role="alert"]')).toBeTruthy();
  expect(review).toHaveTextContent('04:00');
  expect(review).toHaveTextContent('06:00');
  expect(review).toHaveTextContent('02:13');
  expect(requests[0].body).toEqual({ settings: { [DIGEST]: '02:13' }, expectedTiming: INITIAL });
  expect(screen.getByLabelText(DIGEST)).toHaveValue('02:13');
  save();
  const confirm = await screen.findByRole('button', { name: '确认并保存' });
  expect(requests).toHaveLength(1);
  fireEvent.click(confirm);
  await waitFor(() => expect(saved[DIGEST]).toBe('02:13'));
  expect(requests[1].body).toEqual({
    settings: { [DIGEST]: '02:13' }, expectedTiming: { ...INITIAL, [BACKUP]: '06:00' },
  });
});

it('does not approve a proposal edited after confirmation opened', async () => {
  const { requests, saved, write } = await fixture();
  edit({ [DIGEST]: '02:13' });
  saved[CHECK] = 8;
  write.mockResolvedValueOnce(conflict());
  save();
  await screen.findByText(/日程时间冲突。原值/);
  save();
  const confirm = await screen.findByRole('button', { name: '确认并保存' });
  edit({ [CHECK]: 12 });
  fireEvent.click(confirm);
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  expect(requests).toHaveLength(1);
  expect(screen.getByLabelText(CHECK)).toHaveValue(12);
});

it('blocks stale review after an unreadable refresh, preserving the original draft', async () => {
  const { requests, saved, write, failReads, enableReads } = await fixture();
  edit({ [BACKUP]: '08:00' });
  saved[CHECK] = 8;
  write.mockImplementationOnce(async () => {
    failReads();
    return conflict();
  });
  save();
  await screen.findByText(/刷新失败/);
  save();
  await waitFor(() => expect(hasActiveScheduleWrites()).toBe(false));
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(requests).toHaveLength(1);
  enableReads();
  fireEvent.click(screen.getByRole('button', { name: '刷新' }));
  await waitFor(() => expect(screen.getByText(/日程时间冲突。原值/)).toHaveTextContent('08:00'));
  expect(screen.getByLabelText(BACKUP)).toHaveValue('08:00');
  save();
  await screen.findByRole('button', { name: '确认并保存' });
  expect(requests).toHaveLength(1);
});

it('ignores an old session response and never posts the remainder into a new session', async () => {
  const { requests, write } = await fixture();
  write.mockImplementationOnce(async () => {
    markSessionChanged();
    return conflict();
  });
  edit({ [DIGEST]: '01:14', [CAP]: 42 });
  save();
  await waitFor(() => expect(hasActiveScheduleWrites()).toBe(false));
  expect(requests.map(r => r.path)).toEqual([BATCH]);
  expect(screen.queryByText(/changed/)).toBeNull();
});

it('restores only the selected default against the three confirmed values', async () => {
  const { requests } = await fixture({ [DIGEST]: '02:10' });
  edit({ [DIGEST]: '02:17', [BACKUP]: '07:11' });
  fireEvent.click(screen.getAllByRole('button', { name: '恢复默认' })[0]);
  fireEvent.click(await screen.findByRole('button', { name: '确认恢复' }));
  await screen.findByText(/已恢复默认/);
  expect(requests).toEqual([{
    path: '/api/settings/reset',
    body: { setting: DIGEST, expectedTiming: { ...INITIAL, [DIGEST]: '02:10' } },
  }]);
  expect(screen.getByLabelText(DIGEST)).toHaveValue(INITIAL[DIGEST]);
  expect(screen.getByLabelText(BACKUP)).toHaveValue('07:11');
});

it('invalidates a pending restore proposal when its field is edited', async () => {
  const { requests } = await fixture();
  fireEvent.click(screen.getAllByRole('button', { name: '恢复默认' })[0]);
  edit({ [DIGEST]: '02:17' });
  fireEvent.click(await screen.findByRole('button', { name: '确认恢复' }));
  await screen.findByText(/草稿或日程已变化/);
  expect(requests).toHaveLength(0);
  expect(screen.getByLabelText(DIGEST)).toHaveValue('02:17');
});
