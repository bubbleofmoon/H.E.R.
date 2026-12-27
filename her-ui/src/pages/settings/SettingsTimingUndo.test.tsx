import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { SettingsHistoryEntry, SettingsHistoryResponse } from '../../api/config';
import { ConfirmModal, ToastHost } from '../../components/Primitives';
import { ConsoleProvider } from '../../stores/consoleStore';
import { SettingsHistoryTab } from './SettingsHistoryTab';

const DIGEST = 'memory.digest.time';
const BACKUP = 'backup.time';
const CHECK = 'memory.digest.checkMinute';
const NOW = 1000;

const row = (entry: number, source: string, old: unknown, next: unknown): SettingsHistoryEntry => ({
  entry, atMs: NOW + entry, actor: 'admin', source, scope: 'global', setting: DIGEST, old, new: next,
});
const latest = row(2, 'settings', null, '06:10');
const earlier = row(1, 'settings', '03:00', '05:00');
const undone = row(3, 'undo', '06:10', null);
const initial = { [DIGEST]: '06:10', [BACKUP]: '04:00', [CHECK]: 21 };

function arrange(mode: 'ok' | '409' | 'lost' | 'first-miss' | 'both-miss' = 'ok') {
  let entries: SettingsHistoryEntry[] = [latest, earlier];
  const posts: Record<string, unknown>[] = [];
  let historyReads = 0;
  let timingReads = 0;
  vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const raw = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
    const path = new URL(raw, 'http://test.local').pathname;
    const method = (init?.method ?? 'GET').toUpperCase();
    if (method === 'POST' && path.startsWith('/api/settings/undo')) {
      const body = JSON.parse(String(init?.body)) as Record<string, unknown>;
      posts.push(body);
      if (mode === '409') {
        return Response.json({ ok: false, code: 'scheduleTimingConflict', error: 'stale' }, { status: 409 });
      }
      entries = [undone, ...entries];
      if (mode === 'lost') throw new TypeError('Failed to fetch');
      return Response.json({ ok: true, entry: 2, setting: DIGEST, stored: null });
    }
    if (path.startsWith('/api/settings/history')) {
      historyReads += 1;
      const body: SettingsHistoryResponse = { ok: true, entries, next: null };
      return Response.json(body);
    }
    if (path === '/api/auth/status') return Response.json({ ok: true, authenticated: true, passwordSet: true });
    if (path === '/api/settings') {
      if (posts.length) {
        timingReads += 1;
        if ((timingReads === 1 && mode === 'first-miss') || mode === 'both-miss') {
          return Response.json({ ok: false }, { status: 503 });
        }
      }
      const values = { ...initial, [DIGEST]: entries[0] === undone ? '03:00' : initial[DIGEST] };
      const settings = Object.entries(values).map(([key, value]) => ({
        key, value, scope: 'global', default: key === DIGEST ? '03:00' : value,
        kind: { type: key === CHECK ? 'integer' : 'daily time' },
      }));
      return Response.json({ ok: true, settings });
    }
    return Response.json({ ok: true });
  }));
  return { posts, historyReads: () => historyReads, timingReads: () => timingReads };
}

function view() {
  window.history.replaceState(null, '', '/settings');
  render(
    <ConsoleProvider>
      <SettingsHistoryTab />
      <ToastHost />
      <ConfirmModal />
    </ConsoleProvider>,
  );
}

afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

it('undoes the latest timing entry once, then reloads history', async () => {
  const { posts, historyReads } = arrange();
  view();
  const buttons = await screen.findAllByRole('button', { name: '撤销' });
  expect(buttons).toHaveLength(2);
  expect(buttons[0]).toBeEnabled();
  expect(buttons[1]).toBeDisabled();
  fireEvent.click(buttons[0]);
  expect(posts).toHaveLength(0);
  fireEvent.click(await screen.findByRole('button', { name: '确认撤销' }));
  await waitFor(() => expect(posts).toHaveLength(1));
  expect(posts[0]).toEqual({ entry: 2, confirm: false, expectedTiming: initial });
  await waitFor(() => expect(historyReads()).toBeGreaterThan(1));
  await waitFor(() => expect(screen.getAllByRole('button', { name: '撤销' })).toHaveLength(3));
});

it.each(['first-miss', 'both-miss'] as const)('requires a checked settings read after Undo (%s)', async mode => {
  const { posts, historyReads, timingReads } = arrange(mode);
  view();
  fireEvent.click((await screen.findAllByRole('button', { name: '撤销' }))[0]);
  fireEvent.click(await screen.findByRole('button', { name: '确认撤销' }));
  const toast = await screen.findByText(/已撤销 memory\.digest\.time/);
  const recovered = mode === 'first-miss';
  expect(toast).toHaveTextContent(recovered ? /^已撤销 memory\.digest\.time$/ : /刷新失败/);
  expect(toast.closest('[role="status"]')?.querySelector(recovered ? '.text-success-fg' : '.text-warn-fg')).toBeTruthy();
  expect(posts).toEqual([{ entry: 2, confirm: false, expectedTiming: initial }]);
  expect(historyReads()).toBeGreaterThan(1);
  expect(timingReads()).toBe(2);
});

it('explains a 409 undo conflict and offers the schedule action', async () => {
  const { posts } = arrange('409');
  view();
  fireEvent.click((await screen.findAllByRole('button', { name: '撤销' }))[0]);
  fireEvent.click(await screen.findByRole('button', { name: '确认撤销' }));
  const go = await screen.findByRole('button', { name: '前往日程' });
  expect(screen.getByText(/日程时间已在别处更改/)).toBeInTheDocument();
  fireEvent.click(go);
  await waitFor(() => expect(window.location.pathname).toBe('/schedule'));
  expect(posts).toHaveLength(1);
});

it('does not resend undo when the response is lost and warns from fresh history', async () => {
  const { posts, historyReads } = arrange('lost');
  view();
  fireEvent.click((await screen.findAllByRole('button', { name: '撤销' }))[0]);
  fireEvent.click(await screen.findByRole('button', { name: '确认撤销' }));
  expect(await screen.findByText(/结果未确认/)).toBeInTheDocument();
  await waitFor(() => expect(historyReads()).toBeGreaterThan(1));
  await waitFor(() => expect(screen.getAllByRole('button', { name: '撤销' })).toHaveLength(3));
  expect(posts).toHaveLength(1);
});
