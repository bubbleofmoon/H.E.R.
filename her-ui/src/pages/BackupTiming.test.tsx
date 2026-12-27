import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { markSessionChanged } from '../api/client';
import { ConfirmModal, StickySaveBar, ToastHost } from '../components/Primitives';
import { ConsoleProvider } from '../stores/consoleStore';
import { SystemPage } from './SystemPage';
import {
  beginScheduleWrite,
  finishScheduleWrite,
  getSharedScheduleState,
  hasActiveScheduleWrites,
} from '../api/system';

const DIGEST = 'memory.digest.time';
const BACKUP = 'backup.time';
const CHECK = 'memory.digest.checkMinute';

const INITIAL = { [DIGEST]: '03:00', [BACKUP]: '04:00', [CHECK]: 21 };
const policyPath = '/api/backups/settings';
type Values = Record<string, string | number>;
type Body = { time?: string | null; keepDays?: number; expectedTiming?: Values };

const timeInput = () => screen.getByLabelText<HTMLInputElement>(/每日时间/);
const keepInput = () => screen.getByLabelText<HTMLInputElement>(/保留天数/);
const saveButton = () => screen.getByRole('button', { name: /保存备份设置/ });

async function mount(timing: Values = { ...INITIAL }, time = INITIAL[BACKUP], keepDays = 7) {
  const backup = { dir: null, keepDays, time, includeState: false, resolvedDir: 'test' };
  const posts: Body[] = [];
  const gets: string[] = [];
  const write = vi.fn(async (body: Body) => {
    if (body.keepDays !== undefined) backup.keepDays = body.keepDays;
    if (body.time !== undefined) timing[BACKUP] = backup.time = body.time ?? INITIAL[BACKUP];
    return Response.json({ ok: true, settings: backup });
  });
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    const path = String(input);
    if (path === policyPath && init?.method === 'POST') {
      const body = JSON.parse(String(init.body));
      posts.push(body);
      return write(body);
    }
    gets.push(path);
    if (path === '/api/auth/status') return Response.json({ ok: true, authenticated: true, passwordSet: true });
    if (path === '/api/settings') return Response.json({
      ok: true,
      settings: Object.entries(timing).map(([key, value]) => ({
        key, value, scope: 'global', default: key === BACKUP ? INITIAL[BACKUP] : value,
      })),
    });
    if (path === policyPath) return Response.json({ ok: true, settings: backup });
    return Response.json({ ok: true, backups: [], items: [], files: [], jobs: [] });
  }));

  window.history.replaceState(null, '', '/system');
  render(<ConsoleProvider><SystemPage /><StickySaveBar /><ConfirmModal /><ToastHost /></ConsoleProvider>);
  fireEvent.click(await screen.findByText('备份与还原'));
  await waitFor(() => expect(keepInput()).toBeEnabled());
  expect(timeInput()).toHaveValue(time);
  return { posts, write, backup, timing, gets };
}

async function clickSave() {
  await waitFor(() => expect(saveButton()).toBeEnabled());
  fireEvent.click(saveButton());
}

function editTime() {
  expect(timeInput()).toBeEnabled();
  fireEvent.change(timeInput(), { target: { value: '05:00' } });
}

afterEach(() => { vi.unstubAllGlobals(); });

it.each([
  { [DIGEST]: '03:00', [BACKUP]: '04:00' },
  { ...INITIAL, [DIGEST]: 'not-a-time' },
  { ...INITIAL, [BACKUP]: '05:01' },
])('permits only policy edits with an unreliable baseline %o', async timing => {
  const { posts } = await mount({ ...timing });
  expect(timeInput()).toBeDisabled();
  fireEvent.change(keepInput(), { target: { value: '8' } });
  await clickSave();
  await screen.findByText(/已保存备份策略设置/);
  expect(posts).toEqual([{ keepDays: 8 }]);
});

it('reads back committed time after a 503 and retries only policy manually', async () => {
  const { posts, write, backup, timing } = await mount();
  write.mockImplementationOnce(async () => {
    timing[BACKUP] = backup.time = '05:00';
    return Response.json({ ok: false, error: 'io', committed: { [BACKUP]: '05:00' } }, { status: 503 });
  });
  fireEvent.change(keepInput(), { target: { value: '8' } });
  editTime();
  await clickSave();
  await screen.findByText(/备份时间已保存/);
  expect(posts).toEqual([{ keepDays: 8, time: '05:00', expectedTiming: INITIAL }]);
  expect(timeInput()).toHaveValue('05:00');
  expect(keepInput()).toHaveValue(8);
  await clickSave();
  await screen.findByText(/已保存备份策略设置/);
  expect(posts.slice(1)).toEqual([{ keepDays: 8 }]);
});

it('refreshes timing after a 409 and requires confirmation before retrying', async () => {
  const { posts, write, timing } = await mount();
  write.mockImplementationOnce(async () => {
    timing[DIGEST] = '02:30';
    return Response.json({ ok: false, error: 'stale', code: 'scheduleTimingConflict' }, { status: 409 });
  });
  editTime();
  await clickSave();
  await screen.findByText(/日程时间已在别处更改/);
  await clickSave();
  const confirm = await screen.findByRole('button', { name: '确认并保存' });
  expect(posts).toEqual([{ time: '05:00', expectedTiming: INITIAL }]);
  fireEvent.click(confirm);
  await screen.findByText(/已保存备份策略设置/);
  expect(posts[1]).toEqual({ time: '05:00', expectedTiming: { ...INITIAL, [DIGEST]: '02:30' } });
});

it('reads back a lost response without replaying and disables save when verified', async () => {
  const { posts, write, backup, timing, gets } = await mount();
  write.mockImplementationOnce(async () => {
    timing[BACKUP] = backup.time = '05:00';
    throw new TypeError('connection lost');
  });
  gets.length = 0;
  editTime();
  await clickSave();
  await screen.findByText(/结果未确认/);
  await waitFor(() => expect(gets).toEqual(expect.arrayContaining([policyPath, '/api/settings'])));
  expect(timeInput()).toHaveValue('05:00');
  expect(saveButton()).toBeDisabled();
  expect(posts).toEqual([{ time: '05:00', expectedTiming: INITIAL }]);
});

it('clears a stale shared timing read after the final backup refresh', async () => {
  const { timing } = await mount();
  const baseFetch = vi.mocked(fetch).getMockImplementation();
  expect(baseFetch).toBeDefined();
  let failSettings = true;
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    if (String(input) === '/api/settings' && failSettings) {
      failSettings = false;
      throw new TypeError('settings unavailable');
    }
    return baseFetch!(input, init);
  }));

  editTime();
  await clickSave();
  await screen.findByText(/已保存备份策略设置/);

  expect(failSettings).toBe(false);
  expect(timing[BACKUP]).toBe('05:00');
  expect(getSharedScheduleState().stale).toBe(false);
});

it('keeps later typing across a partial commit, including an edit made while saving', async () => {
  const { posts, write, backup, timing } = await mount();
  let reply!: () => void;
  const pending = new Promise<void>(resolve => { reply = resolve; });
  write.mockImplementationOnce(async () => {
    await pending;
    timing[BACKUP] = backup.time = '05:00';
    return Response.json({ ok: false, error: 'io', committed: { [BACKUP]: '05:00' } }, { status: 503 });
  });
  editTime();
  fireEvent.change(keepInput(), { target: { value: '8' } });
  await clickSave();
  await waitFor(() => expect(posts).toHaveLength(1));
  expect(hasActiveScheduleWrites()).toBe(true);
  fireEvent.change(timeInput(), { target: { value: '05:17' } });
  fireEvent.change(keepInput(), { target: { value: '9' } });
  reply();
  await screen.findByText(/备份时间已保存/);
  expect(hasActiveScheduleWrites()).toBe(false);
  expect(timeInput()).toHaveValue('05:17');
  expect(keepInput()).toHaveValue(9);
  expect(posts).toHaveLength(1);
});

it.each(['saved', 'partial', 'cleared', 'discarded', 'recreated', 'external'])(
  'uses only the confirmed baseline for a continuing backup draft (%s)',
  async scenario => {
    const { posts, write, backup, timing } = await mount();
    let release!: () => void;
    const pending = new Promise<void>(resolve => { release = resolve; });
    write.mockImplementationOnce(async () => {
      await pending;
      timing[BACKUP] = backup.time = '05:00';
      if (scenario === 'external') timing[CHECK] = 20;
      if (scenario === 'partial') {
        return Response.json({ ok: false, committed: { [BACKUP]: '05:00' } }, { status: 503 });
      }
      return Response.json({ ok: true, settings: backup });
    });
    editTime();
    await clickSave();
    await waitFor(() => expect(posts).toEqual([{ time: '05:00', expectedTiming: INITIAL }]));
    const later = scenario === 'cleared' ? '' : '05:17';
    act(() => {
      if (scenario === 'discarded' || scenario === 'recreated') {
        fireEvent.click(screen.getByRole('button', { name: '放弃' }));
      }
      if (scenario !== 'discarded') fireEvent.change(timeInput(), { target: { value: later } });
    });
    release();
    await screen.findByText(scenario === 'partial' ? /备份时间已保存/ : /已保存备份策略设置/);
    expect(posts).toHaveLength(1);
    if (scenario === 'discarded') {
      expect(timeInput()).toHaveValue('05:00');
      expect(saveButton()).toBeDisabled();
      return;
    }
    expect(timeInput()).toHaveValue(later);
    const expectedTiming = { ...timing };
    await clickSave();
    if (scenario === 'recreated' || scenario === 'external') {
      const confirm = await screen.findByRole('button', { name: '确认并保存' });
      expect(posts).toHaveLength(1);
      expect(screen.getByText(/原值为/)).toHaveTextContent(
        scenario === 'external' ? /原值为摘要 03:00、备份 05:00/ : /原值为摘要 03:00、备份 04:00/,
      );
      fireEvent.click(confirm);
    }
    await waitFor(() => expect(posts.slice(1)).toEqual([{ time: later || null, expectedTiming }]));
  },
);

it('does not compete with a Schedule write', async () => {
  const { posts } = await mount();
  editTime();
  beginScheduleWrite();
  try {
    await clickSave();
    expect(await screen.findByText(/正在保存/)).toBeInTheDocument();
    expect(posts).toHaveLength(0);
  } finally {
    finishScheduleWrite();
  }
  await clickSave();
  await screen.findByText(/已保存备份策略设置/);
  expect(posts).toEqual([{ time: '05:00', expectedTiming: INITIAL }]);
});

it('verifies a cleared time after a lost reply and retries only outstanding policy', async () => {
  const initial = { ...INITIAL, [BACKUP]: '05:00' };
  const { posts, write, backup, timing } = await mount({ ...initial }, initial[BACKUP]);
  write.mockImplementationOnce(async () => {
    timing[BACKUP] = backup.time = INITIAL[BACKUP];
    throw new TypeError('lost');
  });
  fireEvent.change(timeInput(), { target: { value: '' } });
  fireEvent.change(keepInput(), { target: { value: '8' } });
  await clickSave();
  await screen.findByText(/结果未确认/);
  expect(posts).toEqual([{ time: null, keepDays: 8, expectedTiming: initial }]);
  await waitFor(() => expect(timeInput()).toHaveValue(INITIAL[BACKUP]));
  await clickSave();
  await screen.findByText(/已保存备份策略设置/);
  expect(posts[1]).toEqual({ keepDays: 8 });
});

it('keeps policy work when a 200 receipt omits a submitted field', async () => {
  const { posts, write, backup, timing } = await mount();
  write.mockImplementationOnce(async () => {
    timing[BACKUP] = backup.time = '05:00';
    return Response.json({ ok: true, settings: { time: '05:00' } });
  });
  editTime();
  fireEvent.change(keepInput(), { target: { value: '8' } });
  await clickSave();
  await screen.findByText(/结果未确认/);
  expect(keepInput()).toHaveValue(8);
  await clickSave();
  await screen.findByText(/已保存备份策略设置/);
  expect(posts[1]).toEqual({ keepDays: 8 });
});

it('requires an explicit choice to drop an unverifiable time while preserving policy', async () => {
  const { posts, write, timing } = await mount();
  write.mockImplementationOnce(async () => {
    delete timing[DIGEST];
    return Response.json({ ok: false, code: 'scheduleTimingConflict', error: 'changed' }, { status: 409 });
  });
  editTime();
  fireEvent.change(keepInput(), { target: { value: '8' } });
  await clickSave();
  await screen.findByText(/日程时间已在别处更改/);
  expect(posts).toHaveLength(1);
  expect(timeInput()).toBeDisabled();
  fireEvent.click(screen.getByRole('button', { name: '放弃时间修改' }));
  await clickSave();
  await screen.findByText(/已保存备份策略设置/);
  expect(posts.slice(1)).toEqual([{ keepDays: 8 }]);
});

it('keeps a timing refresh warning out of a newer session', async () => {
  const { posts, timing } = await mount();
  editTime();
  const baseFetch = vi.mocked(fetch).getMockImplementation();
  expect(baseFetch).toBeDefined();

  let incomplete = true;
  let holdSettings = false;
  let releaseSettings!: () => void;
  let settingsStarted!: () => void;
  const settingsGate = new Promise<void>(resolve => { releaseSettings = resolve; });
  const started = new Promise<void>(resolve => { settingsStarted = resolve; });
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    if (String(input) === '/api/settings') {
      if (holdSettings) {
        settingsStarted();
        await settingsGate;
      }
      if (incomplete) {
        return Response.json({
          ok: true,
          settings: Object.entries(timing)
            .filter(([key]) => key !== DIGEST)
            .map(([key, value]) => ({ key, value, scope: 'global', default: value })),
        });
      }
    }
    return baseFetch!(input, init);
  }));

  const refreshButton = () => screen.getByRole('button', { name: '刷新' });
  fireEvent.click(refreshButton());
  await waitFor(() => expect(timeInput()).toBeDisabled());

  incomplete = false;
  holdSettings = true;
  await clickSave();
  await started;
  await waitFor(() => expect(refreshButton()).toBeDisabled());
  markSessionChanged();
  releaseSettings();
  await waitFor(() => expect(refreshButton()).toBeEnabled());

  expect(posts).toEqual([]);
  expect(screen.queryByText('请核对刷新后的日程时间再保存')).toBeNull();
});

it('guards unsaved backup policy on a tab switch', async () => {
  await mount();
  fireEvent.change(keepInput(), { target: { value: '8' } });
  fireEvent.click(screen.getByText('更新与依赖'));
  await screen.findByRole('button', { name: '放弃并切换' });
  expect(keepInput()).toHaveValue(8);
});

it('refuses unsafe retention numbers before sending any changes', async () => {
  const { posts } = await mount();
  editTime();
  fireEvent.change(keepInput(), { target: { value: String(Number.MAX_SAFE_INTEGER + 1) } });
  await clickSave();
  await screen.findByText(/保留天数需/);
  expect(posts).toEqual([]);
});

it('allows correction of an existing retention value outside the exact range', async () => {
  const { posts } = await mount(undefined, undefined, Number.MAX_SAFE_INTEGER + 1);
  expect(keepInput()).toHaveValue(null);
  expect(screen.getByText(/超出可精确显示的范围/)).toBeInTheDocument();
  fireEvent.change(keepInput(), { target: { value: '8' } });
  await clickSave();
  await screen.findByText(/已保存备份策略设置/);
  expect(posts).toEqual([{ keepDays: 8 }]);
  expect(keepInput()).toHaveValue(8);
});

it('compares the parsed retention value after a lost response', async () => {
  const { write, backup, posts } = await mount();
  write.mockImplementationOnce(async () => {
    backup.keepDays = 8;
    throw new Error('lost');
  });
  fireEvent.change(keepInput(), { target: { value: '008' } });
  await clickSave();
  await screen.findByText(/结果未确认/);
  await waitFor(() => expect(saveButton()).toBeDisabled());
  editTime();
  await clickSave();
  await screen.findByText(/已保存备份策略设置/);
  expect(posts).toEqual([{ keepDays: 8 }, { time: '05:00', expectedTiming: INITIAL }]);
});
