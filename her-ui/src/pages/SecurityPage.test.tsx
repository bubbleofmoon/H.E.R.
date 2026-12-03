import React from 'react';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { StickySaveBar } from '../components/Primitives';
import { ConsoleProvider } from '../stores/consoleStore';
import { SecurityPage } from './SecurityPage';

describe('SecurityPage WhitelistCard inline validation', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/security');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('validates ownerQQ and allow/deny lists inline and blocks StickySaveBar and Ctrl+S while invalid', async () => {
    const savedCalls: Array<{ setting: string; value: unknown }> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/whitelist') {
          payload = {
            ok: true,
            allow: { private: ['10001'], groups: [] },
            deny: { private: [], groups: [] },
            ownerQQ: '10001',
          };
        } else if (url === '/api/security') {
          payload = {
            ok: true,
            security: {
              interceptNotify: true,
              outboundGuard: true,
              requirePasswordLocally: true,
            },
            stateDir: { path: '/tmp/state', hardened: true },
          };
        } else if (url === '/api/auth/sessions') {
          payload = { ok: true, sessions: [] };
        } else if (url === '/api/memory/acl') {
          payload = { ok: true, acl: [] };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
        } else if (url === '/api/settings/set') {
          savedCalls.push(JSON.parse(String(init?.body ?? '{}')) as { setting: string; value: unknown });
          payload = { ok: true };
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

    await act(async () => {
      render(
        <ConsoleProvider>
          <SecurityPage />
          <StickySaveBar />
        </ConsoleProvider>,
      );
    });

    const ownerInput = await screen.findByLabelText(/主人 QQ 号/);
    await act(async () => {
      fireEvent.change(ownerInput, { target: { value: '0123' } });
    });

    expect(ownerInput).toHaveAttribute('aria-invalid', 'true');
    const ownerAlert = screen.getByRole('alert');
    expect(ownerInput.getAttribute('aria-describedby')).toBe(ownerAlert.id);
    expect(screen.getByRole('button', { name: '保存白名单' })).toBeDisabled();
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();

    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });
    expect(savedCalls).toEqual([]);

    // Fix ownerQQ, then break allowGroups
    await act(async () => {
      fireEvent.change(ownerInput, { target: { value: '10002' } });
    });
    expect(ownerInput).not.toHaveAttribute('aria-invalid');
    expect(screen.getByRole('button', { name: '保存白名单' })).toBeEnabled();

    const allowGroups = screen.getByLabelText(/允许群聊列表/);
    await act(async () => {
      fireEvent.change(allowGroups, { target: { value: 'bad-group' } });
    });
    expect(allowGroups).toHaveAttribute('aria-invalid', 'true');
    expect(screen.getByRole('alert')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '保存白名单' })).toBeDisabled();
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();

    // Clearing allowGroups to empty list is valid
    await act(async () => {
      fireEvent.change(allowGroups, { target: { value: '' } });
    });
    expect(allowGroups).not.toHaveAttribute('aria-invalid');
    expect(screen.queryByRole('alert')).toBeNull();
    expect(screen.getByRole('button', { name: '保存白名单' })).toBeEnabled();
    expect(screen.getByRole('button', { name: '保存' })).toBeEnabled();
  });

  it('renders static setup and whitelist warnings with role="note" without colliding with active role="alert"', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: false, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/whitelist') {
          payload = {
            ok: true,
            allow: { private: ['10001', 'bad-entry'], groups: [] },
            deny: { private: [], groups: [] },
            ownerQQ: '10001',
          };
        } else if (url === '/api/security') {
          payload = {
            ok: true,
            security: {
              interceptNotify: true,
              outboundGuard: true,
              requirePasswordLocally: true,
            },
            stateDir: { path: '/tmp/state', hardened: true },
          };
        } else if (url === '/api/auth/sessions') {
          payload = { ok: true, sessions: [] };
        } else if (url === '/api/memory/acl') {
          payload = { ok: true, acl: [] };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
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

    await act(async () => {
      render(
        <ConsoleProvider>
          <SecurityPage />
        </ConsoleProvider>,
      );
    });

    const notes = await screen.findAllByRole('note');
    expect(notes.some((n) => n.textContent?.includes('当前尚未设定管理员密码'))).toBe(true);
    expect(notes.some((n) => n.textContent?.includes('无效白名单条目'))).toBe(true);

    const ownerInput = screen.getByLabelText(/主人 QQ 号/);
    await act(async () => {
      fireEvent.change(ownerInput, { target: { value: '0123' } });
    });
    expect(screen.getByRole('alert')).toHaveTextContent('主人 QQ 号必须是正整数');
  });
});
