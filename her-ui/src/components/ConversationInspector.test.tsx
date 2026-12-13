import React from 'react';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../stores/consoleStore';
import { ConversationInspector } from './ConversationInspector';
import { ConfirmModal } from './Primitives';

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { 'content-type': 'application/json' },
  });
}

describe('ConversationInspector per-conversation voiceTranscription settings', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('displays inherit/on/off for admitted conversations and submits set/reset with dirty-state tracking', async () => {
    let storedVoice: boolean | null = null;
    let storedTts: boolean | null = null;
    let storedForward: 'on' | 'off' | null = null;
    const setCalls: Array<{ conversation: string; setting: string; value: unknown }> = [];
    const resetCalls: Array<{ conversation: string; setting: string }> = [];

    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return jsonResponse({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
        }
        if (url === '/api/settings') {
          return jsonResponse({
            ok: true,
            settings: [
              {
                key: 'voiceTranscription.enabled',
                label: 'Voice transcription',
                hint: 'Global default',
                group: 'voice',
                applies: 'live',
                value: false,
                default: false,
                kind: { type: 'switch' },
              },
              {
                key: 'socialV2.voice.tts.enabled',
                label: 'Voice synthesis (TTS)',
                hint: 'Global default',
                group: 'voice',
                applies: 'live',
                value: false,
                default: false,
                kind: { type: 'switch' },
              },
            ],
          });
        }
        if (url === '/api/settings/conversations') {
          return jsonResponse({
            ok: true,
            note: 'note',
            settings: [],
            conversations: [
              {
                conversation: 'group:10001',
                admitted: true,
                settings: {
                  'conversation.route': { stored: null, value: null },
                  'conversation.voiceTranscription': {
                    stored: storedVoice,
                    value: storedVoice ?? false,
                  },
                  'conversation.voiceTts': {
                    stored: storedTts,
                    value: storedTts ?? false,
                  },
                  'conversation.forwardLongReplies': {
                    stored: storedForward,
                    value: storedForward ?? 'inherit',
                  },
                },
              },
            ],
          });
        }
        if (url === '/api/settings/conversation/set') {
          const body = JSON.parse(String(init?.body ?? '{}')) as {
            conversation: string;
            setting: string;
            value: unknown;
          };
          setCalls.push(body);
          if (body.setting === 'conversation.voiceTranscription') {
            storedVoice = Boolean(body.value);
          } else if (body.setting === 'conversation.voiceTts') {
            storedTts = Boolean(body.value);
          } else if (body.setting === 'conversation.forwardLongReplies') {
            storedForward = body.value === 'on' || body.value === 'off' ? body.value : null;
          }
          return jsonResponse({ ok: true, conversation: body.conversation, setting: body.setting, value: body.value });
        }
        if (url === '/api/settings/conversation/reset') {
          const body = JSON.parse(String(init?.body ?? '{}')) as {
            conversation: string;
            setting: string;
          };
          resetCalls.push(body);
          if (body.setting === 'conversation.voiceTranscription') {
            storedVoice = null;
          } else if (body.setting === 'conversation.voiceTts') {
            storedTts = null;
          } else if (body.setting === 'conversation.forwardLongReplies') {
            storedForward = null;
          }
          return jsonResponse({ ok: true, conversation: body.conversation, setting: body.setting, value: null });
        }
        if (url.startsWith('/api/socialV2/state?')) {
          return jsonResponse({ ok: true, key: 'group:10001', unreadCount: 0, recentCount: 0 });
        }
        if (url.startsWith('/api/socialV2/initial-prompt')) {
          return jsonResponse({ ok: true, exists: false, text: '', maxChars: 2000, writable: true });
        }
        if (url === '/api/settings/models') {
          return jsonResponse({ ok: true, routes: [], conversations: [] });
        }
        if (url === '/api/personas') {
          return jsonResponse({ ok: true, personas: [], overrides: {} });
        }
        return jsonResponse({ ok: true, sessions: [], turns: [], paused: [], gaps: [], batches: [], conversations: [], pending: [] });
      }),
    );

    const user = userEvent.setup();
    render(
      <ConsoleProvider>
        <ConversationInspector conversationKey="group:10001" />
      </ConsoleProvider>,
    );

    await user.click(await screen.findByRole('tab', { name: '单会话设置' }));

    const voiceSelect = (await screen.findByLabelText('单会话语音转文字')) as HTMLSelectElement;
    expect(voiceSelect).toBeEnabled();
    expect(voiceSelect.value).toBe('');

    await user.selectOptions(voiceSelect, 'true');
    expect(screen.getByText('有未保存的更改')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /^保存$/ }));
    await waitFor(() => {
      expect(setCalls).toEqual([
        { conversation: 'group:10001', setting: 'conversation.voiceTranscription', value: true },
      ]);
    });
    await waitFor(() => {
      expect(screen.queryByText('有未保存的更改')).toBeNull();
    });

    // Reset back to inherit global via the reset button and save
    await user.click(screen.getByRole('button', { name: '恢复跟随全局' }));
    expect(voiceSelect.value).toBe('');
    expect(screen.getByText('有未保存的更改')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /^保存$/ }));
    await waitFor(() => {
      expect(resetCalls).toEqual([
        { conversation: 'group:10001', setting: 'conversation.voiceTranscription' },
      ]);
    });

    const ttsSelect = (await screen.findByLabelText('单会话语音合成')) as HTMLSelectElement;
    expect(ttsSelect).toBeEnabled();
    expect(ttsSelect.value).toBe('');

    await user.selectOptions(ttsSelect, 'true');
    expect(screen.getByText('有未保存的更改')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /^保存$/ }));
    await waitFor(() => {
      expect(setCalls).toContainEqual({
        conversation: 'group:10001',
        setting: 'conversation.voiceTts',
        value: true,
      });
    });

    await user.click(screen.getByRole('button', { name: '恢复跟随全局' }));
    await user.click(screen.getByRole('button', { name: /^保存$/ }));
    await waitFor(() => {
      expect(resetCalls).toContainEqual({
        conversation: 'group:10001',
        setting: 'conversation.voiceTts',
      });
    });

    const fwdSelect = (await screen.findByLabelText('单会话长回复合并转发')) as HTMLSelectElement;
    expect(fwdSelect).toBeEnabled();
    expect(fwdSelect.value).toBe('');

    await user.selectOptions(fwdSelect, 'on');
    expect(screen.getByText('有未保存的更改')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /^保存$/ }));
    await waitFor(() => {
      expect(setCalls).toContainEqual({
        conversation: 'group:10001',
        setting: 'conversation.forwardLongReplies',
        value: 'on',
      });
    });
    await waitFor(() => {
      expect(screen.queryByText('有未保存的更改')).toBeNull();
    });

    await user.selectOptions(fwdSelect, '');
    await user.click(screen.getByRole('button', { name: /^保存$/ }));
    await waitFor(() => {
      expect(resetCalls).toContainEqual({
        conversation: 'group:10001',
        setting: 'conversation.forwardLongReplies',
      });
    });
  });

  it('discards unsaved voiceTts changes back to saved value and clears dirty state', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return jsonResponse({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
        }
        if (url === '/api/settings') {
          return jsonResponse({
            ok: true,
            settings: [
              {
                key: 'voiceTranscription.enabled',
                label: 'Voice transcription',
                hint: 'Global default',
                group: 'voice',
                applies: 'live',
                value: false,
                default: false,
                kind: { type: 'switch' },
              },
              {
                key: 'socialV2.voice.tts.enabled',
                label: 'Voice synthesis (TTS)',
                hint: 'Global default',
                group: 'voice',
                applies: 'live',
                value: false,
                default: false,
                kind: { type: 'switch' },
              },
            ],
          });
        }
        if (url === '/api/settings/conversations') {
          return jsonResponse({
            ok: true,
            note: 'note',
            settings: [],
            conversations: [
              {
                conversation: 'group:10001',
                admitted: true,
                settings: {
                  'conversation.route': { stored: null, value: null },
                  'conversation.voiceTranscription': { stored: null, value: false },
                  'conversation.voiceTts': { stored: false, value: false },
                },
              },
            ],
          });
        }
        if (url.startsWith('/api/socialV2/state?')) {
          return jsonResponse({ ok: true, key: 'group:10001', unreadCount: 0, recentCount: 0 });
        }
        if (url.startsWith('/api/socialV2/initial-prompt')) {
          return jsonResponse({ ok: true, exists: false, text: '', maxChars: 2000, writable: true });
        }
        if (url === '/api/settings/models') {
          return jsonResponse({ ok: true, routes: [], conversations: [] });
        }
        if (url === '/api/personas') {
          return jsonResponse({ ok: true, personas: [], overrides: {} });
        }
        return jsonResponse({ ok: true, sessions: [], turns: [], paused: [], gaps: [], batches: [], conversations: [], pending: [] });
      }),
    );

    const user = userEvent.setup();
    render(
      <ConsoleProvider>
        <ConversationInspector conversationKey="group:10001" />
      </ConsoleProvider>,
    );

    await user.click(await screen.findByRole('tab', { name: '单会话设置' }));

    const ttsSelect = (await screen.findByLabelText('单会话语音合成')) as HTMLSelectElement;
    expect(ttsSelect.value).toBe('false');

    await user.selectOptions(ttsSelect, 'true');
    expect(ttsSelect.value).toBe('true');
    expect(screen.getByText('有未保存的更改')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '放弃' }));
    expect(ttsSelect.value).toBe('false');
    expect(screen.queryByText('有未保存的更改')).toBeNull();
  });

  it('disables voice transcription selector when conversation is not admitted and shows global enabled state', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return jsonResponse({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
        }
        if (url === '/api/settings') {
          return jsonResponse({
            ok: true,
            settings: [
              {
                key: 'voiceTranscription.enabled',
                label: 'Voice transcription',
                hint: 'Global default',
                group: 'voice',
                applies: 'live',
                value: true,
                default: false,
                kind: { type: 'switch' },
              },
              {
                key: 'socialV2.voice.tts.enabled',
                label: 'Voice synthesis (TTS)',
                hint: 'Global default',
                group: 'voice',
                applies: 'live',
                value: true,
                default: false,
                kind: { type: 'switch' },
              },
            ],
          });
        }
        if (url === '/api/settings/conversations') {
          return jsonResponse({
            ok: true,
            note: 'note',
            settings: [],
            conversations: [
              {
                conversation: 'group:20002',
                admitted: false,
                settings: {
                  'conversation.route': { stored: null, value: null },
                  'conversation.voiceTranscription': { stored: null, value: true },
                  'conversation.voiceTts': { stored: null, value: true },
                },
              },
            ],
          });
        }
        if (url.startsWith('/api/socialV2/state?')) {
          return jsonResponse({ ok: true, key: 'group:20002', unreadCount: 0, recentCount: 0 });
        }
        if (url.startsWith('/api/socialV2/initial-prompt')) {
          return jsonResponse({ ok: true, exists: false, text: '', maxChars: 2000, writable: true });
        }
        if (url === '/api/settings/models') {
          return jsonResponse({ ok: true, routes: [], conversations: [] });
        }
        if (url === '/api/personas') {
          return jsonResponse({ ok: true, personas: [], overrides: {} });
        }
        return jsonResponse({ ok: true, sessions: [], turns: [], paused: [], gaps: [], batches: [], conversations: [], pending: [] });
      }),
    );

    const user = userEvent.setup();
    render(
      <ConsoleProvider>
        <ConversationInspector conversationKey="group:20002" />
      </ConsoleProvider>,
    );

    await user.click(await screen.findByRole('tab', { name: '单会话设置' }));

    const voiceSelect = (await screen.findByLabelText('单会话语音转文字')) as HTMLSelectElement;
    expect(voiceSelect).toBeDisabled();
    expect(voiceSelect.options[0].text).toContain('当前开启');
    const ttsSelect = (await screen.findByLabelText('单会话语音合成')) as HTMLSelectElement;
    expect(ttsSelect).toBeDisabled();
    expect(ttsSelect.options[0].text).toContain('当前开启');
    expect(screen.getAllByText(/需先接入会话才可修改此项/).length).toBeGreaterThanOrEqual(2);
    expect(screen.getByText(/mimic）、chatonly 和 closed-agent 会话/)).toBeInTheDocument();
  });

  it('displays out-of-chain stored route in the selector and distinguishes storedNone from global firstRoute', async () => {
    let mode: 'out-of-chain' | 'stored-none' | 'unset-global' = 'out-of-chain';
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return jsonResponse({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
        }
        if (url === '/api/settings') {
          return jsonResponse({ ok: true, settings: [] });
        }
        if (url === '/api/settings/conversations') {
          return jsonResponse({
            ok: true,
            note: 'note',
            settings: [],
            conversations: [
              {
                conversation: 'group:10001',
                admitted: true,
                settings: {
                  'conversation.route':
                    mode === 'out-of-chain'
                      ? { stored: 'retired-route', storedNone: false, value: 'retired-route' }
                      : mode === 'stored-none'
                        ? { stored: null, storedNone: true, value: null }
                        : { stored: null, storedNone: false, value: 'backup' },
                  'conversation.voiceTranscription': { stored: null, storedNone: false, value: false },
                  'conversation.voiceTts': { stored: null, storedNone: false, value: false },
                },
              },
            ],
          });
        }
        if (url === '/api/settings/models') {
          return jsonResponse({
            ok: true,
            setting: 'conversation.route',
            firstRoute: 'backup',
            routes: [
              { id: 'primary', model: 'gpt-5', health: { state: 'ok' } },
              { id: 'backup', model: 'gpt-4.1', health: { state: 'ok' } },
            ],
            conversations: [
              mode === 'out-of-chain'
                ? {
                    conversation: 'group:10001',
                    admitted: true,
                    stored: 'retired-route',
                    storedNone: false,
                    route: 'retired-route',
                    inChain: false,
                    order: ['primary', 'backup'],
                  }
                : mode === 'stored-none'
                  ? {
                      conversation: 'group:10001',
                      admitted: true,
                      stored: null,
                      storedNone: true,
                      route: null,
                      inChain: false,
                      order: ['primary', 'backup'],
                    }
                  : {
                      conversation: 'group:10001',
                      admitted: true,
                      stored: null,
                      storedNone: false,
                      route: 'backup',
                      inChain: true,
                      order: ['backup', 'primary'],
                    },
            ],
          });
        }
        if (url.startsWith('/api/socialV2/state?')) {
          return jsonResponse({ ok: true, key: 'group:10001', unreadCount: 0, recentCount: 0 });
        }
        if (url.startsWith('/api/socialV2/initial-prompt')) {
          return jsonResponse({ ok: true, exists: false, text: '', maxChars: 2000, writable: true });
        }
        if (url === '/api/personas') {
          return jsonResponse({ ok: true, personas: [], overrides: {} });
        }
        return jsonResponse({ ok: true, sessions: [], turns: [], paused: [], gaps: [], batches: [], conversations: [], pending: [] });
      }),
    );

    const user = userEvent.setup();
    const { unmount } = render(
      <ConsoleProvider>
        <ConversationInspector conversationKey="group:10001" />
      </ConsoleProvider>,
    );
    await user.click(await screen.findByRole('tab', { name: '单会话设置' }));

    const selectOut = (await screen.findByLabelText('单会话模型路由')) as HTMLSelectElement;
    expect(selectOut.value).toBe('retired-route');
    expect(selectOut.selectedOptions[0].text).toContain('retired-route（不在当前路由链中）');
    expect(screen.getByText(/本会话指定.*不在当前路由链中/)).toBeInTheDocument();
    unmount();

    mode = 'stored-none';
    const { unmount: unmountNone } = render(
      <ConsoleProvider>
        <ConversationInspector conversationKey="group:10001" />
      </ConsoleProvider>,
    );
    await user.click(await screen.findByRole('tab', { name: '单会话设置' }));
    const selectNone = (await screen.findByLabelText('单会话模型路由')) as HTMLSelectElement;
    expect(selectNone.value).toBe('');
    expect(selectNone.options[0].text).toContain('已设为空');
    expect(screen.getByText(/本会话已设为空.*覆盖全局首选/)).toBeInTheDocument();
    unmountNone();

    mode = 'unset-global';
    render(
      <ConsoleProvider>
        <ConversationInspector conversationKey="group:10001" />
      </ConsoleProvider>,
    );
    await user.click(await screen.findByRole('tab', { name: '单会话设置' }));
    const selectGlobal = (await screen.findByLabelText('单会话模型路由')) as HTMLSelectElement;
    expect(selectGlobal.value).toBe('');
    expect(selectGlobal.options[0].text).toContain('跟随全局首选：backup');
    expect(screen.getByText(/当前生效来源：全局首选（harness\.firstRoute = backup）/)).toBeInTheDocument();
  });
});

describe('ConversationInspector history', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('requires confirmation for one conversation, preserves failures and distinguishes reset', async () => {
    const requests: Array<{ path: string; method?: string; body: unknown }> = [];
    let busy = true;
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const path = input.toString();
        if (path === '/api/auth/status') {
          return jsonResponse({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
        }
        if (path.startsWith('/api/session/')) {
          requests.push({ path, method: init?.method, body: JSON.parse(String(init?.body)) });
          if (busy) {
            return new Response(JSON.stringify({ ok: false, error: '聊天记录库暂时不可用' }), {
              status: 503,
              headers: { 'content-type': 'application/json' },
            });
          }
          return jsonResponse({ ok: true, key: 'group:10001' });
        }
        return jsonResponse({
          ok: true, sessions: [], turns: [], paused: [], gaps: [], batches: [], pending: [],
          conversations: [], routes: [], personas: [], overrides: {}, settings: [],
        });
      }),
    );
    const user = userEvent.setup();
    render(
      <ConsoleProvider>
        <ConversationInspector conversationKey="group:10001" />
        <ConfirmModal />
      </ConsoleProvider>,
    );

    await user.click(await screen.findByRole('tab', { name: '恢复与队列' }));
    const clear = await screen.findByRole('button', { name: '清除本地聊天记录' });
    await user.click(clear);
    expect(await screen.findByText('清除 group:10001 的本地聊天记录？')).toBeInTheDocument();
    expect(screen.getByText(/旧的完整备份/)).toHaveTextContent('记忆');
    expect(requests).toHaveLength(0);
    await user.click(screen.getByRole('button', { name: '取消' }));
    expect(requests).toHaveLength(0);
    await user.click(clear);
    await user.click(await screen.findByRole('button', { name: '确认清除' }));
    expect(await screen.findByText(/聊天记录库暂时不可用/)).toBeInTheDocument();
    busy = false;
    await user.click(await screen.findByRole('button', { name: '确认清除' }));
    await waitFor(() => expect(screen.queryByText('确认清除')).not.toBeInTheDocument());
    const request = {
      path: '/api/session/clear-history',
      method: 'POST',
      body: { key: 'group:10001', confirm: true },
    };
    expect(requests).toEqual([request, request]);
    await user.click(screen.getByRole('button', { name: '重置当前会话' }));
    expect(await screen.findByText(/仍会保留/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认重置' }));
    await waitFor(() => expect(requests.at(-1)).toEqual({
      path: '/api/session/reset',
      method: 'POST',
      body: { key: 'group:10001' },
    }));
  });
});
