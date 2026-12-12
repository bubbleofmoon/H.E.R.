import React from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { InspectorTarget } from '../catalog/navigation';
import { ConsoleProvider, useConsole } from '../stores/consoleStore';
import { InspectorDrawer } from './InspectorDrawer';
import { ConfirmModal, ToastHost } from './Primitives';

const InspectorProbe: React.FC<{ target: InspectorTarget }> = ({ target }) => {
  const { setInspector } = useConsole();
  return (
    <div>
      <button type="button" onClick={() => setInspector(target)}>
        open
      </button>
      <InspectorDrawer />
      <ConfirmModal />
    </div>
  );
};

describe('InspectorDrawer Ctrl+S save integration', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('reports a wake plan refresh failure after a successful save or reset', async () => {
    const key = 'wake.batchWindowMs';
    let value = 8000;
    vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
      if (input === '/api/auth/status') {
        return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
      }
      if (input === '/api/settings') {
        return Response.json({
          ok: true,
          settings: [{
            key, label: '批处理窗口', hint: '', group: 'wake', applies: 'next wake',
            value, default: 8000, kind: { type: 'integer', min: 1000, max: 120_000 },
          }],
        });
      }
      if (input === '/api/settings/set' || input === '/api/settings/reset') {
        value = input === '/api/settings/reset' ? 8000 : JSON.parse(String(init?.body)).value;
        return Response.json({ ok: true, value, wakeRefreshError: 'wake plan unavailable' });
      }
      return Response.json({ ok: true });
    });
    render(
      <ConsoleProvider>
        <InspectorProbe target={{ kind: 'setting', key }} />
        <ToastHost />
      </ConsoleProvider>,
    );

    fireEvent.click(screen.getByRole('button', { name: 'open' }));
    const field = await screen.findByRole('spinbutton');
    fireEvent.change(field, { target: { value: '9000' } });
    fireEvent.click(screen.getByRole('button', { name: '保存' }));
    expect(await screen.findByText(/已保存设置.*唤醒计划刷新失败.*wake plan unavailable/)).toBeInTheDocument();
    expect(field).toHaveValue(9000);
    fireEvent.click(screen.getByRole('button', { name: '恢复默认' }));
    expect(await screen.findByText(/已恢复默认设置.*唤醒计划刷新失败.*wake plan unavailable/)).toBeInTheDocument();
    expect(field).toHaveValue(8000);
  });

  it('saves a dirty setting inspector on Ctrl+S', async () => {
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
                key: 'reply.cooldownSeconds',
                label: '冷却秒数',
                hint: '冷却时间',
                group: 'reply',
                applies: 'immediate',
                value: 10,
                kind: { type: 'integer', min: 0, max: 60 },
              },
            ],
          };
        } else if (url === '/api/settings/set') {
          const body = JSON.parse(String(init?.body ?? '{}')) as {
            setting: string;
            value: unknown;
          };
          savedCalls.push(body);
          payload = { ok: true, value: body.value };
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
          <InspectorProbe target={{ kind: 'setting', key: 'reply.cooldownSeconds' }} />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'open' }).click();
    });

    const input = await screen.findByRole('spinbutton');
    await act(async () => {
      fireEvent.change(input, { target: { value: '25' } });
    });

    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });

    await waitFor(() => {
      expect(savedCalls).toEqual([{ setting: 'reply.cooldownSeconds', value: 25 }]);
    });
  });

  it('disables Save and blocks Ctrl+S when dirty setting draft is invalid, then enables on fix', async () => {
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
                key: 'reply.cooldownSeconds',
                label: '冷却秒数',
                hint: '冷却时间',
                group: 'reply',
                applies: 'immediate',
                value: 10,
                default: 10,
                kind: { type: 'integer', min: 0, max: 60 },
              },
            ],
          };
        } else if (url === '/api/settings/set') {
          const body = JSON.parse(String(init?.body ?? '{}')) as {
            setting: string;
            value: unknown;
          };
          savedCalls.push(body);
          payload = { ok: true, value: body.value };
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
          <InspectorProbe target={{ kind: 'setting', key: 'reply.cooldownSeconds' }} />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'open' }).click();
    });

    const input = await screen.findByLabelText('冷却秒数');
    await act(async () => {
      fireEvent.change(input, { target: { value: '999' } });
    });

    expect(input).toHaveAttribute('aria-invalid', 'true');
    expect(screen.getByRole('alert')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();

    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });
    expect(savedCalls).toEqual([]);

    await act(async () => {
      fireEvent.change(input, { target: { value: '25' } });
    });
    expect(input).not.toHaveAttribute('aria-invalid');
    expect(screen.getByRole('button', { name: '保存' })).toBeEnabled();

    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });

    await waitFor(() => {
      expect(savedCalls).toEqual([{ setting: 'reply.cooldownSeconds', value: 25 }]);
    });
  });

  it('saves a dirty ConversationInspector on Ctrl+S', async () => {
    const promptSaves: Array<{ key: string; text: string }> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
        } else if (url === '/api/socialV2/states') {
          payload = { ok: true, conversations: [] };
        } else if (url === '/api/pending') {
          payload = { ok: true, pending: [] };
        } else if (url === '/api/qq/login') {
          payload = { ok: true, state: 'ready' };
        } else if (url.startsWith('/api/socialV2/state?')) {
          payload = { ok: true, key: 'private:100', unreadCount: 0, recentCount: 0 };
        } else if (url.startsWith('/api/socialV2/initial-prompt')) {
          if (init?.method === 'POST') {
            const body = JSON.parse(String(init.body ?? '{}')) as { key: string; text: string };
            promptSaves.push(body);
            payload = { ok: true };
          } else {
            payload = { ok: true, exists: false, text: '', maxChars: 2000, writable: true };
          }
        } else if (url.startsWith('/api/socialV2/memory?')) {
          payload = {
            ok: true,
            raw: { activeTopics: [], pendingThoughts: [], memberImpressions: {} },
          };
        } else if (url === '/api/sessions' || url === '/api/socialV2/sessions') {
          payload = { ok: true, sessions: [] };
        } else if (url === '/api/turns' || url === '/api/socialV2/turns') {
          payload = { ok: true, turns: [], paused: [] };
        } else if (url.startsWith('/api/')) {
          if (url.includes('gaps')) payload = { ok: true, gaps: [] };
          else if (url.includes('outbox')) payload = { ok: true, batches: [] };
          else if (url.includes('personas')) payload = { ok: true, personas: [], overrides: {} };
          else if (url.includes('models')) payload = { ok: true, routes: [], conversations: [] };
          else if (url.includes('settings')) payload = { ok: true, conversations: [] };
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
          <InspectorProbe target={{ kind: 'conversation', id: 'private:100' }} />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'open' }).click();
    });

    const textarea = await screen.findByPlaceholderText(/为该会话下一次新建立时注入/);
    await act(async () => {
      fireEvent.change(textarea, { target: { value: '保持温和礼貌' } });
    });

    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });

    await waitFor(() => {
      expect(promptSaves).toEqual([{ key: 'private:100', text: '保持温和礼貌' }]);
    });
  });

  it('saves a dirty PersonaInspector on Ctrl+S', async () => {
    const personaSaves: Array<Record<string, unknown>> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
        } else if (url === '/api/socialV2/states') {
          payload = { ok: true, conversations: [] };
        } else if (url === '/api/pending') {
          payload = { ok: true, pending: [] };
        } else if (url === '/api/qq/login') {
          payload = { ok: true, state: 'ready' };
        } else if (url.startsWith('/api/personas/item?')) {
          payload = {
            ok: true,
            budgets: { coreTokens: 2000, compactTokens: 500 },
            persona: {
              id: 'p1',
              activeVersion: 1,
              versions: [
                {
                  version: 1,
                  name: '小助手',
                  core: '核心人设',
                  notes: '旧资料',
                  compact: '精简',
                  names: [],
                  traits: { neediness: 1 },
                  editMode: 'auto',
                  autoRules: { parts: ['notes'], perWeek: 3, monthlyDriftPause: true, notify: true },
                  approved: true,
                  source: 'manual',
                  createdAt: 1000,
                  coreTokens: 10,
                  compactTokens: 5,
                },
              ],
            },
          };
        } else if (url === '/api/personas' || url === '/api/personas/list') {
          payload = { ok: true, default: null, personas: [], overrides: {} };
        } else if (url === '/api/personas/update') {
          const body = JSON.parse(String(init?.body ?? '{}')) as Record<string, unknown>;
          personaSaves.push(body);
          payload = { ok: true, id: 'p1', version: 2, activeVersion: 2, unchanged: false };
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
          <InspectorProbe target={{ kind: 'persona', id: 'p1' }} />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'open' }).click();
    });

    const notesBox = await screen.findByPlaceholderText(/关系细节/);
    await act(async () => {
      fireEvent.change(notesBox, { target: { value: '更新后的人设资料' } });
    });

    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });

    await waitFor(() => {
      expect(personaSaves.length).toBe(1);
      expect(personaSaves[0].id).toBe('p1');
      expect(personaSaves[0].notes).toBe('更新后的人设资料');
    });
  });

  it('keeps ConfirmModal open with inline role="alert" when a confirmed setting save fails', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return new Response(
            JSON.stringify({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        if (url === '/api/settings') {
          return new Response(
            JSON.stringify({
              ok: true,
              settings: [
                {
                  key: 'ownerQQ',
                  label: '主人 QQ',
                  hint: '所有者 QQ 号',
                  group: 'security',
                  applies: 'immediate',
                  confirm: true,
                  value: 10001,
                  kind: { type: 'owner id' },
                },
              ],
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        if (url === '/api/settings/set') {
          return new Response(JSON.stringify({ ok: false, error: 'drawer confirm save 500' }), {
            status: 500,
            headers: { 'content-type': 'application/json' },
          });
        }
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    await act(async () => {
      render(
        <ConsoleProvider>
          <InspectorProbe target={{ kind: 'setting', key: 'ownerQQ' }} />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'open' }).click();
    });

    const input = await screen.findByLabelText('主人 QQ');
    await act(async () => {
      fireEvent.change(input, { target: { value: '10002' } });
    });
    await act(async () => {
      screen.getByRole('button', { name: '保存' }).click();
    });
    await act(async () => {
      screen.getByRole('button', { name: '确认保存' }).click();
    });

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('drawer confirm save 500');
    expect(screen.getByRole('dialog')).toBeInTheDocument();
  });

  it('uses z-drawer, bg-overlay, shadow-overlay, IconButton close, and zero legacy tokens across drawer inspectors', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
        } else if (url === '/api/socialV2/states') {
          payload = { ok: true, conversations: [] };
        } else if (url === '/api/pending') {
          payload = { ok: true, pending: [] };
        } else if (url === '/api/qq/login') {
          payload = { ok: true, state: 'ready' };
        } else if (url.startsWith('/api/socialV2/state?')) {
          return new Response(JSON.stringify({ ok: false, error: 'state unavailable' }), {
            status: 500,
            headers: { 'content-type': 'application/json' },
          });
        } else if (url.startsWith('/api/socialV2/initial-prompt')) {
          payload = { ok: true, exists: false, text: '', maxChars: 2000, writable: true };
        } else if (url.startsWith('/api/socialV2/memory?')) {
          payload = {
            ok: true,
            raw: {
              activeTopics: [{ text: '周末计划' }],
              pendingThoughts: [],
              memberImpressions: {},
            },
          };
        } else if (url === '/api/sessions' || url === '/api/socialV2/sessions') {
          payload = { ok: true, sessions: [] };
        } else if (url === '/api/turns' || url === '/api/socialV2/turns') {
          payload = { ok: true, turns: [], paused: [] };
        } else if (url.includes('gaps')) {
          payload = { ok: true, gaps: [] };
        } else if (url.includes('outbox')) {
          payload = { ok: true, batches: [] };
        } else if (url.includes('personas')) {
          payload = { ok: true, personas: [], overrides: {} };
        } else if (url.includes('models')) {
          payload = { ok: true, routes: [], conversations: [] };
        } else if (url.includes('settings')) {
          payload = { ok: true, conversations: [] };
        }
        return new Response(JSON.stringify(payload), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    let container!: HTMLElement;
    await act(async () => {
      const rendered = render(
        <ConsoleProvider>
          <InspectorProbe target={{ kind: 'conversation', id: 'private:100' }} />
        </ConsoleProvider>,
      );
      container = rendered.container;
    });

    await act(async () => {
      screen.getByRole('button', { name: 'open' }).click();
    });

    const drawer = await screen.findByRole('complementary', { name: '右侧详情检视抽屉' });
    expect(drawer.className).toContain('z-drawer');
    expect(drawer.className).toContain('bg-overlay');
    expect(drawer.className).toContain('shadow-overlay');
    expect(drawer.className).not.toMatch(/\bz-\d+/);

    expect(screen.getByRole('button', { name: '关闭抽屉' })).toHaveAttribute('title', '关闭抽屉');

    const loadCallout = await screen.findByRole('status');
    expect(loadCallout).toHaveTextContent('唤醒状态');

    const editTopicBtn = await screen.findByRole('button', { name: '编辑话题' });
    expect(editTopicBtn).toHaveAttribute('title', '编辑话题');

    const html = container.innerHTML;
    expect(html).not.toContain('var(--');
    expect(html).not.toContain('focus:outline-none');
    expect(html).not.toContain('border-amber-');
  });
});
