import { describe, expect, it } from 'vitest';
import type { SettingItemView } from '../api/client';
import {
  formatSettingDefaultPreview,
  validateAddConversationId,
  validateSettingDraft,
} from './settingValidation';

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

describe('validateSettingDraft', () => {
  describe('route list', () => {
    const routeItem = makeSetting({
      key: 'harness.routes',
      kind: { type: 'route list', maxItems: 8 },
      default: null,
    });

    it('accepts valid route list JSON string and parsed array', () => {
      const valid = JSON.stringify([
        {
          id: 'primary',
          model: 'deepseek-v4',
          reasoningEffort: 'high',
          maxOutputTokens: 4096,
          retry429: true,
        },
        { id: 'backup_1.a-b', model: 'glm-4', reasoningEffort: null, maxOutputTokens: null, retry429: null },
      ]);
      expect(validateSettingDraft(routeItem, valid)).toBeNull();
      expect(validateSettingDraft(routeItem, JSON.parse(valid))).toBeNull();
    });

    it('rejects empty string, invalid JSON, non-array, empty array, and >8 routes', () => {
      expect(validateSettingDraft(routeItem, '   ')).not.toBeNull();
      expect(validateSettingDraft(routeItem, '{bad json')).not.toBeNull();
      expect(validateSettingDraft(routeItem, '{"id":"a","model":"m"}')).not.toBeNull();
      expect(validateSettingDraft(routeItem, '[]')).not.toBeNull();
      const nine = Array.from({ length: 9 }, (_, i) => ({ id: `r${i}`, model: 'm' }));
      expect(validateSettingDraft(routeItem, JSON.stringify(nine))).not.toBeNull();
    });

    it('rejects [REDACTED] placeholder anywhere in route list', () => {
      expect(
        validateSettingDraft(routeItem, JSON.stringify([{ id: 'p', model: '[REDACTED]' }])),
      ).not.toBeNull();
      expect(
        validateSettingDraft(routeItem, [{ id: 'p', model: 'm', extra: 'prefix-[REDACTED]' }]),
      ).not.toBeNull();
    });

    it('validates route id, model, duplicate ids, reasoningEffort, maxOutputTokens, and retry429', () => {
      expect(validateSettingDraft(routeItem, [{ id: '', model: 'm' }])).not.toBeNull();
      expect(validateSettingDraft(routeItem, [{ id: 'default', model: 'm' }])).not.toBeNull();
      expect(validateSettingDraft(routeItem, [{ id: 'a b', model: 'm' }])).not.toBeNull();
      expect(validateSettingDraft(routeItem, [{ id: 'x'.repeat(65), model: 'm' }])).not.toBeNull();
      expect(
        validateSettingDraft(routeItem, [
          { id: 'dup', model: 'm1' },
          { id: 'dup', model: 'm2' },
        ]),
      ).not.toBeNull();
      expect(validateSettingDraft(routeItem, [{ id: 'a', model: '   ' }])).not.toBeNull();
      expect(validateSettingDraft(routeItem, [{ id: 'a', model: 'm\u0001' }])).not.toBeNull();
      expect(
        validateSettingDraft(routeItem, [{ id: 'a', model: 'm', reasoningEffort: 'turbo' }]),
      ).not.toBeNull();
      expect(
        validateSettingDraft(routeItem, [{ id: 'a', model: 'm', maxOutputTokens: 0 }]),
      ).not.toBeNull();
      expect(
        validateSettingDraft(routeItem, [{ id: 'a', model: 'm', maxOutputTokens: 1 }]),
      ).toBeNull();
      expect(
        validateSettingDraft(routeItem, [{ id: 'a', model: 'm', maxOutputTokens: 524_289 }]),
      ).not.toBeNull();
      expect(
        validateSettingDraft(routeItem, [{ id: 'a', model: 'm', maxOutputTokens: 524_288 }]),
      ).toBeNull();
      expect(
        validateSettingDraft(routeItem, [{ id: 'a', model: 'm', maxOutputTokens: 393_216 }]),
      ).toBeNull();
      expect(
        validateSettingDraft(routeItem, [{ id: 'a', model: 'm', maxOutputTokens: 1.5 }]),
      ).not.toBeNull();
      expect(
        validateSettingDraft(routeItem, [{ id: 'a', model: 'm', retry429: 'yes' }]),
      ).not.toBeNull();
    });
  });

  describe('integer / number / probability', () => {
    const intItem = makeSetting({
      key: 'socialV2.sticker.promptMaxStickers',
      kind: { type: 'integer', min: 1, max: 30 },
      default: 8,
    });
    const voiceDurItem = makeSetting({
      key: 'socialV2.voice.maxSeconds',
      kind: { type: 'number', min: 5e-324, max: 60 },
      default: 60,
    });
    const probItem = makeSetting({
      key: 'socialV2.proactive.probability',
      kind: { type: 'probability' },
      default: 0.4,
    });

    it('accepts valid integer values and numeric strings within bounds', () => {
      expect(validateSettingDraft(intItem, 1)).toBeNull();
      expect(validateSettingDraft(intItem, 30)).toBeNull();
      expect(validateSettingDraft(intItem, '8')).toBeNull();
    });

    it('rejects NaN, non-numeric strings, floats, empty/null, and out-of-range integers', () => {
      expect(validateSettingDraft(intItem, Number.NaN)).not.toBeNull();
      expect(validateSettingDraft(intItem, 'abc')).not.toBeNull();
      expect(validateSettingDraft(intItem, '')).not.toBeNull();
      expect(validateSettingDraft(intItem, null)).not.toBeNull();
      expect(validateSettingDraft(intItem, 1.5)).not.toBeNull();
      expect(validateSettingDraft(intItem, '1.5')).not.toBeNull();
      expect(validateSettingDraft(intItem, 0)).not.toBeNull();
      expect(validateSettingDraft(intItem, '31')).not.toBeNull();
    });

    it('enforces VoiceNumber strict positive bound and finite numbers', () => {
      expect(validateSettingDraft(voiceDurItem, 0.5)).toBeNull();
      expect(validateSettingDraft(voiceDurItem, '60')).toBeNull();
      expect(validateSettingDraft(voiceDurItem, 0)).not.toBeNull();
      expect(validateSettingDraft(voiceDurItem, '0')).not.toBeNull();
      expect(validateSettingDraft(voiceDurItem, 60.1)).not.toBeNull();
      expect(validateSettingDraft(voiceDurItem, 'Infinity')).not.toBeNull();
    });

    it('defaults probability bounds to [0, 1] when omitted', () => {
      expect(validateSettingDraft(probItem, 0)).toBeNull();
      expect(validateSettingDraft(probItem, '0.4')).toBeNull();
      expect(validateSettingDraft(probItem, 1)).toBeNull();
      expect(validateSettingDraft(probItem, -0.01)).not.toBeNull();
      expect(validateSettingDraft(probItem, '1.01')).not.toBeNull();
      expect(validateSettingDraft(probItem, '')).not.toBeNull();
    });
  });

  describe('model endpoint', () => {
    const endpointItem = makeSetting({
      key: 'harness.apiBaseUrl',
      kind: { type: 'model endpoint', maxChars: 2048 },
      default: null,
    });

    it('allows empty/null and valid https or literal loopback http endpoints', () => {
      expect(validateSettingDraft(endpointItem, '')).toBeNull();
      expect(validateSettingDraft(endpointItem, null)).toBeNull();
      expect(validateSettingDraft(endpointItem, 'https://api.example.com/v1')).toBeNull();
      expect(validateSettingDraft(endpointItem, 'https://api.example.com/compatible-mode/v1/')).toBeNull();
      expect(validateSettingDraft(endpointItem, 'http://127.0.0.1:8317')).toBeNull();
      expect(validateSettingDraft(endpointItem, 'http://[::1]:8317/v1')).toBeNull();
    });

    it('rejects non-loopback http, localhost without IP, missing port, invalid schemes, query/fragment/userinfo/dot-segments, and overlong URLs', () => {
      expect(validateSettingDraft(endpointItem, 'http://api.example.com/v1')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'http://localhost:8317')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'http://127.0.0.1/v1')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'ftp://api.example.com/v1')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, ' https://api.example.com/v1')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'https://user@api.example.com/v1')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'https://api.example.com/v1?x=1')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'https://api.example.com/v1#frag')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'https://api.example.com/../v1')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'https://api.example.com//v1')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'https://api.example.com/%2fv1')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'https://0.0.0.0/v1')).not.toBeNull();
      expect(validateSettingDraft(endpointItem, 'https://api.example.com:0/v1')).not.toBeNull();
      expect(
        validateSettingDraft(endpointItem, `https://api.example.com/${'a'.repeat(2040)}`),
      ).not.toBeNull();
    });
  });

  describe('id list and conversation list', () => {
    const idListItem = makeSetting({
      key: 'allow.groups',
      kind: { type: 'id list', maxItems: 10000 },
      default: [],
    });
    const convListItem = makeSetting({
      key: 'rollout.rustGroups',
      kind: { type: 'conversation list' },
      default: [],
    });

    it('validates id list comma/whitespace-separated positive integers', () => {
      expect(validateSettingDraft(idListItem, '')).toBeNull();
      expect(validateSettingDraft(idListItem, [])).toBeNull();
      expect(validateSettingDraft(idListItem, '12345, 67890\n111')).toBeNull();
      expect(validateSettingDraft(idListItem, '0')).not.toBeNull();
      expect(validateSettingDraft(idListItem, '07001')).not.toBeNull();
      expect(validateSettingDraft(idListItem, '-5')).not.toBeNull();
      expect(validateSettingDraft(idListItem, '123, abc')).not.toBeNull();
      expect(
        validateSettingDraft(idListItem, String(BigInt(Number.MAX_SAFE_INTEGER) + 1n)),
      ).not.toBeNull();
    });

    it('validates conversation list group:<posint> or private:<posint> without duplicates', () => {
      expect(validateSettingDraft(convListItem, '')).toBeNull();
      expect(validateSettingDraft(convListItem, [])).toBeNull();
      expect(validateSettingDraft(convListItem, 'group:123, private:456')).toBeNull();
      expect(validateSettingDraft(convListItem, 'group:0')).not.toBeNull();
      expect(validateSettingDraft(convListItem, 'group:0123')).not.toBeNull();
      expect(validateSettingDraft(convListItem, 'channel:123')).not.toBeNull();
      expect(validateSettingDraft(convListItem, '123')).not.toBeNull();
      expect(validateSettingDraft(convListItem, 'group:123, group:123')).not.toBeNull();
    });
  });

  describe('daily time, text, password, and scalar kinds', () => {
    const dailyTimeItem = makeSetting({
      key: 'memory.digest.time',
      kind: { type: 'daily time' },
      default: '03:00',
    });
    const textItem = makeSetting({
      key: 'prompt.behaviour.notAClerk',
      kind: { type: 'text', maxChars: 10 },
      default: '默认规则',
    });
    const passwordItem = makeSetting({
      key: 'harness.apiKey',
      kind: { type: 'password' },
    });
    const modelIdItem = makeSetting({
      key: 'harness.model',
      kind: { type: 'model id', maxChars: 200 },
      default: null,
    });
    const routeIdItem = makeSetting({
      key: 'harness.firstRoute',
      kind: { type: 'route id', maxChars: 64 },
      default: null,
    });
    const ownerIdItem = makeSetting({
      key: 'ownerQQ',
      kind: { type: 'owner id' },
      default: null,
    });
    const tzItem = makeSetting({
      key: 'time.zone',
      kind: { type: 'time zone' },
      default: 'host',
    });

    it('validates daily time HH:MM and rejects empty or null', () => {
      expect(validateSettingDraft(dailyTimeItem, '')).not.toBeNull();
      expect(validateSettingDraft(dailyTimeItem, null)).not.toBeNull();
      expect(validateSettingDraft(dailyTimeItem, '00:00')).toBeNull();
      expect(validateSettingDraft(dailyTimeItem, '23:59')).toBeNull();
      expect(validateSettingDraft(dailyTimeItem, '24:00')).not.toBeNull();
      expect(validateSettingDraft(dailyTimeItem, '23:60')).not.toBeNull();
      expect(validateSettingDraft(dailyTimeItem, '3:00')).not.toBeNull();
    });

    it('validates text scalar length and control characters', () => {
      expect(validateSettingDraft(textItem, '')).toBeNull();
      expect(validateSettingDraft(textItem, '你好\n世界\t!')).toBeNull();
      expect(validateSettingDraft(textItem, '🐳'.repeat(10))).toBeNull();
      expect(validateSettingDraft(textItem, '🐳'.repeat(11))).not.toBeNull();
      expect(validateSettingDraft(textItem, 'a\rb')).not.toBeNull();
      expect(validateSettingDraft(textItem, 'a\u0000b')).not.toBeNull();
    });

    it('validates string scalar with singleLine true and false', () => {
      const singleLineItem = makeSetting({
        key: 'socialV2.voice.tts.refAudioPath',
        kind: { type: 'string', singleLine: true, maxChars: 24 },
        default: '',
      });
      expect(validateSettingDraft(singleLineItem, 'gpt-sovits/ref.wav')).toBeNull();
      expect(validateSettingDraft(singleLineItem, 'AI')).toBeNull();
      expect(validateSettingDraft(singleLineItem, '')).toBeNull();
      expect(validateSettingDraft(singleLineItem, 123)).not.toBeNull();
      expect(validateSettingDraft(singleLineItem, 'line1\nline2')).not.toBeNull();
      expect(validateSettingDraft(singleLineItem, 'col1\tcol2')).not.toBeNull();
      expect(validateSettingDraft(singleLineItem, 'a\rb')).not.toBeNull();
      expect(validateSettingDraft(singleLineItem, 'a\u0000b')).not.toBeNull();
      expect(validateSettingDraft(singleLineItem, '🐳'.repeat(25))).not.toBeNull();

      const multiLineItem = makeSetting({
        key: 'socialV2.voice.tts.promptText',
        kind: { type: 'string', singleLine: false, maxChars: 24 },
        default: '',
      });
      expect(validateSettingDraft(multiLineItem, 'gpt-sovits/ref.wav')).toBeNull();
      expect(validateSettingDraft(multiLineItem, 'AI')).toBeNull();
      expect(validateSettingDraft(multiLineItem, '你好\n世界\t!')).toBeNull();
      expect(validateSettingDraft(multiLineItem, 'a\rb')).not.toBeNull();
      expect(validateSettingDraft(multiLineItem, 'a\u0000b')).not.toBeNull();
      expect(validateSettingDraft(multiLineItem, '🐳'.repeat(25))).not.toBeNull();
    });

    it('validates password only when non-empty', () => {
      expect(validateSettingDraft(passwordItem, '')).toBeNull();
      expect(validateSettingDraft(passwordItem, 'sk-abcdefgh')).toBeNull();
      expect(validateSettingDraft(passwordItem, 'short')).not.toBeNull();
      expect(validateSettingDraft(passwordItem, 'has space 123')).not.toBeNull();
      expect(validateSettingDraft(passwordItem, '中文密码123456')).not.toBeNull();
      expect(validateSettingDraft(passwordItem, 'x'.repeat(4097))).not.toBeNull();
    });

    it('validates model id, route id, owner id, and time zone', () => {
      expect(validateSettingDraft(modelIdItem, 'deepseek-v4')).toBeNull();
      expect(validateSettingDraft(modelIdItem, '  ')).not.toBeNull();
      expect(validateSettingDraft(routeIdItem, 'A.b_c-9')).toBeNull();
      expect(validateSettingDraft(routeIdItem, 'default')).not.toBeNull();
      expect(validateSettingDraft(routeIdItem, 'a b')).not.toBeNull();
      expect(validateSettingDraft(ownerIdItem, '123456')).toBeNull();
      expect(validateSettingDraft(ownerIdItem, '0123')).not.toBeNull();
      expect(validateSettingDraft(tzItem, 'host')).toBeNull();
      expect(validateSettingDraft(tzItem, 'Asia/Shanghai')).toBeNull();
      expect(validateSettingDraft(tzItem, '../UTC')).not.toBeNull();
      expect(validateSettingDraft(tzItem, 'Etc/Absent')).not.toBeNull();
    });
  });

  describe('loopback origin', () => {
    const loopbackItem = makeSetting({
      key: 'voiceTranscription.helper',
      kind: { type: 'loopback origin', maxChars: 2048 },
      default: null,
    });

    it('accepts unset (null/empty) and bare literal loopback http origins', () => {
      expect(validateSettingDraft(loopbackItem, null)).toBeNull();
      expect(validateSettingDraft(loopbackItem, '')).toBeNull();
      expect(validateSettingDraft(loopbackItem, 'http://127.0.0.1:9000')).toBeNull();
      expect(validateSettingDraft(loopbackItem, 'http://[::1]:9000')).toBeNull();
      expect(validateSettingDraft(loopbackItem, 'http://127.8.9.10:8787')).toBeNull();
    });

    it('rejects hostnames, https, paths, userinfo, query/fragment, missing/zero port, and whitespace', () => {
      for (const bad of [
        'http://localhost:9000',
        'https://127.0.0.1:9000',
        'http://127.0.0.1:9000/',
        'http://127.0.0.1:9000/v1',
        'http://127.0.0.1',
        'http://127.0.0.1:0',
        'http://192.168.1.5:9000',
        'http://user@127.0.0.1:9000',
        'http://127.0.0.1:9000?a=1',
        'http://127.0.0.1:9000#frag',
        ' http://127.0.0.1:9000',
        '   ',
      ]) {
        const err = validateSettingDraft(loopbackItem, bad);
        expect(err).not.toBeNull();
        expect(err).not.toContain('转写');
      }
      const ttsItem = makeSetting({
        key: 'socialV2.voice.tts.endpoint',
        kind: { type: 'loopback origin', maxChars: 2048 },
        default: null,
      });
      const ttsErr = validateSettingDraft(ttsItem, 'http://192.168.1.5:9880');
      expect(ttsErr).toContain('本地服务地址');
      expect(ttsErr).not.toContain('转写');
    });

    it('validates emotion refs map keys, promptText, promptLang, and path confinement', () => {
      const item = makeSetting({
        key: 'socialV2.voice.tts.emotionRefs',
        kind: {
          type: 'emotion refs',
          emotions: ['neutral', 'happy', 'sad', 'angry', 'gentle', 'playful'],
          promptLangs: ['zh', 'en', 'ja', 'yue', 'ko'],
        },
        default: {},
      });
      expect(
        validateSettingDraft(
          item,
          JSON.stringify({
            happy: { refAudioPath: 'happy.wav', promptText: '太好啦', promptLang: 'zh' },
          }),
        ),
      ).toBeNull();
      expect(
        validateSettingDraft(
          item,
          JSON.stringify({ excited: { refAudioPath: 'a.wav', promptText: 'hi' } }),
        ),
      ).toContain('不支持的情绪键');
      expect(
        validateSettingDraft(
          item,
          JSON.stringify({ happy: { refAudioPath: '../a.wav', promptText: 'hi' } }),
        ),
      ).toContain('相对路径');
      expect(
        validateSettingDraft(
          item,
          JSON.stringify({ happy: { refAudioPath: 'ftp://host/a.wav', promptText: 'hi' } }),
        ),
      ).toContain('相对路径');
      expect(
        validateSettingDraft(
          item,
          JSON.stringify({ happy: { refAudioPath: 'a.wav', promptText: '   ' } }),
        ),
      ).toContain('promptText');
    });
  });

  describe('ordered list and password list', () => {
    const orderedItem = makeSetting({
      key: 'webSearch.providerOrder',
      kind: { type: 'ordered list', options: ['deepseek', 'tavily', 'bing'], minItems: 1, maxItems: 3 },
      default: ['deepseek', 'bing'],
    });
    const poolItem = makeSetting({
      key: 'webSearch.apiKeys.tavily',
      kind: { type: 'password list', minItems: 1, maxItems: 32, minBytes: 8, maxBytes: 4096 },
      default: null,
    });

    it('validates ordered list items, uniqueness, and non-empty bounds', () => {
      expect(validateSettingDraft(orderedItem, ['tavily', 'deepseek', 'bing'])).toBeNull();
      expect(validateSettingDraft(orderedItem, ['bing'])).toBeNull();
      expect(validateSettingDraft(orderedItem, [])).not.toBeNull();
      expect(validateSettingDraft(orderedItem, ['tavily', 'tavily'])).not.toBeNull();
      expect(validateSettingDraft(orderedItem, ['unknown'])).not.toBeNull();
      expect(validateSettingDraft(orderedItem, 'tavily')).not.toBeNull();
    });

    it('validates password list keys, uniqueness, byte bounds, and rejects hidden placeholders', () => {
      expect(validateSettingDraft(poolItem, [])).toBeNull();
      expect(validateSettingDraft(poolItem, ['tvly-valid-key-1111', 'tvly-valid-key-2222'])).toBeNull();
      expect(validateSettingDraft(poolItem, [''])).not.toBeNull();
      expect(validateSettingDraft(poolItem, ['short'])).not.toBeNull();
      expect(validateSettingDraft(poolItem, ['(hidden)'])).not.toBeNull();
      expect(validateSettingDraft(poolItem, ['(已隐藏)'])).not.toBeNull();
      expect(validateSettingDraft(poolItem, ['tvly-same-1111', 'tvly-same-1111'])).not.toBeNull();
    });
  });
});

describe('validateAddConversationId', () => {
  it('accepts positive integer QQ/group IDs and rejects invalid values', () => {
    expect(validateAddConversationId('123456')).toBeNull();
    expect(validateAddConversationId(' 987654 ')).toBeNull();
    expect(validateAddConversationId('')).not.toBeNull();
    expect(validateAddConversationId('   ')).not.toBeNull();
    expect(validateAddConversationId('0')).not.toBeNull();
    expect(validateAddConversationId('0123')).not.toBeNull();
    expect(validateAddConversationId('-123')).not.toBeNull();
    expect(validateAddConversationId('abc')).not.toBeNull();
    expect(validateAddConversationId('group:123')).not.toBeNull();
  });
});

describe('formatSettingDefaultPreview', () => {
  it('never reveals defaults for password or redacted settings', () => {
    expect(
      formatSettingDefaultPreview(
        makeSetting({ key: 'harness.apiKey', kind: { type: 'password' }, default: 'secret-val' }),
      ),
    ).toBeNull();
    expect(
      formatSettingDefaultPreview(
        makeSetting({ key: 'webSearch.apiKeys.tavily', kind: { type: 'password list' }, default: ['sk-secret'] }),
      ),
    ).toBeNull();
    expect(
      formatSettingDefaultPreview(
        makeSetting({
          key: 'harness.routes',
          kind: { type: 'route list' },
          redacted: true,
          default: [{ id: 'a', model: 'm' }],
        }),
      ),
    ).toBeNull();
    expect(
      formatSettingDefaultPreview(makeSetting({ key: 'x', kind: { type: 'integer' } })),
    ).toBeNull();
  });

  it('formats non-secret defaults clearly', () => {
    expect(
      formatSettingDefaultPreview(
        makeSetting({ key: 'harness.model', kind: { type: 'model id' }, default: null }),
      ),
    ).toBe('（未配置 / 跟随系统默认）');
    expect(
      formatSettingDefaultPreview(
        makeSetting({ key: 'send.burstEnabled', kind: { type: 'switch' }, default: true }),
      ),
    ).toBe('开启');
    expect(
      formatSettingDefaultPreview(
        makeSetting({ key: 'send.burstEnabled', kind: { type: 'switch' }, default: false }),
      ),
    ).toBe('关闭');
    expect(
      formatSettingDefaultPreview(
        makeSetting({ key: 'socialV2.sticker.promptMaxStickers', kind: { type: 'integer' }, default: 8 }),
      ),
    ).toBe('8');
    expect(
      formatSettingDefaultPreview(
        makeSetting({ key: 'allow.groups', kind: { type: 'id list' }, default: [] }),
      ),
    ).toBe('（空列表 []）');
    expect(
      formatSettingDefaultPreview(
        makeSetting({ key: 'allow.groups', kind: { type: 'id list' }, default: [1001, 1002] }),
      ),
    ).toBe('1001, 1002');
    expect(
      formatSettingDefaultPreview(
        makeSetting({ key: 'prompt.mode.chat', kind: { type: 'text' }, default: '' }),
      ),
    ).toBe('（空文本）');
  });
});
