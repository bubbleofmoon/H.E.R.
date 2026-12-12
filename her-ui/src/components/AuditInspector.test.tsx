import React from 'react';
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../stores/consoleStore';
import { AuditInspector } from './AuditInspector';
import { ConfirmModal } from './Primitives';

afterEach(() => vi.unstubAllGlobals());

it('undoes a settings-only audit entry only after explicit security confirmation', async () => {
  const user = userEvent.setup();
  const entry = {
    id: 'policy',
    version: 2,
    ts: Date.UTC(2025, 0, 1),
    method: 'POST',
    path: '/api/security',
    status: 200,
    files: [],
    settingsChanges: [{ key: 'security.interceptNotify', priorRevision: 4, revision: 9 }],
  };
  const requests: unknown[] = [];
  vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
    if (input === '/api/auth/status') {
      return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
    }
    if (String(input).startsWith('/api/audit/recent')) {
      return Response.json({ ok: true, entries: [entry] });
    }
    if (input === '/api/audit/undo') {
      const body = JSON.parse(String(init?.body));
      requests.push(body);
      if (!body.confirm) {
        return Response.json({ ok: false, error: 'security change requires confirm' }, { status: 409 });
      }
      return Response.json({ ok: true, id: entry.id, restored: [] });
    }
    return Response.json({ ok: true });
  });

  render(
    <ConsoleProvider>
      <AuditInspector auditId={entry.id} />
      <ConfirmModal />
    </ConsoleProvider>,
  );

  const undo = await screen.findByRole('button', { name: '撤销该变更' });
  expect(undo).toBeEnabled();
  expect(screen.getByText('security.interceptNotify')).toBeInTheDocument();
  expect(screen.getByText('4 → 9')).toBeInTheDocument();
  await user.click(undo);
  expect(requests).toEqual([]);
  await user.click(screen.getByRole('button', { name: '确认撤销' }));
  const confirm = await screen.findByRole('button', { name: '强制确认撤销' });
  expect(requests).toEqual([{ id: 'policy' }]);
  await user.click(confirm);
  expect(await screen.findByText('撤销已执行')).toBeInTheDocument();
  expect(requests).toEqual([{ id: 'policy' }, { id: 'policy', confirm: true }]);
});
