import React from 'react';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { StickySaveBar } from '../../components/Primitives';
import { ConsoleProvider } from '../../stores/consoleStore';
import { ModelRoutesTab } from './ModelRoutesTab';

describe('ModelRoutesTab secret setting labels and inline validation', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/models');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('associates <label htmlFor> with secret inputs, shows inline role="alert", and disables Save buttons while invalid', async () => {
    const savedCalls: Array<{ setting: string; value: unknown }> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = {
            ok: true,
            settings: [
              {
                key: 'harness.apiBaseUrl',
                label: '模型接口地址',
                hint: '接口地址',
                group: 'model and cost',
                applies: 'live',
                value: 'https://api.example.com/v1',
                kind: { type: 'model endpoint', maxChars: 2048 },
              },
              {
                key: 'harness.apiKey',
                label: '对话模型接口 API 密钥',
                hint: '仅写凭据',
                group: 'endpoint credentials',
                applies: 'live',
                isSet: false,
                kind: { type: 'password' },
              },
            ],
          };
        } else if (url === '/api/settings/models') {
          payload = {
            ok: true,
            routes: [],
            conversations: [],
            effectiveModelEndpoint: 'https://api.example.com/v1',
            effectiveModelEndpointSource: 'settings',
          };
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
          <ModelRoutesTab />
          <StickySaveBar />
        </ConsoleProvider>,
      );
    });

    const secretInput = await screen.findByLabelText('对话模型接口 API 密钥（harness.apiKey）');
    expect(secretInput.tagName).toBe('INPUT');
    expect(secretInput.id).toBeTruthy();

    await act(async () => {
      fireEvent.change(secretInput, { target: { value: 'short' } });
    });

    expect(secretInput).toHaveAttribute('aria-invalid', 'true');
    const describedBy = secretInput.getAttribute('aria-describedby');
    expect(describedBy).toBeTruthy();
    const alert = screen.getByRole('alert');
    expect(alert.id).toBe(describedBy);
    expect(screen.getByRole('button', { name: '保存密钥' })).toBeDisabled();
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();

    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });
    expect(savedCalls).toEqual([]);

    await act(async () => {
      fireEvent.change(secretInput, { target: { value: 'sk-valid-secret-1234' } });
    });

    expect(secretInput).not.toHaveAttribute('aria-invalid');
    expect(screen.queryByRole('alert')).toBeNull();
    expect(screen.getByRole('button', { name: '保存密钥' })).toBeEnabled();
    expect(screen.getByRole('button', { name: '保存' })).toBeEnabled();
  });
});
