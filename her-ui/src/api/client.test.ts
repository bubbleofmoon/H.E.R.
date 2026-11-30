import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  apiRequest,
  isSettingWriteLocked,
  resetSettingValue,
  saveSettingValue,
} from './client';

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
