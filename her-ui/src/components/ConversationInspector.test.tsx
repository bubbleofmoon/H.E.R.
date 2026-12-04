import React from 'react';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../stores/consoleStore';
import { ConversationInspector } from './ConversationInspector';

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
          }
          return jsonResponse({ ok: true, conversation: body.conversation, setting: body.setting, value: null });
        }
        if (url.startsWith('/api/socialV2/state?')) {
          return jsonResponse({ ok: true, key: 'group:10001', unreadCount: 0, recentCount: 0 });
        }
        if (url.startsWith('/api/socialV2/initial-prompt')) {
          return jsonResponse({ ok: true, exists: false, text: '', maxChars: 2000, writable: true });
        }
        if (url.startsWith('/api/socialV2/memory?')) {
          return jsonResponse({ ok: true, raw: { activeTopics: [], pendingThoughts: [], memberImpressions: {} } });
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
        if (url.startsWith('/api/socialV2/memory?')) {
          return jsonResponse({ ok: true, raw: { activeTopics: [], pendingThoughts: [], memberImpressions: {} } });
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
        if (url.startsWith('/api/socialV2/memory?')) {
          return jsonResponse({ ok: true, raw: { activeTopics: [], pendingThoughts: [], memberImpressions: {} } });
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
    expect(screen.getByText(/reserved2）、chat 和 closed-agent 会话/)).toBeInTheDocument();
  });
});
