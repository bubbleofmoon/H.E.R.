import React from 'react';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ReconnectBanner } from '../components/Primitives';
import { WorkbenchLayout } from '../layouts/WorkbenchLayout';
import { ConsoleProvider } from './consoleStore';

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  });
}

describe('ReconnectBanner and ConsoleProvider live-poll lifecycle', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/settings');
    Object.defineProperty(document, 'hidden', { configurable: true, value: false });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('does not show banner on 1 failed poll, shows on 2 consecutive failures, ignores 401, auto-clears on recovery, and supports manual Retry', async () => {
    vi.useFakeTimers();

    let liveMode: 'ok' | 'fail' | '401' | 'partial-ok' = 'ok';
    let livePollBatches = 0;
    let statusCalls = 0;

    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url.startsWith('/api/auth/status')) {
          return jsonResponse({
            ok: true,
            passwordSet: true,
            authenticated: true,
            authKind: 'browser',
          });
        }
        if (url.startsWith('/api/status')) {
          statusCalls += 1;
          livePollBatches += 1;
        }
        if (liveMode === 'fail') {
          throw new TypeError('Failed to fetch');
        }
        if (liveMode === '401') {
          return jsonResponse({ ok: false, error: '未登录' }, 401);
        }
        if (liveMode === 'partial-ok') {
          if (url.startsWith('/api/status')) {
            return jsonResponse({ ok: true, mode: 'reserved2', socialV2Paused: false });
          }
          throw new TypeError('Failed to fetch');
        }
        if (url.startsWith('/api/status')) {
          return jsonResponse({ ok: true, mode: 'reserved2', socialV2Paused: false });
        }
        if (url.startsWith('/api/pending')) {
          return jsonResponse({ ok: true, pending: [] });
        }
        if (url.startsWith('/api/settings')) {
          return jsonResponse({ ok: true, settings: [] });
        }
        if (url.startsWith('/api/socialV2/states')) {
          return jsonResponse({ ok: true, conversations: [] });
        }
        if (url.startsWith('/api/qq/login')) {
          return jsonResponse({ ok: true, state: 'logged-in', processes: [] });
        }
        if (url.startsWith('/api/releases')) {
          return jsonResponse({ ok: true, available: null });
        }
        return jsonResponse({ ok: true });
      }),
    );

    render(
      <ConsoleProvider>
        <WorkbenchLayout>
          <div>settings-route</div>
        </WorkbenchLayout>
      </ConsoleProvider>,
    );

    // Flush initial auth + live poll.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(statusCalls).toBe(1);
    expect(screen.queryByRole('button', { name: '立即重试' })).not.toBeInTheDocument();

    // 1st failed poll after 15s -> banner must NOT appear yet.
    liveMode = 'fail';
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(statusCalls).toBe(2);
    expect(screen.queryByRole('button', { name: '立即重试' })).not.toBeInTheDocument();

    // 2nd consecutive failed poll after another 15s -> banner appears with role="status".
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(statusCalls).toBe(3);
    const retryBtn = screen.getByRole('button', { name: '立即重试' });
    const statusBanner = retryBtn.closest('[role="status"]');
    expect(statusBanner).not.toBeNull();

    // Subsequent poll with partial success (1 of 6 fulfills) -> auto-clears banner.
    liveMode = 'partial-ok';
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(statusCalls).toBe(4);
    expect(screen.queryByRole('button', { name: '立即重试' })).not.toBeInTheDocument();

    // Trigger 2 consecutive failures again so banner re-appears.
    liveMode = 'fail';
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(screen.getByRole('button', { name: '立即重试' })).toBeInTheDocument();

    // Manual Retry button triggers refreshLiveData() and clears banner on success.
    liveMode = 'ok';
    const beforeRetryCalls = livePollBatches;
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '立即重试' }));
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(livePollBatches).toBe(beforeRetryCalls + 1);
    expect(screen.queryByRole('button', { name: '立即重试' })).not.toBeInTheDocument();

    // HTTP 401 must NOT trigger ReconnectBanner (even after 2+ polls).
    liveMode = '401';
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(screen.queryByRole('button', { name: '立即重试' })).not.toBeInTheDocument();
  });

  it('does not show ReconnectBanner when 401 happens repeatedly on live polls without auth redirect', async () => {
    vi.useFakeTimers();

    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url.startsWith('/api/auth/status')) {
          return jsonResponse({
            ok: true,
            passwordSet: true,
            authenticated: true,
            authKind: 'browser',
          });
        }
        return jsonResponse({ ok: false, error: '未登录' }, 401);
      }),
    );

    render(
      <ConsoleProvider>
        <ReconnectBanner />
      </ConsoleProvider>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
      await vi.advanceTimersByTimeAsync(15_000);
      await vi.advanceTimersByTimeAsync(15_000);
    });

    expect(screen.queryByRole('button', { name: '立即重试' })).not.toBeInTheDocument();
  });
});
