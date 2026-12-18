import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { StickySaveBar, ToastHost } from '../../components/Primitives';
import { ConsoleProvider } from '../../stores/consoleStore';
import { SettingsRegistryTab } from './SettingsRegistryTab';

afterEach(() => { vi.unstubAllGlobals(); });

it('keeps a registry draft when its checked edit revision becomes stale', async () => {
  const key = 'webSearch.mode';
  const revision = 'a'.repeat(64);
  const writes: Record<string, unknown>[] = [];
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    const path = String(input);
    if (path === '/api/auth/status') {
      return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
    }
    if (path === '/api/settings') {
      return Response.json({ ok: true, settings: [{
        key, editRevision: revision, value: 'route', default: 'route', group: 'model and cost',
        label: 'Search mode', hint: '', applies: 'live', kind: { type: 'choice', options: ['route', 'managed', 'off'] },
      }] });
    }
    if (init?.method === 'POST') {
      writes.push(JSON.parse(String(init.body)));
      return Response.json({ ok: false, code: 'settingsRevisionConflict', error: 'changed elsewhere' }, { status: 409 });
    }
    return Response.json({ ok: true });
  }));
  render(<ConsoleProvider><SettingsRegistryTab /><StickySaveBar /><ToastHost /></ConsoleProvider>);
  const mode = await screen.findByRole('combobox', { name: '互动检索权限' });
  fireEvent.change(mode, { target: { value: 'off' } });
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '保存' })); });
  expect(writes).toEqual([{ setting: key, value: 'off', expectedRevision: revision }]);
  expect(mode).toHaveValue('off');
  expect(screen.getByText(/草稿已保留/)).toBeInTheDocument();
});
