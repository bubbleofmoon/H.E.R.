import React from 'react';
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../stores/consoleStore';
import { WorkbenchLayout } from './WorkbenchLayout';

function stubConsoleFetch() {
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>(async (input) => {
      const url = typeof input === 'string' ? input : input.toString();
      let body: unknown = { ok: true };
      if (url.startsWith('/api/auth/status')) {
        body = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
      } else if (url.startsWith('/api/status')) {
        body = { ok: true, mode: 'reserved2', socialV2Paused: false };
      } else if (url.startsWith('/api/pending')) {
        body = { ok: true, pending: [] };
      } else if (url.startsWith('/api/settings')) {
        body = { ok: true, settings: [] };
      } else if (url.startsWith('/api/socialV2/states')) {
        body = { ok: true, conversations: [] };
      } else if (url.startsWith('/api/qq/login-state')) {
        body = { ok: true, state: 'ready' };
      } else if (url.startsWith('/api/releases')) {
        body = { ok: true, available: null };
      }
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    }),
  );
}

describe('WorkbenchLayout sidebar aria-current', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    window.history.replaceState(null, '', '/');
  });

  it('sets aria-current="page" on the active nav link and updates across navigation including legacy', async () => {
    stubConsoleFetch();
    const user = userEvent.setup();

    render(
      <ConsoleProvider>
        <WorkbenchLayout>
          <div>内容区</div>
        </WorkbenchLayout>
      </ConsoleProvider>,
    );

    const overviewBtn = screen.getByRole('button', { name: '总览' });
    const conversationsBtn = screen.getByRole('button', { name: '会话' });

    expect(overviewBtn).toHaveAttribute('aria-current', 'page');
    expect(conversationsBtn).not.toHaveAttribute('aria-current');

    await user.click(conversationsBtn);
    expect(conversationsBtn).toHaveAttribute('aria-current', 'page');
    expect(overviewBtn).not.toHaveAttribute('aria-current');

    await user.click(screen.getByRole('button', { name: /旧版/ }));
    const legacyBtn = screen.getByRole('button', { name: /旧版工具隔离区/ });
    expect(legacyBtn).not.toHaveAttribute('aria-current');

    await user.click(legacyBtn);
    expect(legacyBtn).toHaveAttribute('aria-current', 'page');
    expect(conversationsBtn).not.toHaveAttribute('aria-current');
  });
});
