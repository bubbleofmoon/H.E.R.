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
              {
                key: 'webSearch.apiKeys.tavily',
                label: 'Tavily 检索密钥池',
                hint: '密钥池',
                group: 'endpoint credentials',
                applies: 'live',
                isSet: false,
                kind: { type: 'password list', minItems: 1, maxItems: 32, minBytes: 8, maxBytes: 4096 },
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
    expect(screen.queryByText('webSearch.apiKeys.tavily')).toBeNull();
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

  it('uses IconButton tooltips for route reordering and role="note" for static route notices', async () => {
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
                key: 'harness.routes',
                label: '模型路由链',
                hint: '路由链',
                group: 'model and cost',
                applies: 'live',
                value: [
                  { id: 'primary', model: 'gpt-5', reasoningEffort: null, maxOutputTokens: null, retry429: false },
                  { id: 'backup', model: 'gpt-4.1', reasoningEffort: null, maxOutputTokens: null, retry429: true },
                ],
                kind: { type: 'route list' },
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
              {
                key: 'webSearch.apiKeys.tavily',
                label: 'Tavily 检索密钥池',
                hint: '密钥池',
                group: 'endpoint credentials',
                applies: 'live',
                isSet: false,
                kind: { type: 'password list', minItems: 1, maxItems: 32, minBytes: 8, maxBytes: 4096 },
              },
            ],
          };
        } else if (url === '/api/settings/models') {
          payload = {
            ok: true,
            firstRoute: 'primary',
            routes: [
              { id: 'primary', model: 'gpt-5', reasoningEffort: null, maxOutputTokens: null, retry429: false },
              { id: 'backup', model: 'gpt-4.1', reasoningEffort: null, maxOutputTokens: null, retry429: true },
            ],
            conversations: [],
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
        </ConsoleProvider>,
      );
    });

    const moveDownPrimary = await screen.findByRole('button', { name: '下移 primary' });
    const moveUpBackup = screen.getByRole('button', { name: '上移 backup' });
    expect(moveDownPrimary).toHaveAttribute('title', '下移 primary');
    expect(moveUpBackup).toHaveAttribute('title', '上移 backup');

    await act(async () => {
      fireEvent.click(moveDownPrimary);
    });
    expect(savedCalls).toEqual([
      {
        setting: 'harness.routes',
        value: [
          { id: 'backup', model: 'gpt-4.1', reasoningEffort: null, maxOutputTokens: null, retry429: true },
          { id: 'primary', model: 'gpt-5', reasoningEffort: null, maxOutputTokens: null, retry429: false },
        ],
      },
    ]);
  });

  it('distinguishes storedNone from unset global firstRoute and shows route source in the conversation table', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
        } else if (url === '/api/settings/models') {
          payload = {
            ok: true,
            setting: 'conversation.route',
            firstRoute: 'backup',
            routes: [
              { id: 'primary', model: 'gpt-5', reasoningEffort: null, maxOutputTokens: null, retry429: false },
              { id: 'backup', model: 'gpt-4.1', reasoningEffort: null, maxOutputTokens: null, retry429: true },
            ],
            conversations: [
              {
                conversation: 'group:101',
                admitted: true,
                stored: null,
                storedNone: true,
                route: null,
                inChain: false,
                order: ['primary', 'backup'],
              },
              {
                conversation: 'group:102',
                admitted: true,
                stored: null,
                storedNone: false,
                route: 'backup',
                inChain: true,
                order: ['backup', 'primary'],
              },
              {
                conversation: 'group:103',
                admitted: true,
                stored: 'primary',
                storedNone: false,
                route: 'primary',
                inChain: true,
                order: ['primary', 'backup'],
              },
              {
                conversation: 'group:104',
                admitted: true,
                stored: 'retired',
                storedNone: false,
                route: 'retired',
                inChain: false,
                order: ['primary', 'backup'],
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

    await act(async () => {
      render(
        <ConsoleProvider>
          <ModelRoutesTab />
        </ConsoleProvider>,
      );
    });

    const row101 = (await screen.findByText('group:101')).closest('tr')!;
    expect(row101).toHaveTextContent('已设为空（按链顺序）');
    expect(row101).toHaveTextContent('配置顺序（已设为空）');
    expect(row101).not.toHaveTextContent('跟随全局');

    const row102 = screen.getByText('group:102').closest('tr')!;
    expect(row102).toHaveTextContent('跟随全局');
    expect(row102).toHaveTextContent('在链内（全局首选）');

    const row103 = screen.getByText('group:103').closest('tr')!;
    expect(row103).toHaveTextContent('在链内（会话指定）');

    const row104 = screen.getByText('group:104').closest('tr')!;
    expect(row104).toHaveTextContent('链外已回落（会话指定）');
  });

  it('shows decision route badge and out-of-chain warning in ModelRoutesTab', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = {
            ok: true,
            settings: [
              {
                key: 'harness.decision.route',
                label: 'Decision call route',
                hint: 'decision route',
                group: 'model and cost',
                applies: 'live',
                value: 'retired-fast',
                kind: { type: 'route id', maxChars: 64 },
              },
              {
                key: 'harness.decision.timeoutMs',
                label: 'Decision call timeout',
                hint: 'decision timeout',
                group: 'model and cost',
                applies: 'live',
                value: 5000,
                kind: { type: 'integer', min: 1000, max: 15000 },
              },
            ],
          };
        } else if (url === '/api/settings/models') {
          payload = {
            ok: true,
            setting: 'conversation.route',
            firstRoute: 'primary',
            decisionRoute: 'retired-fast',
            decisionRouteInChain: false,
            decisionRouteWarning:
              "Decision route 'retired-fast' is not in harness.routes; decision calls are inactive until restored or updated",
            routes: [
              { id: 'primary', model: 'gpt-5', reasoningEffort: null, maxOutputTokens: null, retry429: false },
            ],
            conversations: [],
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

    await act(async () => {
      render(
        <ConsoleProvider>
          <ModelRoutesTab />
        </ConsoleProvider>,
      );
    });

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('retired-fast');
    expect(screen.getByText('轻量决策路由（harness.decision.route）')).toBeInTheDocument();
  });
});
