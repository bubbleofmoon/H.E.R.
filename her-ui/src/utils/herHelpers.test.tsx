import React from 'react';
import { act, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { SettingItemView } from '../api/client';
import { ConfirmModal, StickySaveBar, ToastHost } from '../components/Primitives';
import { ConsoleProvider } from '../stores/consoleStore';
import {
  isSettingDraftDirty,
  parseSettingDraftForSave,
  settingValuesEqual,
  useSettingsDrafts,
} from './herHelpers';
import { localizeSettingItem } from './settingSearch';

function makeSetting(
  overrides: Partial<SettingItemView> & { kind: SettingItemView['kind'] },
): SettingItemView {
  return {
    key: 'test.setting',
    label: '测试设置',
    hint: '说明',
    group: 'test',
    applies: 'live',
    ...overrides,
  };
}

describe('parseSettingDraftForSave & settingValuesEqual & isSettingDraftDirty', () => {
  it('explains when exclusive model capacity disables background preparation', () => {
    const exclusive = localizeSettingItem(makeSetting({
      key: 'harness.preparation.exclusive', kind: { type: 'switch' },
    }));
    expect(exclusive.hint).toContain('一次只能处理一个请求');
    expect(exclusive.hint).toContain('跳过后台检查点准备');
  });

  it('parses numeric strings, endpoint clears, id/conversation lists, owner ids, and route lists', () => {
    const intItem = makeSetting({ key: 'socialV2.sticker.promptMaxStickers', kind: { type: 'integer', min: 1, max: 30 } });
    expect(parseSettingDraftForSave(intItem, '24')).toBe(24);
    expect(parseSettingDraftForSave(intItem, 'abc')).toBe('abc');
    expect(parseSettingDraftForSave(intItem, '')).toBe('');

    const probItem = makeSetting({ key: 'send.longGapProbability', kind: { type: 'probability' } });
    expect(parseSettingDraftForSave(probItem, '0.25')).toBe(0.25);

    const endpointItem = makeSetting({ key: 'harness.apiBaseUrl', kind: { type: 'model endpoint' } });
    expect(parseSettingDraftForSave(endpointItem, '')).toBeNull();
    expect(parseSettingDraftForSave(endpointItem, 'https://api.example.com/v1')).toBe(
      'https://api.example.com/v1',
    );

    const loopbackItem = makeSetting({ key: 'voiceTranscription.helper', kind: { type: 'loopback origin', maxChars: 2048 } });
    expect(parseSettingDraftForSave(loopbackItem, '')).toBeNull();
    expect(parseSettingDraftForSave(loopbackItem, 'http://127.0.0.1:9000')).toBe(
      'http://127.0.0.1:9000',
    );
    expect(isSettingDraftDirty(loopbackItem, '')).toBe(false);
    expect(
      isSettingDraftDirty({ ...loopbackItem, value: 'http://127.0.0.1:9000' }, ''),
    ).toBe(true);

    for (const key of [
      'voiceTranscription.enabled',
      'voiceTranscription.emotionEnabled',
      'voiceTranscription.helper',
      'voiceTranscription.maxBytes',
      'voiceTranscription.maxSeconds',
      'voiceTranscription.timeoutMs',
      'socialV2.voice.tts.enabled',
      'socialV2.voice.tts.endpoint',
      'socialV2.voice.tts.maxChars',
      'socialV2.voice.tts.timeoutMs',
      'socialV2.voice.tts.refAudioPath',
      'socialV2.voice.tts.promptText',
      'socialV2.voice.tts.promptLang',
      'socialV2.voice.tts.textLang',
      'socialV2.voice.tts.emotionRefs',
    ]) {
      const localized = localizeSettingItem(makeSetting({ key, label: 'EN', hint: 'EN hint', kind: { type: 'switch' } }));
      expect(localized.label).not.toBe('EN');
      expect(localized.hint).not.toBe('EN hint');
    }

    const sttLocalized = localizeSettingItem(
      makeSetting({ key: 'voiceTranscription.enabled', label: 'EN', hint: 'EN hint', kind: { type: 'switch' } }),
    );
    expect(sttLocalized.hint).toContain('mimic');
    expect(sttLocalized.hint).toContain('chatonly');
    expect(sttLocalized.hint).toContain('closed-agent');

    const idListItem = makeSetting({ key: 'allow.groups', kind: { type: 'id list' } });
    expect(parseSettingDraftForSave(idListItem, '1001, 1002 1003')).toEqual([1001, 1002, 1003]);
    expect(parseSettingDraftForSave(idListItem, '')).toEqual([]);
    expect(parseSettingDraftForSave(idListItem, '1001, 07001')).toEqual([1001, '07001']);

    const convListItem = makeSetting({ key: 'rollout.rustGroups', kind: { type: 'conversation list' } });
    expect(parseSettingDraftForSave(convListItem, 'group:1001, private:2002')).toEqual([
      'group:1001',
      'private:2002',
    ]);

    const ownerItem = makeSetting({ key: 'ownerQQ', kind: { type: 'owner id' } });
    expect(parseSettingDraftForSave(ownerItem, ' 123456 ')).toBe(123456);

    const routeItem = makeSetting({ key: 'harness.routes', kind: { type: 'route list' } });
    expect(parseSettingDraftForSave(routeItem, '[{"id":"a","model":"m"}]')).toEqual([
      { id: 'a', model: 'm' },
    ]);
    expect(() => parseSettingDraftForSave(routeItem, '   ')).toThrow();
    expect(() => parseSettingDraftForSave(routeItem, '[{"id":"a","model":"[REDACTED]"}]')).toThrow();

    const routeTokensItem = makeSetting({
      key: 'harness.contextTokens',
      kind: { type: 'route tokens', min: 1000, max: 2_000_000 },
    });
    expect(parseSettingDraftForSave(routeTokensItem, '{"primary": 64000}')).toEqual({
      primary: 64000,
    });
    expect(() => parseSettingDraftForSave(routeTokensItem, '   ')).toThrow();
    expect(() => parseSettingDraftForSave(routeTokensItem, '{bad json')).toThrow();
    expect(() => parseSettingDraftForSave(routeTokensItem, '[]')).toThrow();
    expect(() => parseSettingDraftForSave(routeTokensItem, 'null')).toThrow();
  });

  it('compares setting values canonically across missing/null/empty and object key order', () => {
    expect(settingValuesEqual(undefined, null)).toBe(true);
    expect(settingValuesEqual('', null)).toBe(true);
    expect(settingValuesEqual('', undefined)).toBe(true);
    expect(settingValuesEqual({ b: 2, a: 1, c: '' }, { a: 1, b: 2, c: null })).toBe(true);
    expect(settingValuesEqual([1, 2], [1, 2])).toBe(true);
    expect(settingValuesEqual([1, 2], [2, 1])).toBe(false);
    expect(settingValuesEqual(0, null)).toBe(false);
    expect(settingValuesEqual(false, null)).toBe(false);
  });

  it('detects dirty state accurately for nullable, numeric, password, id list, and redacted route list drafts', () => {
    const nullableInt = makeSetting({
      key: 'wake.turnHardCapMs',
      kind: { type: 'integer', min: 1, max: 7_200_000 },
      value: null,
      default: null,
    });
    expect(isSettingDraftDirty(nullableInt, undefined)).toBe(false);
    expect(isSettingDraftDirty(nullableInt, '')).toBe(false);
    expect(isSettingDraftDirty(nullableInt, 'abc')).toBe(true);
    expect(isSettingDraftDirty(nullableInt, '5000')).toBe(true);

    const nonNullInt = makeSetting({
      key: 'socialV2.sticker.promptMaxStickers',
      kind: { type: 'integer', min: 1, max: 30 },
      value: 8,
    });
    expect(isSettingDraftDirty(nonNullInt, '8')).toBe(false);
    expect(isSettingDraftDirty(nonNullInt, '')).toBe(true);

    const pwItem = makeSetting({ key: 'harness.apiKey', kind: { type: 'password' } });
    expect(isSettingDraftDirty(pwItem, '')).toBe(false);
    expect(isSettingDraftDirty(pwItem, 'short')).toBe(true);

    const idList = makeSetting({
      key: 'allow.groups',
      kind: { type: 'id list' },
      value: [1001, 1002],
    });
    expect(isSettingDraftDirty(idList, '1001, 1002')).toBe(false);
    expect(isSettingDraftDirty(idList, '1001, 1002, 1003')).toBe(true);

    const redactedRoute = makeSetting({
      key: 'harness.routes',
      kind: { type: 'route list' },
      redacted: true,
      value: [{ id: 'a', model: '[REDACTED]' }],
    });
    expect(isSettingDraftDirty(redactedRoute, '   ')).toBe(false);
    expect(isSettingDraftDirty(redactedRoute, '[{"id":"a","model":"m"}]')).toBe(true);

    const routeTokens = makeSetting({
      key: 'harness.contextTokens',
      kind: { type: 'route tokens', min: 1000, max: 2_000_000 },
      value: { primary: 64000 },
    });
    expect(isSettingDraftDirty(routeTokens, '{"primary": 64000}')).toBe(false);
    expect(isSettingDraftDirty(routeTokens, '{"primary": 128000}')).toBe(true);
    expect(() => isSettingDraftDirty(routeTokens, '{"primary":')).not.toThrow();
    expect(isSettingDraftDirty(routeTokens, '{"primary":')).toBe(true);

    const emotionRefs = makeSetting({
      key: 'socialV2.voice.tts.emotionRefs',
      kind: { type: 'emotion refs' },
      value: { happy: { refAudioPath: 'happy.wav', promptText: '开心' } },
    });
    expect(isSettingDraftDirty(emotionRefs, '{"happy": {"promptText": "开心", "refAudioPath": "happy.wav"}}')).toBe(false);
    expect(isSettingDraftDirty(emotionRefs, '{"happy": {"refAudioPath": "happy.wav", "promptText": "更开心"}}')).toBe(true);
    expect(parseSettingDraftForSave(emotionRefs, '{"happy": {"refAudioPath": "happy.wav", "promptText": "开心"}}')).toEqual({
      happy: { refAudioPath: 'happy.wav', promptText: '开心' },
    });
    expect(() => parseSettingDraftForSave(emotionRefs, '[]')).toThrow();
  });
});

const DraftsProbe: React.FC<{ items: SettingItemView[] }> = ({ items }) => {
  const { drafts, dirtyKeys, validationErrors, hasValidationErrors, setDraft, saveAll } =
    useSettingsDrafts(items, '测试');
  return (
    <div>
      <div data-testid="dirty-count">{dirtyKeys.length}</div>
      <div data-testid="has-errors">{String(hasValidationErrors)}</div>
      <div data-testid="err-msg">{validationErrors['socialV2.sticker.promptMaxStickers'] ?? ''}</div>
      <div data-testid="draft-val">{String(drafts['socialV2.sticker.promptMaxStickers'] ?? '')}</div>
      <button type="button" onClick={() => setDraft('socialV2.sticker.promptMaxStickers', '999')}>
        set-invalid
      </button>
      <button type="button" onClick={() => setDraft('socialV2.sticker.promptMaxStickers', '16')}>
        set-valid
      </button>
      <button type="button" onClick={() => void saveAll()}>
        manual-save
      </button>
      <StickySaveBar />
      <ConfirmModal />
      <ToastHost />
    </div>
  );
};

describe('useSettingsDrafts validation & Ctrl+S guard', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('captures the displayed revision when editing as soon as settings appear', () => {
    vi.stubGlobal('fetch', vi.fn(async () => Response.json({ ok: true })));
    const initial = makeSetting({ key: 'webSearch.mode', value: 'route', editRevision: 'seen',
      kind: { type: 'choice', options: ['route', 'off'] } });
    const observed: (string | undefined)[] = [];
    function FirstEdit({ items }: { items: SettingItemView[] }) {
      const { setDraft, getDraftBaseline } = useSettingsDrafts(items, '测试', { checkLiveBaseline: true });
      React.useLayoutEffect(() => {
        if (!items.length) return;
        setDraft(initial.key, 'off');
        observed.push(getDraftBaseline(initial.key)?.editRevision);
      }, [getDraftBaseline, items, setDraft]);
      return null;
    }
    const view = render(<ConsoleProvider><FirstEdit items={[]} /></ConsoleProvider>);
    view.rerender(<ConsoleProvider><FirstEdit items={[initial]} /></ConsoleProvider>);
    expect(observed).toEqual(['seen']);
  });

  it('disables StickySaveBar Save and blocks Ctrl+S and saveAll while any dirty setting draft is invalid', async () => {
    const savedCalls: Array<{ setting: string; value: unknown }> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return new Response(
            JSON.stringify({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        if (url === '/api/settings/set') {
          const body = JSON.parse(String(init?.body ?? '{}')) as { setting: string; value: unknown };
          savedCalls.push(body);
          return new Response(JSON.stringify({ ok: true, value: body.value }), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          });
        }
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    const items = [
      makeSetting({
        key: 'socialV2.sticker.promptMaxStickers',
        kind: { type: 'integer', min: 1, max: 30 },
        value: 8,
        default: 8,
      }),
    ];

    await act(async () => {
      render(
        <ConsoleProvider>
          <DraftsProbe items={items} />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'set-invalid' }).click();
    });

    expect(screen.getByTestId('dirty-count')).toHaveTextContent('1');
    expect(screen.getByTestId('has-errors')).toHaveTextContent('true');
    expect(screen.getByTestId('err-msg').textContent).not.toBe('');
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();

    // Ctrl+S must NOT submit while invalid
    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });
    // Direct saveAll must also refuse to submit
    await act(async () => {
      screen.getByRole('button', { name: 'manual-save' }).click();
    });
    expect(savedCalls).toEqual([]);

    // Fix draft -> Save enables and Ctrl+S submits parsed number
    await act(async () => {
      screen.getByRole('button', { name: 'set-valid' }).click();
    });
    expect(screen.getByTestId('has-errors')).toHaveTextContent('false');
    expect(screen.getByRole('button', { name: '保存' })).toBeEnabled();

    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });

    await waitFor(() => {
      expect(savedCalls).toEqual([{ setting: 'socialV2.sticker.promptMaxStickers', value: 16 }]);
    });
  });

  it.each(['committed', 'malformed', 'empty receipt'] as const)('confirms a checked route reset (%s)', async outcome => {
    const key = 'harness.routes';
    const proof = 'a'.repeat(64);
    const calls: unknown[] = [];
    vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
      if (input === '/api/auth/status') return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
      if (input === '/api/settings/routes/reset-preview') {
        calls.push(JSON.parse(String(init?.body)));
        return Response.json({
          ok: true, setting: key, routeRevision: outcome === 'malformed' ? '' : proof,
          beforeCount: 2, afterCount: 0, repairInvalidList: false, losesLastModel: true, decisionEffect: 'lost',
        });
      }
      if (input === '/api/settings/reset') {
        calls.push(JSON.parse(String(init?.body)));
        return outcome === 'empty receipt' ? new Response('') :
          Response.json({ ok: true, setting: key, value: null, revision: 2, changed: true });
      }
      return Response.json({ ok: true, settings: [] });
    });
    const items = [makeSetting({ key, kind: { type: 'route list' }, value: [{ id: 'primary', model: 'a' }] })];
    const ResetProbe: React.FC = () => {
      const { handleReset } = useSettingsDrafts(items, '测试');
      return (
        <div>
          <button type="button" onClick={() => handleReset('harness.routes')}>
            reset-routes
          </button>
          <ConfirmModal />
          <ToastHost />
        </div>
      );
    };

    await act(async () => {
      render(
        <ConsoleProvider>
          <ResetProbe />
        </ConsoleProvider>,
      );
    });
    expect(calls).toEqual([]);
    await act(async () => screen.getByRole('button', { name: 'reset-routes' }).click());
    expect(calls).toEqual([{}]);
    if (outcome === 'malformed') {
      expect(screen.queryByRole('dialog')).toBeNull();
      expect(await screen.findByText(/预览返回无效数据/)).toBeInTheDocument();
      return;
    }
    expect(screen.getByRole('dialog')).toHaveTextContent('没有可用的对话模型');
    expect(screen.getByRole('dialog')).toHaveTextContent('决策调用会暂停');
    await act(async () => screen.getByRole('button', { name: '确认恢复' }).click());
    expect(calls).toEqual([{}, { setting: key, confirm: true, expectedRevision: proof }]);
    if (outcome === 'empty receipt') {
      expect(screen.getByRole('alert')).toHaveTextContent('无法确认重置结果');
    } else {
      expect(await screen.findByText(/已重置路由列表/)).toBeInTheDocument();
    }
  });

  it('propagates handleReset HTTP failures to ConfirmModal so inline role="alert" stays visible', async () => {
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
        if (url === '/api/settings/reset') {
          return new Response(JSON.stringify({ ok: false, error: 'reset failed 500' }), {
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

    const items = [
      makeSetting({
        key: 'socialV2.sticker.promptMaxStickers',
        kind: { type: 'integer', min: 1, max: 30 },
        value: 16,
        default: 8,
      }),
    ];

    const ResetProbe: React.FC = () => {
      const { handleReset } = useSettingsDrafts(items, '测试');
      return (
        <div>
          <button type="button" onClick={() => handleReset('socialV2.sticker.promptMaxStickers')}>
            trigger-reset
          </button>
          <ConfirmModal />
        </div>
      );
    };

    await act(async () => {
      render(
        <ConsoleProvider>
          <ResetProbe />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'trigger-reset' }).click();
    });
    await act(async () => {
      screen.getByRole('button', { name: '确认恢复' }).click();
    });

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('reset failed 500');
    expect(screen.getByRole('dialog')).toBeInTheDocument();
  });

  it('guards rapid Ctrl+S presses with an in-flight ref so only one save request runs', async () => {
    let resolveSet!: () => void;
    const setGate = new Promise<void>((res) => {
      resolveSet = res;
    });
    const savedCalls: Array<{ setting: string; value: unknown }> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return new Response(
            JSON.stringify({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        if (url === '/api/settings/set') {
          const body = JSON.parse(String(init?.body ?? '{}')) as { setting: string; value: unknown };
          savedCalls.push(body);
          await setGate;
          return new Response(JSON.stringify({ ok: true, value: body.value }), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          });
        }
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    const items = [
      makeSetting({
        key: 'socialV2.sticker.promptMaxStickers',
        kind: { type: 'integer', min: 1, max: 30 },
        value: 8,
        default: 8,
      }),
    ];

    await act(async () => {
      render(
        <ConsoleProvider>
          <DraftsProbe items={items} />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'set-valid' }).click();
    });

    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });

    expect(savedCalls).toHaveLength(1);
    expect(screen.queryByRole('alert')).toBeNull();

    await act(async () => {
      resolveSet();
    });
  });

  it('propagates confirmed saveAll HTTP failures to ConfirmModal so inline role="alert" stays visible', async () => {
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
        if (url === '/api/settings/set') {
          return new Response(JSON.stringify({ ok: false, error: 'confirm save failed 500' }), {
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

    const items = [
      makeSetting({
        key: 'socialV2.sticker.promptMaxStickers',
        kind: { type: 'integer', min: 1, max: 30 },
        value: 8,
        default: 8,
        confirm: true,
      }),
    ];

    await act(async () => {
      render(
        <ConsoleProvider>
          <DraftsProbe items={items} />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'set-valid' }).click();
    });
    await act(async () => {
      screen.getByRole('button', { name: '保存' }).click();
    });
    await act(async () => {
      screen.getByRole('button', { name: '确认保存' }).click();
    });

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('confirm save failed 500');
    expect(screen.getByRole('dialog')).toBeInTheDocument();
  });
});
