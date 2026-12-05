import React from 'react';
import { render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../../stores/consoleStore';
import { SettingsHistoryTab } from './SettingsHistoryTab';

describe('SettingsHistoryTab stored-none formatting', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/settings?tab=history');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('displays stored-none entries distinctly from absent-row null entries', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
        } else if (url.startsWith('/api/settings/history')) {
          payload = {
            ok: true,
            next: null,
            entries: [
              {
                entry: 2,
                atMs: 1_700_000_002_000,
                actor: 'administrator',
                source: 'reset',
                scope: 'group:10001',
                setting: 'conversation.route',
                old: 'primary',
                oldStoredNone: false,
                new: null,
                newStoredNone: true,
              },
              {
                entry: 1,
                atMs: 1_700_000_001_000,
                actor: 'administrator',
                source: 'console',
                scope: 'group:10001',
                setting: 'conversation.route',
                old: null,
                oldStoredNone: false,
                new: 'primary',
                newStoredNone: false,
              },
            ],
          };
        } else if (url === '/api/socialV2/states') {
          payload = { ok: true, conversations: [] };
        } else if (url === '/api/pending') {
          payload = { ok: true, pending: [] };
        } else if (url === '/api/qq/login') {
          payload = { ok: true, state: 'ready' };
        }
        return new Response(JSON.stringify(payload), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    render(
      <ConsoleProvider>
        <SettingsHistoryTab />
      </ConsoleProvider>,
    );

    expect(await screen.findByText('null（已设为空）')).toBeInTheDocument();
    expect(screen.getByText('null（无存储值）')).toBeInTheDocument();
  });
});
