import { afterEach, describe, expect, it, vi } from 'vitest';
import { changePassword } from './security';
import {
  ApiRequestError,
  DEFAULT_API_TIMEOUT_MS,
  SLOW_API_TIMEOUT_MS,
  apiRequest,
  isSettingWriteLocked,
  resetSettingValue,
  saveSettingValue,
  setUnauthorizedHandler,
  submitFirstRunSetup,
  submitLogout,
  submitPasswordLogin,
} from './client';
import {
  checkDependencies,
  executeBackupRestore,
  optionalTestSend,
  optionalWorkspaceReset,
  previewBackupRestore,
  runTaskNow,
} from './system';
import {
  collectSticker,
  extractSlang,
  fetchStickerImage,
  fetchVoices,
  researchSlang,
  sendVoice,
  syncStickers,
} from './her';

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(typeof body === 'string' ? body : JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  });
}

describe('Unauthorized responses across browser sessions', () => {
  afterEach(() => {
    setUnauthorizedHandler(null);
    vi.unstubAllGlobals();
  });

  it.each([
    ['setup', () => submitFirstRunSetup('fixture', 'fixture')],
    ['login', () => submitPasswordLogin('fixture')],
    ['logout', () => submitLogout()],
    ['rotation', () => changePassword('before', 'after')],
  ] as const)('rejects an old 401 without redirecting the new page after %s', async (_, changeSession) => {
    window.history.replaceState(null, '', '/');
    const redirect = vi.fn();
    setUnauthorizedHandler(redirect);
    const previous = deferred<Response>();
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (path) => {
      if (path === '/api/old') return previous.promise;
      if (path === '/api/auth/change-password') return jsonResponse({ ok: true, sessionRotated: true });
      if (path === '/api/current') return jsonResponse({ ok: false }, 401);
      return jsonResponse({ ok: true });
    }));
    const pending = apiRequest('/api/old');
    await changeSession();
    previous.resolve(jsonResponse({ ok: false }, 401));
    await expect(pending).rejects.toMatchObject({ status: 401 });
    expect(redirect).not.toHaveBeenCalled();
    await expect(apiRequest('/api/current')).rejects.toMatchObject({ status: 401 });
    expect(redirect).toHaveBeenCalledTimes(1);
  });
});

describe('live setting write-lock serialization', () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('serializes concurrent save and reset operations per key while allowing independent keys in parallel', async () => {
    const first = deferred<Response>();
    const second = deferred<Response>();
    const unrelated = deferred<Response>();
    const calls: string[] = [];

    const fetchMock = vi.fn<typeof fetch>((input, init) => {
      const url = typeof input === 'string' ? input : input.toString();
      const body = typeof init?.body === 'string' ? JSON.parse(init.body) : {};
      calls.push(`${url}:${String(body.setting)}`);
      if (body.setting === 'alpha' && url.endsWith('/set')) {
        return first.promise;
      }
      if (body.setting === 'alpha' && url.endsWith('/reset')) {
        return second.promise;
      }
      return unrelated.promise;
    });
    vi.stubGlobal('fetch', fetchMock);

    expect(isSettingWriteLocked('alpha')).toBe(false);
    expect(isSettingWriteLocked('beta')).toBe(false);

    const p1 = saveSettingValue('alpha', 42);
    const p2 = resetSettingValue('alpha', true);
    const p3 = saveSettingValue('beta', 'hello');

    expect(isSettingWriteLocked('alpha')).toBe(true);
    expect(isSettingWriteLocked('beta')).toBe(true);

    // Flush Promise.resolve().catch().then() microtasks for the first queued operations.
    await Promise.resolve();
    await Promise.resolve();
    // Second write for 'alpha' must wait for the first 'alpha' write, while 'beta' starts immediately.
    expect(calls).toEqual(['/api/settings/set:alpha', '/api/settings/set:beta']);

    unrelated.resolve(jsonResponse({ ok: true, value: 'hello' }));
    await p3;
    expect(isSettingWriteLocked('beta')).toBe(false);
    expect(isSettingWriteLocked('alpha')).toBe(true);

    first.resolve(jsonResponse({ ok: true, value: 42 }));
    await p1;

    // Wait microtasks for queued second operation to dispatch its fetch.
    await Promise.resolve();
    await Promise.resolve();
    expect(calls).toEqual([
      '/api/settings/set:alpha',
      '/api/settings/set:beta',
      '/api/settings/reset:alpha',
    ]);
    expect(isSettingWriteLocked('alpha')).toBe(true);

    second.resolve(jsonResponse({ ok: true }));
    await p2;
    expect(isSettingWriteLocked('alpha')).toBe(false);
  });

  it('releases the per-key lock and continues queued writes even after a failure', async () => {
    const first = deferred<Response>();
    const second = deferred<Response>();
    let attempt = 0;

    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(() => {
        attempt += 1;
        return attempt === 1 ? first.promise : second.promise;
      }),
    );

    const p1 = saveSettingValue('gamma', 1);
    const p2 = saveSettingValue('gamma', 2);

    expect(isSettingWriteLocked('gamma')).toBe(true);
    first.resolve(jsonResponse({ ok: false, error: 'validation failed' }, 400));

    await expect(p1).rejects.toThrow('validation failed');
    await Promise.resolve();
    await Promise.resolve();
    expect(attempt).toBe(2);
    expect(isSettingWriteLocked('gamma')).toBe(true);

    second.resolve(jsonResponse({ ok: true, value: 2 }));
    await expect(p2).resolves.toEqual({ ok: true, value: 2 });
    expect(isSettingWriteLocked('gamma')).toBe(false);
  });
});

describe('apiRequest quoteNonIntegerNumbers', () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('quotes exact decimal and scientific tokens without altering integers or JSON strings', async () => {
    const rawBody =
      '{"ok":true,"count":42,"neg":-7,"precise":"0.100","ratio":0.100,"sci":1e-5,"negSci":-2.5E+3,"note":"keep 3.14 and 1e-5 inside strings"}';

    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async () => jsonResponse(rawBody)),
    );

    const parsed = await apiRequest<{
      ok: boolean;
      count: number;
      neg: number;
      precise: string;
      ratio: string;
      sci: string;
      negSci: string;
      note: string;
    }>('/api/test', { quoteNonIntegerNumbers: true });

    expect(parsed).toEqual({
      ok: true,
      count: 42,
      neg: -7,
      precise: '0.100',
      ratio: '0.100',
      sci: '1e-5',
      negSci: '-2.5E+3',
      note: 'keep 3.14 and 1e-5 inside strings',
    });
  });

  it('parses numbers normally when quoteNonIntegerNumbers is omitted', async () => {
    const rawBody = '{"ok":true,"ratio":0.100,"sci":1e-5}';
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async () => jsonResponse(rawBody)),
    );

    const parsed = await apiRequest<{ ok: boolean; ratio: number; sci: number }>('/api/test');
    expect(parsed).toEqual({ ok: true, ratio: 0.1, sci: 1e-5 });
  });
});

function abortablePendingFetch() {
  const signals: AbortSignal[] = [];
  const fetchMock = vi.fn<typeof fetch>((_input, init) => {
    const signal = init?.signal as AbortSignal | undefined;
    if (signal) signals.push(signal);
    return new Promise<Response>((_resolve, reject) => {
      if (!signal) return;
      if (signal.aborted) {
        reject(new DOMException('The operation was aborted.', 'AbortError'));
        return;
      }
      signal.addEventListener('abort', () => {
        reject(new DOMException('The operation was aborted.', 'AbortError'));
      });
    });
  });
  return { fetchMock, signals };
}

describe('apiRequest AbortController timeouts', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('aborts after 15s by default and throws ApiRequestError(408)', async () => {
    vi.useFakeTimers();
    expect(DEFAULT_API_TIMEOUT_MS).toBe(15_000);
    expect(SLOW_API_TIMEOUT_MS).toBe(60_000);

    const { fetchMock, signals } = abortablePendingFetch();
    vi.stubGlobal('fetch', fetchMock);

    const req = apiRequest('/api/status');
    const caught = req.catch((err: unknown) => err);

    await vi.advanceTimersByTimeAsync(14_999);
    expect(signals[0]?.aborted).toBe(false);

    await vi.advanceTimersByTimeAsync(1);
    expect(signals[0]?.aborted).toBe(true);

    const err = await caught;
    expect(err).toBeInstanceOf(ApiRequestError);
    expect(err).toMatchObject({
      status: 408,
      message: '请求超时，请检查本地控制台连接后重试',
      payload: { ok: false, timeout: true, timeoutMs: 15_000 },
    });
  });

  it('honors custom 60s timeoutMs override without aborting at 15s', async () => {
    vi.useFakeTimers();
    const { fetchMock, signals } = abortablePendingFetch();
    vi.stubGlobal('fetch', fetchMock);

    const req = apiRequest('/api/slow', { timeoutMs: SLOW_API_TIMEOUT_MS });
    const caught = req.catch((err: unknown) => err);

    await vi.advanceTimersByTimeAsync(15_000);
    expect(signals[0]?.aborted).toBe(false);

    await vi.advanceTimersByTimeAsync(44_999);
    expect(signals[0]?.aborted).toBe(false);

    await vi.advanceTimersByTimeAsync(1);
    expect(signals[0]?.aborted).toBe(true);

    const err = await caught;
    expect(err).toBeInstanceOf(ApiRequestError);
    expect(err).toMatchObject({
      status: 408,
      message: '请求超时，请检查本地控制台连接后重试',
      payload: { ok: false, timeout: true, timeoutMs: 60_000 },
    });
  });

  it('applies 60s SLOW_API_TIMEOUT_MS to all slow I/O endpoints', async () => {
    vi.useFakeTimers();
    const { fetchMock, signals } = abortablePendingFetch();
    vi.stubGlobal('fetch', fetchMock);

    const calls = [
      checkDependencies(),
      previewBackupRestore('archive.tar.gz', false),
      executeBackupRestore('archive.tar.gz', false, 'CONFIRM'),
      optionalTestSend({ kind: 'private', id: 1, message: 'hi' }),
      optionalWorkspaceReset(),
      runTaskNow('backup'),
      syncStickers(),
      fetchStickerImage('private:1', 's1'),
      collectSticker({ key: 'private:1', messageId: 'm1' }),
      fetchVoices(),
      sendVoice({ target: 'private:1', file: 'a.wav' }),
      researchSlang(['id1']),
      extractSlang('private:1'),
    ];
    const settled = Promise.allSettled(calls);

    await vi.advanceTimersByTimeAsync(15_000);
    expect(signals).toHaveLength(13);
    expect(signals.every((s) => !s.aborted)).toBe(true);

    await vi.advanceTimersByTimeAsync(45_000);
    expect(signals.every((s) => s.aborted)).toBe(true);

    const results = await settled;
    for (const res of results) {
      expect(res.status).toBe('rejected');
      if (res.status === 'rejected') {
        expect(res.reason).toBeInstanceOf(ApiRequestError);
        expect((res.reason as ApiRequestError).status).toBe(408);
        expect((res.reason as ApiRequestError).payload).toMatchObject({
          timeout: true,
          timeoutMs: 60_000,
        });
      }
    }
  });
});
