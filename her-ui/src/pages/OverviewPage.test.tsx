import React from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider, useConsole } from '../stores/consoleStore';
import { OverviewPage } from './OverviewPage';
import { SchedulePage } from './SchedulePage';
import { BehaviorParamsTab } from './behavior/BehaviorParamsTab';

import { markSessionChanged } from '../api/client';
function installFetchMock(quotaBackoff: Record<string, unknown>, mode = 'mimic', gatewayReady = true) {
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>(async (input) => {
      const url = typeof input === 'string' ? input : input.toString();
      let payload: Record<string, unknown> = { ok: true };
      if (url === '/api/auth/status') {
        payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
      } else if (url === '/api/status') {
        payload = {
          ok: true,
          mode,
          role: '小鲸鱼',
          roleMode: 'active',
          socialV2Paused: false,
          activity: '',
          snowluma: {
            connected: true,
            ready: gatewayReady,
            accountOnline: true,
            good: true,
            goodSource: 'ws',
            goodError: null,
            lastPacketAgoMs: 100,
            lastPacketKind: 'meta_event',
            silent: false,
            degraded: false,
            hint: null,
          },
          quotaBackoff,
        };
      } else if (url === '/api/pending') {
        payload = { ok: true, pending: [], sources: ALL_SOURCES };
      } else if (url.startsWith('/api/tokens/series')) {
        payload = { ok: true, currency: 'CNY', symbol: '¥', totals: { cost: 0, tokens: 0, turns: 0, steps: 0 } };
      } else if (url.startsWith('/api/tokens/summary')) {
        payload = {
          ok: true,
          currency: 'CNY',
          symbol: '¥',
          totals: { cost: 0, turns: 0, steps: 0, conversations: 0, totalTokens: 0, cacheHitRate: 0, avgCostPerTurn: 0 },
        };
      } else if (url === '/api/turns') {
        payload = { ok: true, pausedCount: 0, paused: [] };
      } else if (url === '/api/inbound/gaps') {
        payload = { ok: true, unresolvedGapCount: 0, unresolvedGaps: [] };
      } else if (url === '/api/socialV2/states') {
        payload = { ok: true, conversations: [] };
      } else if (url === '/api/settings') {
        payload = { ok: true, settings: [] };
      } else if (url === '/api/qq/login') {
        payload = { ok: true, state: 'ready' };
      }
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    }),
  );
}

function Probe() {
  const { statusPhase, globalMode } = useConsole();
  return <output data-testid="accepted">{statusPhase} {globalMode}</output>;
}

describe('independent pause and silent controls', () => {
  afterEach(() => vi.unstubAllGlobals());

  function SwitchFeedback() {
    const { toasts } = useConsole();
    return <output data-testid="switch-feedback">{toasts.map(t => t.message).join(' ')}</output>;
  }

  function install(override: (url: string, init: RequestInit | undefined, base: typeof fetch) => Response | Promise<Response>) {
    installFetchMock({ active: false });
    const base = globalThis.fetch;
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      return override(url, init, base);
    }));
  }
  const renderConsole = () => render(<ConsoleProvider><OverviewPage /><BehaviorParamsTab /><SwitchFeedback /></ConsoleProvider>);

  it('uses a verified activity read for pause when status is unavailable', async () => {
    install(async (url, init, base) => {
      if (url === '/api/status') {
        return Response.json({ ok: false, error: 'status unavailable' }, { status: 503 });
      }
      if (url === '/api/socialV2/activity') {
        return Response.json({ ok: true, paused: true });
      }
      return base(url, init);
    });
    renderConsole();
    const silent = screen.getByRole('switch', { name: '全局静默模式' });
    const pause = screen.getByRole('switch', { name: '暂停二代仿真调度' });

    await waitFor(() => expect(pause).toHaveAttribute('aria-checked', 'true'));
    expect(pause).toBeEnabled();
    expect(silent).toBeDisabled();
    expect(screen.getByRole('switch', { name: '暂停社交调度' })).toBeEnabled();
    expect(screen.getByRole('switch', { name: '暂停社交调度' })).toHaveAttribute('aria-checked', 'true');
    expect(screen.getByLabelText('全局参与模式')).toBeDisabled();
  });

  it('keeps pause usable with a null role mode and verifies a stored 503 failure without replay', async () => {
    let stored = false;
    let reads = 0;
    const posts: Record<string, unknown>[] = [];

    install(async (url, init, base) => {
      if (url === '/api/status') {
        const response = await base(url, init);
        return Response.json({ ...(await response.json()), roleMode: null, socialV2Paused: null });
      }
      if (url === '/api/socialV2/activity') {
        if (init?.method === 'POST') {
          const body = JSON.parse(String(init.body ?? '{}')) as Record<string, unknown>;
          posts.push(body);
          stored = body.paused === true;
          return Response.json({ ok: false, error: '下游提醒失败' }, { status: 503 });
        }
        reads += 1;
        return Response.json({ ok: true, paused: stored });
      }
      return base(url, init);
    });
    renderConsole();
    const pause = screen.getByRole('switch', { name: '暂停二代仿真调度' });

    await waitFor(() => expect(pause).toBeEnabled());
    expect(pause).toHaveAttribute('aria-checked', 'false');
    const before = reads;

    fireEvent.click(pause);
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0]).toEqual({ paused: true, expected: false });

    await waitFor(() => expect(reads).toBeGreaterThan(before));
    await waitFor(() => expect(pause).toHaveAttribute('aria-checked', 'true'));
    await waitFor(() =>
      expect(screen.getByTestId('switch-feedback')).toHaveTextContent(/下游提醒失败|提醒.*失败/),
    );
    expect(posts).toHaveLength(1);
  });

  it('guards silent mode with the current expected value and reads back on a stale 409', async () => {
    let roleMode: 'active' | 'silent' = 'active';
    let reads = 0;
    const posts: Record<string, unknown>[] = [];

    install(async (url, init, base) => {
      if (url === '/api/status') {
        reads += 1;
        const response = await base(url, init);
        return Response.json({ ...(await response.json()), roleMode });
      }
      if (url === '/api/role-mode') {
        if (init?.method === 'POST') {
          const body = JSON.parse(String(init.body ?? '{}')) as Record<string, unknown>;
          posts.push(body);
          roleMode = 'silent';
          return Response.json({ ok: false, error: '角色模式已变更' }, { status: 409 });
        }
        reads += 1;
        return Response.json({ ok: true, roleMode });
      }
      if (url === '/api/socialV2/activity') {
        return Response.json({ ok: true, paused: false });
      }
      return base(url, init);
    });
    renderConsole();
    const silent = screen.getByRole('switch', { name: '全局静默模式' });

    await waitFor(() => expect(silent).toBeEnabled());
    expect(silent).toHaveAttribute('aria-checked', 'false');
    const before = reads;

    fireEvent.click(silent);
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0]).toEqual({ mode: 'silent', expected: 'active' });

    await waitFor(() => expect(reads).toBeGreaterThan(before));
    await waitFor(() => expect(silent).toHaveAttribute('aria-checked', 'true'));
    await waitFor(() =>
      expect(screen.getByTestId('switch-feedback')).toHaveTextContent(/已.*变更/),
    );
    expect(posts).toHaveLength(1);
  });

  it('shares one in-flight write across pages and drops its result after a session change', async () => {
    const pending: ((response: Response) => void)[] = [];
    install((url, init, base) => {
      if (url === '/api/socialV2/activity' && init?.method === 'POST') {
        return new Promise<Response>(resolve => pending.push(resolve));
      }
      return base(url, init);
    });
    renderConsole();
    const overview = screen.getByRole('switch', { name: '暂停二代仿真调度' });
    await waitFor(() => expect(overview).toBeEnabled());
    fireEvent.click(overview);
    await waitFor(() => expect(pending).toHaveLength(1));
    const behavior = screen.getByRole('switch', { name: '暂停社交调度' });
    expect(behavior).toBeDisabled();
    fireEvent.click(behavior);
    await act(async () => {
      markSessionChanged();
      pending[0](Response.json({ ok: true, paused: true }));
    });
    expect(pending).toHaveLength(1);
    expect(screen.getByTestId('switch-feedback')).toBeEmptyDOMElement();
    expect(overview).not.toHaveAttribute('aria-checked', 'true');
  });

  it('discards a delayed pause fallback from a previous session', async () => {
    let finish!: (response: Response) => void;
    install((url, init, base) => {
      if (url === '/api/status') return Response.json({ ok: false }, { status: 503 });
      if (url === '/api/socialV2/activity') return new Promise<Response>(resolve => { finish = resolve; });
      return base(url, init);
    });
    renderConsole();
    await waitFor(() => expect(finish).toBeDefined());
    await act(async () => {
      markSessionChanged();
      finish(Response.json({ ok: true, paused: true }));
    });
    expect(screen.getByRole('switch', { name: '暂停社交调度' })).toBeDisabled();
  });
});

describe('participation mode controls', () => {
  afterEach(() => vi.unstubAllGlobals());

  function installModeMock(initial: { mode: string; closedAgentPreset: string }) {
    installFetchMock({ active: false }, initial.mode);
    const base = globalThis.fetch;
    const state = { ...initial };
    let reads = 0;
    const posts: { body: Record<string, unknown>; resolve: (r: Response) => void; reject: (e: unknown) => void }[] = [];
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      if (url === '/api/status') {
        reads += 1;
        return Response.json({ ...(await (await base(input, init)).json()), ...state });
      }
      if (url === '/api/mode' && init?.method === 'POST') {
        const body = JSON.parse(String(init.body ?? '{}'));
        return new Promise<Response>((resolve, reject) => posts.push({ body, resolve, reject }));
      }
      return base(input, init);
    }));
    const mount = () => {
      render(<ConsoleProvider><Probe /><QueueProbe /><OverviewPage /><BehaviorParamsTab /></ConsoleProvider>);
      const overview = () => screen.getByLabelText('管理员代理预设') as HTMLInputElement;
      const behavior = () => screen.getByLabelText('closed-agent 预设') as HTMLInputElement;
      const saveBehavior = () => screen.getByRole('button', { name: /应用运行模式|应用中/ }) as HTMLButtonElement;
      return {
        overview, behavior, saveBehavior, reads: () => reads,
        overviewMode: screen.getByLabelText('全局参与模式'),
        submitOverview: () => fireEvent.click(screen.getByRole('button', { name: '切换参与模式' })),
        submitBehavior: () => fireEvent.click(saveBehavior()),
      };
    };
    return { state, posts, mount };
  }

  it.each([false, true])('hides stale questions while verifying a saved preset (replacement %s)', async replace => {
    const { state, posts, mount } = installModeMock({ mode: 'closed-agent', closedAgentPreset: 'saved' });
    const item = question();
    const modeFetch = globalThis.fetch;
    const heldPending: Array<(response: Response) => void> = [];
    let pendingReads = 0;
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      if (String(input) !== '/api/pending') return modeFetch(input, init);
      if (++pendingReads === 1) return Response.json({ ok: true, pending: [item], sources: ALL_SOURCES });
      return new Promise<Response>(resolve => heldPending.push(resolve));
    }));
    const ui = mount();
    await waitFor(() => {
      expect(ui.overviewMode).toHaveValue('closed-agent');
      expect(ui.behavior()).toHaveValue('saved');
      expect(screen.getByLabelText(REPLY_LABEL)).toBeInTheDocument();
    });

    fireEvent.change(screen.getByLabelText(REPLY_LABEL), { target: { value: 'keep my draft' } });
    fireEvent.change(ui.behavior(), { target: { value: 'next' } });
    expect(ui.saveBehavior()).toBeEnabled();
    ui.submitBehavior();
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0].body).toEqual({
      mode: 'closed-agent',
      closedAgentPreset: 'next',
      expected: { mode: 'closed-agent', closedAgentPreset: 'saved' },
    });

    state.closedAgentPreset = 'next';
    const before = ui.reads();
    await act(async () => {
      posts[0].resolve(Response.json({ ok: true, ...state }));
    });
    await waitFor(() => {
      expect(ui.reads()).toBeGreaterThan(before);
      expect(heldPending).toHaveLength(1);
    });

    expect(screen.queryByLabelText(REPLY_LABEL)).toBeNull();
    const fresh = replace ? question({ requestId: 'new-lease' }) : item;
    await act(async () => {
      heldPending[0](Response.json({ ok: true, pending: [fresh], sources: ALL_SOURCES }));
    });

    await waitFor(() => {
      const restored = screen.getByLabelText(REPLY_LABEL) as HTMLInputElement;
      expect(restored).toBeEnabled();
      expect(restored).toHaveValue(replace ? '' : 'keep my draft');
    });
  });

  it('serializes saves and preserves newer drafts', async () => {
    const { state, posts, mount } = installModeMock({ mode: 'closed-agent', closedAgentPreset: 'saved' });
    const ui = mount();
    await waitFor(() => expect(ui.overviewMode).toHaveValue('closed-agent'));
    expect(ui.overview()).toHaveValue('saved');
    expect(ui.behavior()).toHaveValue('saved');
    fireEvent.change(ui.overview(), { target: { value: '' } });
    expect(ui.behavior()).toHaveValue('saved');
    fireEvent.change(ui.behavior(), { target: { value: 'unsaved' } });
    expect(ui.saveBehavior()).toBeEnabled();
    const before = ui.reads();
    ui.submitOverview();
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0].body).toEqual({ mode: 'closed-agent', closedAgentPreset: '', expected: { mode: 'closed-agent', closedAgentPreset: 'saved' } });
    expect(ui.saveBehavior()).toBeDisabled();
    expect(ui.overview()).toBeEnabled();
    fireEvent.change(ui.overview(), { target: { value: 'newer' } });
    expect(ui.overview()).toHaveValue('newer');
    state.closedAgentPreset = '';
    await act(async () => { posts[0].resolve(Response.json({ ok: true, ...state })); });
    await waitFor(() => expect(ui.reads()).toBeGreaterThan(before));
    expect(ui.overview()).toHaveValue('newer');
    expect(ui.behavior()).toHaveValue('unsaved');
    expect(ui.saveBehavior()).toBeDisabled();
    ui.submitOverview();
    await waitFor(() => expect(posts).toHaveLength(2));
    expect(posts[1].body).toEqual({ mode: 'closed-agent', closedAgentPreset: 'newer', expected: { ...state } });
    state.closedAgentPreset = 'newer';
    await act(async () => { posts[1].resolve(Response.json({ ok: true, ...state })); });
  });

  it('keeps a controlled preset edit while trimming only at submission', async () => {
    const { mount } = installModeMock({ mode: 'closed-agent', closedAgentPreset: 'saved' });
    const ui = mount();
    await waitFor(() => expect(ui.behavior()).toHaveValue('saved'));
    fireEvent.change(ui.behavior(), { target: { value: 'saved ' } });
    expect(ui.behavior()).toHaveValue('saved ');
    fireEvent.change(ui.behavior(), { target: { value: 'saved 2' } });
    expect(ui.behavior()).toHaveValue('saved 2');
  });

  it('preserves a trailing space typed while the earlier preset save is pending', async () => {
    const { state, posts, mount } = installModeMock({ mode: 'closed-agent', closedAgentPreset: 'saved' });
    const ui = mount();
    await waitFor(() => expect(ui.behavior()).toHaveValue('saved'));
    fireEvent.change(ui.behavior(), { target: { value: 'submitted' } });
    ui.submitBehavior();
    await waitFor(() => expect(posts).toHaveLength(1));

    fireEvent.change(ui.behavior(), { target: { value: 'submitted ' } });
    const before = ui.reads();
    state.closedAgentPreset = 'submitted';
    await act(async () => { posts[0].resolve(Response.json({ ok: true, ...state })); });
    await waitFor(() => expect(ui.reads()).toBeGreaterThan(before));
    expect(ui.behavior()).toHaveValue('submitted ');
  });

  it('releases a superseded mode write lock while its response is still pending', async () => {
    const { state, posts, mount } = installModeMock({ mode: 'closed-agent', closedAgentPreset: 'saved' });
    const ui = mount();
    await waitFor(() => expect(ui.behavior()).toHaveValue('saved'));
    fireEvent.change(ui.behavior(), { target: { value: 'superseded' } });
    ui.submitBehavior();
    await waitFor(() => expect(posts).toHaveLength(1));

    act(() => markSessionChanged());
    fireEvent.click(screen.getByRole('button', { name: 'reload queue' }));
    await waitFor(() => expect(screen.getByTestId('queue-count')).toHaveTextContent('0'));
    await waitFor(() => expect(ui.behavior()).toBeEnabled());
    fireEvent.change(ui.behavior(), { target: { value: 'replacement' } });
    ui.submitBehavior();
    await waitFor(() => expect(posts).toHaveLength(2));
    expect(ui.saveBehavior()).toBeDisabled();

    await act(async () => {
      posts[0].resolve(Response.json({ ok: true, mode: 'closed-agent', closedAgentPreset: 'superseded' }));
    });
    expect(ui.saveBehavior()).toBeDisabled();
    state.closedAgentPreset = 'replacement';
    await act(async () => { posts[1].resolve(Response.json({ ok: true, ...state })); });
    await waitFor(() => expect(ui.behavior()).toHaveValue('replacement'));
  });

  it.each(['lost', 'truncated'])('resolves a %s reply via exact readback without duplicate POST', async kind => {
    const { state, posts, mount } = installModeMock({ mode: 'closed-agent', closedAgentPreset: '' });
    const ui = mount();
    await waitFor(() => expect(ui.overviewMode).toHaveValue('closed-agent'));
    fireEvent.change(ui.behavior(), { target: { value: 'applied' } });
    ui.submitBehavior();
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0].body).toEqual({ mode: 'closed-agent', closedAgentPreset: 'applied', expected: { mode: 'closed-agent', closedAgentPreset: '' } });
    const before = ui.reads();
    state.closedAgentPreset = 'applied';
    await act(async () => {
      if (kind === 'lost') posts[0].reject(new TypeError('network lost'));
      else posts[0].resolve(new Response('{', { status: 200 }));
    });
    await waitFor(() => expect(ui.reads()).toBeGreaterThan(before));
    await screen.findByText('已重新读取并确认参与模式。');
    expect(ui.saveBehavior()).toBeDisabled();
    expect(ui.behavior()).toHaveValue('applied');
    expect(posts).toHaveLength(1);
  });

  it('keeps draft and refuses auto-retry on 409 conflict', async () => {
    const { state, posts, mount } = installModeMock({ mode: 'closed-agent', closedAgentPreset: 'saved' });
    const ui = mount();
    await waitFor(() => expect(ui.overviewMode).toHaveValue('closed-agent'));
    fireEvent.change(ui.behavior(), { target: { value: 'mine' } });
    ui.submitBehavior();
    await waitFor(() => expect(posts).toHaveLength(1));
    const before = ui.reads();
    state.closedAgentPreset = 'theirs';
    await act(async () => { posts[0].resolve(Response.json({ ok: false }, { status: 409 })); });
    await waitFor(() => expect(ui.reads()).toBeGreaterThan(before));
    await waitFor(() => expect(ui.saveBehavior()).toBeDisabled());
    expect(ui.behavior()).toHaveValue('mine');
    expect(posts).toHaveLength(1);
  });

  it('keeps keyboard priority and submits the original alias pair only once', async () => {
    const { state, posts, mount } = installModeMock({ mode: 'simulation', closedAgentPreset: 'hidden' });
    const ui = mount();
    await waitFor(() => expect(ui.overviewMode).toHaveValue('mimic'));
    fireEvent.change(ui.overviewMode, { target: { value: 'chatonly' } });
    const save = () => fireEvent.keyDown(window, { key: 's', ctrlKey: true });
    fireEvent.keyDown(window, { key: 'k', ctrlKey: true });
    save();
    expect(posts).toHaveLength(0);
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(ui.overviewMode).toHaveValue('chatonly');
    save();
    save();
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0].body).toEqual({ mode: 'chatonly', expected: { mode: 'mimic', closedAgentPreset: 'hidden' } });
    state.mode = 'chatonly';
    await act(async () => { posts[0].resolve(Response.json({ ok: true, ...state })); });
    expect(posts).toHaveLength(1);
  });

  it('uses a newer poll that overtakes verification without losing later typing', async () => {
    const { state, posts, mount } = installModeMock({ mode: 'closed-agent', closedAgentPreset: 'before' });
    const ui = mount();
    await waitFor(() => expect(ui.overview()).toHaveValue('before'));
    fireEvent.change(ui.overview(), { target: { value: 'submitted' } });
    ui.submitOverview();
    await waitFor(() => expect(posts).toHaveLength(1));
    fireEvent.change(ui.overview(), { target: { value: 'keep typing' } });
    const fetchMode = globalThis.fetch;
    let finish!: (response: Response) => void;
    vi.stubGlobal('fetch', vi.fn<typeof fetch>((input, init) => {
      if (String(input) === '/api/status' && !finish) return new Promise<Response>(resolve => { finish = resolve; });
      return fetchMode(input, init);
    }));
    state.closedAgentPreset = 'submitted';
    await act(async () => posts[0].resolve(Response.json({ ok: true, ...state })));
    await waitFor(() => expect(finish).toBeDefined());
    fireEvent.click(screen.getByText('reload queue'));
    await waitFor(() => expect(ui.behavior()).toHaveValue('submitted'));
    await act(async () => finish(Response.json({ mode: 'mimic', closedAgentPreset: '' })));
    await screen.findByText('参与模式已保存。');
    expect(ui.overview()).toHaveValue('keep typing');
    ui.submitOverview();
    await waitFor(() => expect(posts).toHaveLength(2));
    expect(posts[1].body).toEqual({ mode: 'closed-agent', closedAgentPreset: 'keep typing', expected: { ...state } });
    state.closedAgentPreset = 'keep typing';
    await act(async () => posts[1].resolve(Response.json({ ok: true, ...state })));
  });


  it('does not revive a status observation after the session is replaced', async () => {
    installFetchMock({ active: false });
    const base = globalThis.fetch;
    let release!: (response: Response) => void;
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      if (String(input) === '/api/status') return new Promise<Response>(resolve => { release = resolve; });
      return base(input, init);
    }));
    render(<ConsoleProvider><Probe /></ConsoleProvider>);
    await waitFor(() => expect(release).toBeDefined());
    act(() => markSessionChanged());
    await act(async () => release(Response.json({ mode: 'closed-agent', socialV2Paused: true })));
    expect(screen.getByTestId('accepted')).toHaveTextContent('loading —');
  });

  it('keeps the published gateway verdict independent from connection, quota and simulation pause', async () => {
    installFetchMock({ active: false }, 'chatonly', false);
    render(<ConsoleProvider><OverviewPage /></ConsoleProvider>);
    expect(await screen.findByText('QQ 网关已连接，尚未就绪')).toBeVisible();
    expect(screen.getByText('配额正常')).toBeVisible();
    expect(screen.getByText('运行中')).toBeVisible();
    expect(screen.getByLabelText('全局参与模式')).toHaveValue('chatonly');
  });

  it('distinguishes unavailable monitoring values from confirmed zeroes and recovers on refresh', async () => {
    installFetchMock({ active: false });
    const base = globalThis.fetch;
    let offline = false;
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      if (offline && (url === '/api/turns' || url.startsWith('/api/tokens/summary'))) {
        return Response.json({ ok: false }, { status: 503 });
      }
      return base(input, init);
    }));
    render(<ConsoleProvider><OverviewPage /></ConsoleProvider>);
    expect(await screen.findByText('暂停轮次 0 · 入站缺口 0')).toBeVisible();
    const refresh = screen.getByRole('button', { name: '立即刷新' });
    offline = true;
    fireEvent.click(refresh);
    await screen.findByText(/部分监控数据读取失败.*累计花费.*轮次状态/);
    expect(screen.getByText('暂停轮次 — · 入站缺口 0')).toBeVisible();
    expect(screen.getByText('累计总花费：—')).toBeVisible();
    expect(screen.getByText('¥0.0000')).toBeVisible();
    offline = false;
    fireEvent.click(refresh);
    expect(await screen.findByText('暂停轮次 0 · 入站缺口 0')).toBeVisible();
    expect(screen.getByText('累计总花费：¥0.0000')).toBeVisible();
  });

  it('shares one accepted observation across both views and drops superseded replies', async () => {
    installFetchMock({ active: false });
    const base = globalThis.fetch;
    const results: Array<(response: Response) => void> = [];
    const writes: string[] = [];
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      if (init?.method === 'POST') writes.push(String(input));
      if (String(input) === '/api/status') return new Promise<Response>(resolve => results.push(resolve));
      return base(input, init);
    }));
    render(
      <ConsoleProvider>
        <Probe />
        <OverviewPage />
        <BehaviorParamsTab />
      </ConsoleProvider>,
    );
    const respond = async (call: number, mode: string, code = 200) => {
      await act(async () => {
        results[call](Response.json({
          ok: code === 200, mode, roleMode: 'silent', socialV2Paused: false, activity: '',
        }, { status: code }));
      });
    };
    await waitFor(() => expect(results.length).toBeGreaterThan(0));
    expect(results).toHaveLength(1);
    const overview = screen.getByLabelText('全局参与模式');
    const behavior = screen.getByLabelText('选择运行模式');
    expect(overview).toBeDisabled();
    expect(behavior).toBeDisabled();
    await respond(0, 'chat');
    expect(screen.getByTestId('accepted')).toHaveTextContent('ready chatonly');
    expect(overview).toHaveValue('chatonly');
    expect(behavior).toHaveValue('chatonly');
    fireEvent.click(screen.getByText('立即刷新'));
    fireEvent.click(screen.getByText('刷新状态'));
    await waitFor(() => expect(results).toHaveLength(3));
    await respond(2, 'closed-agent');
    await respond(1, 'mimic');
    expect(screen.getByTestId('accepted')).toHaveTextContent('ready closed-agent');
    expect(overview).toHaveValue('closed-agent');
    expect(behavior).toHaveValue('closed-agent');
    fireEvent.click(screen.getByText('立即刷新'));
    await waitFor(() => expect(results).toHaveLength(4));
    await respond(3, 'mimic', 503);
    expect(screen.getByTestId('accepted')).toHaveTextContent('stale closed-agent');
    expect(screen.getByText('切换参与模式')).toBeDisabled();
    expect(screen.getByText('应用运行模式')).toBeDisabled();
    fireEvent.click(screen.getByText('刷新状态'));
    await waitFor(() => expect(results).toHaveLength(5));
    await respond(4, 'chatonly');
    expect(screen.getByTestId('accepted')).toHaveTextContent('ready chatonly');
    expect(writes).toEqual([]);
  });

  it.each([
    ['', 'unavailable', '—'],
    ['future-mode', 'ready', 'future-mode'],
  ])('never submits an unverified or unsupported mode %s', async (incoming, phase, mode) => {
    installFetchMock({ active: false }, incoming);
    render(<ConsoleProvider><Probe /><OverviewPage /><BehaviorParamsTab /></ConsoleProvider>);
    await waitFor(() => expect(screen.getByTestId('accepted')).toHaveTextContent(phase + ' ' + mode));
    expect(screen.getByLabelText('全局参与模式')).toBeDisabled();
    expect(screen.getByLabelText('选择运行模式')).toBeDisabled();
    expect(screen.getByText('切换参与模式')).toBeDisabled();
    expect(screen.getByText('应用运行模式')).toBeDisabled();
  });

  it.each([
    ['chat', 'chatonly'],
    ['reserved2', 'mimic'],
    ['simulation', 'mimic'],
    ['closed-agent', 'closed-agent'],
  ])('shows %s status as %s in both selectors', async (incoming, canonical) => {
    installFetchMock({ active: false }, incoming);
    render(
      <ConsoleProvider>
        <OverviewPage />
        <BehaviorParamsTab />
      </ConsoleProvider>,
    );
    await waitFor(() => {
      for (const label of ['全局参与模式', '选择运行模式']) {
        const select = screen.getByLabelText<HTMLSelectElement>(label);
        expect(select).toBeEnabled();
        expect(select).toHaveValue(canonical);
        expect(Array.from(select.options, (option) => option.value)).toEqual(['mimic', 'chatonly', 'closed-agent']);
      }
    });
  });
});

const EMPTY_PENDING = '暂无待处理审批或提问';
const CONFIRMED_PENDING = {
  kind: 'approval',
  key: 'group:42',
  requestId: 'remapp-a',
  toolName: 'reminder_create',
  target: 'group:42',
  message: 'fixture-apple',
} as const;
const ALL_SOURCES = { interactions: true, reminders: true };
const REPLY_LABEL = '输入要回复给 QQ 的自定义文本';
const question = (over: Record<string, unknown> = {}) => ({
  kind: 'question', key: 'group:42', sessionId: 'sess-a', requestId: 'req-a',
  expiresAt: Date.now() + 60_000,
  questions: [{ id: 'q1', question: '今天吃什么？', options: [{ label: '面' }] }], ...over,
});

function QueueProbe() {
  const { pendingCount, refreshLiveData, toasts } = useConsole();
  return (
    <div>
      <output data-testid="queue-count">{pendingCount === null ? 'unknown' : pendingCount}</output>
      <button type="button" onClick={() => void refreshLiveData()}>reload queue</button>
      {toasts.map(toast => <span key={toast.id}>{toast.message}</span>)}
    </div>
  );
}

describe('retired participation mode repair', () => {
  afterEach(() => vi.unstubAllGlobals());
  const retired = { ok: false, error: 'reserved retired', retiredMode: true };

  function RepairProbe() {
    const { statusPhase, globalMode, confirmRequest, closeConfirm, toasts } = useConsole();
    return <>
      <output data-testid="repair-status">{statusPhase} {globalMode} {toasts.at(-1)?.message}</output>
      {confirmRequest && <>
        <button onClick={() => { void confirmRequest.onConfirm(); closeConfirm(); }}>确认修复</button>
        <button onClick={closeConfirm}>取消修复</button>
      </>}
    </>;
  }

  function mount(status: number, body: unknown, result?: 'lost' | 'stale' | 'success') {
    installFetchMock({ active: false });
    const base = globalThis.fetch;
    const posts: unknown[] = [];
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      if (String(input) === '/api/status') {
        if (posts.length) return Response.json({ mode: result === 'stale' ? 'chatonly' : 'mimic', closedAgentPreset: 'kept' });
        if (!status) throw new TypeError('status unavailable');
        return Response.json(body, { status });
      }
      if (String(input) === '/api/mode' && init?.method === 'POST') {
        posts.push(JSON.parse(String(init.body)));
        if (result === 'lost') throw new TypeError('connection lost');
        if (result === 'stale') return Response.json({ ok: false }, { status: 409 });
        return Response.json({ ok: true, mode: 'mimic', closedAgentPreset: 'kept' });
      }
      return base(input, init);
    }));
    render(<ConsoleProvider><RepairProbe /><BehaviorParamsTab /></ConsoleProvider>);
    return posts;
  }

  it.each([
    [500, { ok: false, error: 'reserved retired' }],
    [500, { ok: false, details: { retiredMode: true } }],
    [500, { ...retired, ok: true }],
    [503, retired],
    [200, { mode: 'mimic', retiredMode: true }],
    [0, null],
  ] as const)('never offers repair without a verified condition (%s)', async (status, body) => {
    mount(status, body);
    await waitFor(() => expect(screen.getByTestId('repair-status')).not.toHaveTextContent('loading'));
    expect(screen.queryByLabelText('替代参与模式')).toBeNull();
  });

  it.each(['lost', 'stale', 'success'] as const)('requires confirmation and reads back once without replay after %s', async result => {
    const posts = mount(500, retired, result);
    const select = await screen.findByLabelText('替代参与模式') as HTMLSelectElement;
    const repair = screen.getByRole('button', { name: '修复参与模式' });
    expect(repair).toBeDisabled();
    expect(Array.from(select.options, item => item.value).sort()).toEqual(['', 'chatonly', 'closed-agent', 'mimic']);
    fireEvent.change(select, { target: { value: 'mimic' } });
    fireEvent.click(repair);
    fireEvent.click(await screen.findByText('取消修复'));
    expect(posts).toHaveLength(0);
    fireEvent.click(repair);
    fireEvent.click(await screen.findByText('确认修复'));
    await waitFor(() => expect(screen.getByTestId('repair-status')).toHaveTextContent(
      result === 'stale' ? /ready chatonly.*变更/ : /ready mimic.*(?:保存|修复|确认)/,
    ));
    expect(posts).toEqual([{ mode: 'mimic', expected: { retired: true } }]);
    expect(screen.queryByLabelText('替代参与模式')).toBeNull();
  });
});

describe('pending queue source health', () => {
  afterEach(() => vi.unstubAllGlobals());

  it('keeps a submitted approval disabled and settled across a stale Schedule remount', async () => {
    let releasePost!: () => void;
    const postGate = new Promise<void>(resolve => { releasePost = resolve; });
    let approved = false;
    const posts: string[] = [];
    let scheduleReads = 0;
    const approval = { id: 'approval:remapp-a', kind: 'reminderApproval', creator: 'her', conversation: 'group:42',
      nextRunAt: Date.UTC(2026, 5, 1, 10, 0), repeat: '一次', action: '群内待审批提醒', status: 'pending',
      createdAt: Date.UTC(2026, 5, 1, 8, 5), lastResult: null, actions: ['approve', 'deny'] };

    installFetchMock({ active: false });
    const base = globalThis.fetch;
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const url = typeof input === 'string' ? input : input.toString();
      const method = (init?.method ?? 'GET').toUpperCase();
      if (method === 'POST') { posts.push(url); await postGate; return Response.json({ ok: true }); }
      if (url === '/api/schedule/tasks') return Response.json({ ok: true, tasks: [], legacy: [] });
      if (url === '/api/schedule') {
        scheduleReads += 1;
        if (scheduleReads >= 3) return new Response('refresh failed', { status: 500 });
        return Response.json({ ok: true, entries: [approval], timeZone: { name: 'UTC', offsetSeconds: 0, label: 'UTC' } });
      }
      if (url.startsWith('/api/pending')) return Response.json({ ok: true, pending: approved ? [] : [CONFIRMED_PENDING], sources: ALL_SOURCES });
      return base(input, init);
    }));

    function Harness() {
      const [shown, setShown] = React.useState(true);
      return <>
        <button type="button" onClick={() => setShown(shownNow => !shownNow)}>toggle schedule</button>
        {shown && <SchedulePage />}
      </>;
    }

    const approveName = '批准';
    render(<ConsoleProvider><Harness /><QueueProbe /></ConsoleProvider>);
    fireEvent.click(await screen.findByRole('button', { name: approveName }));
    await waitFor(() => expect(posts).toEqual(['/api/schedule/approval:remapp-a/approve']));

    fireEvent.click(screen.getByRole('button', { name: 'toggle schedule' }));
    await waitFor(() => expect(screen.queryByRole('button', { name: approveName })).not.toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'toggle schedule' }));
    expect(await screen.findByRole('button', { name: approveName })).toBeDisabled();

    approved = true;
    await act(async () => releasePost());
    await waitFor(() => expect(screen.queryByRole('button', { name: approveName })).not.toBeInTheDocument());
    await waitFor(() => expect(scheduleReads).toBe(2));
    await waitFor(() => expect(screen.getByTestId('queue-count')).toHaveTextContent('0'));
    expect(posts).toEqual(['/api/schedule/approval:remapp-a/approve']);
  });

  it('warns when pending refresh fails after a settled Schedule approval', async () => {
    let releasePost!: () => void;
    let approved = false;
    const postGate = new Promise<void>(resolve => { releasePost = resolve; });
    const posts: string[] = [];
    let postPendingReads = 0;
    let resolveFirstPending!: (response: Response) => void;
    const approval = { id: 'approval:remapp-warn', kind: 'reminderApproval', creator: 'her', conversation: 'group:42',
      nextRunAt: Date.UTC(2026, 5, 1, 10, 0), repeat: '一次', action: '群内待审批提醒', status: 'pending',
      createdAt: Date.UTC(2026, 5, 1, 8, 5), lastResult: null, actions: ['approve', 'deny'] };
    installFetchMock({ active: false });
    const base = globalThis.fetch;
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const url = typeof input === 'string' ? input : input.toString();
      const method = (init?.method ?? 'GET').toUpperCase();
      if (method === 'POST') {
        posts.push(url);
        await postGate;
        approved = true;
        return Response.json({ ok: true });
      }
      if (url === '/api/schedule/tasks') return Response.json({ ok: true, tasks: [], legacy: [] });
      if (url === '/api/schedule') {
        return Response.json({ ok: true, entries: [approval], timeZone: { name: 'UTC', offsetSeconds: 0, label: 'UTC' } });
      }
      if (url.startsWith('/api/pending')) {
        if (!approved) return Response.json({ ok: true, pending: [], sources: ALL_SOURCES });
        postPendingReads += 1;
        if (postPendingReads === 1) {
          return new Promise<Response>(resolve => { resolveFirstPending = resolve; });
        }
        return Response.json({ ok: true, pending: [], sources: ALL_SOURCES });
      }
      return base(input, init);
    }));

    render(<ConsoleProvider><SchedulePage /><QueueProbe /></ConsoleProvider>);
    fireEvent.click(await screen.findByRole('button', { name: '批准' }));
    await waitFor(() => expect(posts).toEqual(['/api/schedule/approval:remapp-warn/approve']));
    await act(async () => releasePost());
    await waitFor(() => expect(resolveFirstPending).toBeDefined());
    await act(async () => {
      resolveFirstPending(Response.json({ ok: false, error: 'pending unavailable' }, { status: 503 }));
    });
    await screen.findByText('审批已处理，待办未能完整刷新，请刷新总览。');
    expect(postPendingReads).toBe(1);
    expect(posts).toHaveLength(1);
  });

  it('keeps every settled reminder hidden when stale Schedule reads still return both', async () => {
    const posts: string[] = [];
    let scheduleReads = 0;
    const approval = (id: string, action: string) => ({ id, kind: 'reminderApproval', creator: 'her',
      conversation: 'group:42', nextRunAt: Date.UTC(2026, 5, 1, 10, 0), repeat: '一次', action,
      status: 'pending', createdAt: Date.UTC(2026, 5, 1, 8, 5), lastResult: null, actions: ['approve', 'deny'] });
    const entries = [approval('approval:remapp-a', '待审批提醒 A'), approval('approval:remapp-b', '待审批提醒 B')];
    installFetchMock({ active: false });
    const base = globalThis.fetch;
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const url = typeof input === 'string' ? input : input.toString();
      if ((init?.method ?? 'GET').toUpperCase() === 'POST') {
        posts.push(url);
        return Response.json({ ok: true });
      }
      if (url === '/api/schedule/tasks') return Response.json({ ok: true, tasks: [], legacy: [] });
      if (url === '/api/schedule') {
        scheduleReads += 1;
        return scheduleReads === 1
          ? Response.json({ ok: true, entries, timeZone: { name: 'UTC', offsetSeconds: 0, label: 'UTC' } })
          : Response.json({ ok: false, error: 'schedule unavailable' }, { status: 503 });
      }
      if (url.startsWith('/api/pending')) return Response.json({ ok: true, pending: [], sources: ALL_SOURCES });
      return base(input, init);
    }));

    render(<ConsoleProvider><SchedulePage /><QueueProbe /></ConsoleProvider>);
    const approve = () => screen.queryAllByRole('button', { name: '批准' });
    await waitFor(() => expect(approve()).toHaveLength(2));
    fireEvent.click(approve()[0]);
    await waitFor(() => expect(posts).toHaveLength(1));
    await waitFor(() => expect(approve()).toHaveLength(1));
    fireEvent.click(approve()[0]);
    await waitFor(() => expect(posts).toHaveLength(2));
    await waitFor(() => expect(approve()).toHaveLength(0));
    expect(scheduleReads).toBe(1);
  });

  it('publishes status and clears a settled row despite unrelated stalled reads', async () => {
    installFetchMock({ active: false });
    const base = globalThis.fetch;
    const held = new Promise<Response>(() => {});
    let changed = false;
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      if (url === '/api/pending') {
        return Response.json({ ok: true, pending: changed ? [] : [CONFIRMED_PENDING], sources: ALL_SOURCES });
      }
      if (changed && url === '/api/status') throw new TypeError('status unavailable');
      if (changed && (url === '/api/releases' || url === '/api/socialV2/activity')) return held;
      return base(input, init);
    }));
    render(<ConsoleProvider><Probe /><QueueProbe /></ConsoleProvider>);
    const count = screen.getByTestId('queue-count');
    const status = screen.getByTestId('accepted');
    await waitFor(() => expect(count).toHaveTextContent('1'));
    expect(status).toHaveTextContent('ready');
    changed = true;
    fireEvent.click(screen.getByText('reload queue'));
    fireEvent.click(screen.getByText('reload queue'));
    await waitFor(() => expect(count).toHaveTextContent('0'));
    expect(status).toHaveTextContent('stale');
  });

  it('publishes one verified queue and no raw errors across partial, failed and recovered reads', async () => {
    installFetchMock({ active: false });
    const base = globalThis.fetch;
    const reads: Array<(response: Response) => void> = [];
    const writes: string[] = [];
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      if (String(input) === '/api/pending') return new Promise<Response>(resolve => reads.push(resolve));
      if (init?.method === 'POST') writes.push(String(input));
      return base(input, init);
    }));
    render(<ConsoleProvider><OverviewPage /><QueueProbe /></ConsoleProvider>);
    const count = screen.getByTestId('queue-count');
    const reload = () => fireEvent.click(screen.getByText('reload queue'));
    const answer = (index: number, response: Response) => act(async () => reads[index](response));
    const verified = (pending: unknown[], sources = ALL_SOURCES) => Response.json({ ok: true, pending, sources });
    await waitFor(() => expect(reads.length).toBeGreaterThan(0));
    expect(reads).toHaveLength(1);
    expect(screen.queryByText(EMPTY_PENDING)).toBeNull();
    await answer(0, verified([CONFIRMED_PENDING], { interactions: false, reminders: true }));
    expect(count).toHaveTextContent('unknown');
    expect(screen.getByText(CONFIRMED_PENDING.message)).toBeVisible();
    expect(screen.getByText(/管理员交互暂不可用/)).toBeVisible();
    reload();
    reload();
    await answer(2, Response.json({ ok: false, error: 'private details' }, { status: 503 }));
    await answer(1, verified([CONFIRMED_PENDING]));
    expect(count).toHaveTextContent('unknown');
    expect(screen.queryByText(/fixture-apple|private details/)).toBeNull();
    expect(screen.queryByText(EMPTY_PENDING)).toBeNull();
    reload();
    await answer(3, verified([], { reminders: false, interactions: true }));
    expect(screen.getByText(/提醒审批暂不可用/)).toBeVisible();
    expect(screen.queryByText(EMPTY_PENDING)).toBeNull();
    reload();
    await answer(4, verified([CONFIRMED_PENDING]));
    expect(count).toHaveTextContent('1');
    reload();
    reload();
    await answer(6, verified([]));
    await answer(5, verified([CONFIRMED_PENDING]));
    expect(count).toHaveTextContent('0');
    expect(screen.getByText(EMPTY_PENDING)).toBeVisible();
    expect(screen.queryByText(CONFIRMED_PENDING.message)).toBeNull();
    reload();
    act(() => markSessionChanged());
    await answer(7, verified([CONFIRMED_PENDING]));
    expect(count).toHaveTextContent('unknown');
    expect(screen.queryByText(CONFIRMED_PENDING.message)).toBeNull();
    expect(reads).toHaveLength(8);
    expect(writes).toEqual([]);
  });
});

describe('pending question reply drafts', () => {
  const openQueue = async () => {
    installFetchMock({ active: false });
    const base = globalThis.fetch;
    const reads: Array<(response: Response) => void> = [], writes: string[] = [];
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      if (url === '/api/pending') return new Promise<Response>(resolve => reads.push(resolve));
      if ((init?.method ?? 'GET') !== 'GET') writes.push(`${init?.method} ${url}`);
      return base(input, init);
    }));
    const view = render(<ConsoleProvider><OverviewPage /><QueueProbe /></ConsoleProvider>);
    await waitFor(() => expect(reads).toHaveLength(1));
    const answer = (index: number, pending: unknown[], sources = ALL_SOURCES) =>
      act(async () => { reads[index](Response.json({ ok: true, pending, sources })); });
    const reload = () => fireEvent.click(screen.getByText('reload queue'));
    const type = (value: string, index = 0) => fireEvent.change(screen.getAllByLabelText(REPLY_LABEL)[index], { target: { value } });
    const values = () => screen.queryAllByLabelText(REPLY_LABEL).map(box => (box as HTMLInputElement).value);
    return { reads, writes, answer, reload, type, values, view };
  };
  afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals(); });
  it('scopes identical-question drafts by key, session and requestId through reorder', async () => {
    const h = await openQueue();
    const scoped = (key: string, sessionId: string) => question({ key, sessionId, requestId: 'req-shared' });
    const a = scoped('group:1', 's1'), b = scoped('group:1', 's2'), c = scoped('group:2', 's1');
    await h.answer(0, [a, b, c]);
    h.type('A'); h.type('B', 1); h.type('C', 2);
    h.reload();
    await h.answer(1, [c, a, b]);
    expect(h.values()).toEqual(['C', 'A', 'B']);
  });
  it('keeps drafts through unverified interactions and deletes them on settlement', async () => {
    const h = await openQueue();
    const item = question();
    await h.answer(0, [item]);
    h.type('keep');
    h.reload();
    await h.answer(1, [], { interactions: false, reminders: true });
    expect(h.values()).toEqual([]);
    h.reload();
    await h.answer(2, [item]);
    expect(h.values()).toEqual(['keep']);
    h.reload();
    await h.answer(3, [], { interactions: true, reminders: false });
    expect(h.values()).toEqual([]);
    h.reload();
    await h.answer(4, [item]);
    expect(h.values()).toEqual(['']);
  });
  it('deletes drafts on replacement and expiry without resurrecting them', async () => {
    const h = await openQueue();
    const first = question({ requestId: 'req-1' });
    await h.answer(0, [first]);
    h.type('old');
    h.reload();
    await h.answer(1, [question({ requestId: 'req-2' })]);
    expect(h.values()).toEqual(['']);
    h.reload();
    await h.answer(2, [first]);
    expect(h.values()).toEqual(['']);
    vi.useFakeTimers();
    const expiring = question({ requestId: 'req-exp', expiresAt: Date.now() + 4_000 });
    h.reload();
    await h.answer(3, [expiring]);
    h.type('short-lived');
    act(() => { vi.advanceTimersByTime(4_001); });
    expect(h.values()).toEqual([]);
    expect(screen.queryByText('复制答复「面」')).toBeNull();
    expect(screen.getByTestId('queue-count')).toHaveTextContent('0');
    h.reload();
    await h.answer(4, [question({ requestId: 'req-exp', expiresAt: Date.now() + 60_000 })]);
    expect(h.values()).toEqual(['']);
  });
  it('clears drafts on session change, unmount and out-of-order refreshes', async () => {
    const h = await openQueue();
    const item = question({ requestId: 'req-live' });
    await h.answer(0, [item]);
    h.type('live');
    h.reload(); h.reload();
    await h.answer(2, [], { interactions: true, reminders: false });
    await h.answer(1, [item]);
    expect(h.values()).toEqual([]);
    h.reload();
    await h.answer(3, [item]);
    expect(h.values()).toEqual(['']);
    h.type('again');
    h.reload();
    act(() => markSessionChanged());
    await h.answer(4, [item]);
    expect(h.values()).toEqual([]);
    h.reload();
    await h.answer(5, [item]);
    expect(h.values()).toEqual(['']);
    h.type('mounted');
    h.view.unmount();
    render(<ConsoleProvider><OverviewPage /><QueueProbe /></ConsoleProvider>);
    await waitFor(() => expect(h.reads).toHaveLength(7));
    await h.answer(6, [item]);
    expect(h.values()).toEqual(['']);
  });
  it('never accepts a question from an unavailable interaction source', async () => {
    const h = await openQueue();
    await h.answer(0, [question({ toolName: 'reminder_create' })], { interactions: false, reminders: true });
    expect(h.values()).toEqual([]);
    expect(screen.queryByText('复制答复「面」')).toBeNull();
  });
  it('retires hidden drafts even when the interaction source is down at expiry', async () => {
    const h = await openQueue();
    vi.useFakeTimers();
    const item = question({ expiresAt: Date.now() + 4_000 });
    await h.answer(0, [item]);
    h.type('temporary');
    h.reload();
    await h.answer(1, [], { interactions: false, reminders: true });
    act(() => { vi.advanceTimersByTime(4_001); });
    h.reload();
    await h.answer(2, [question()]);
    expect(h.values()).toEqual(['']);
  });
  it('does not key or retain drafts for missing or malformed requestIds', async () => {
    const h = await openQueue();
    const bad = [question({ requestId: undefined }), question({ key: 'group:2', requestId: '  ' }), question({ key: 'group:3', requestId: 42 })];
    await h.answer(0, bad);
    expect(h.values()).toEqual([]);
  });
  it('does not suggest sending a reply when the question changes during clipboard access', async () => {
    let finish!: () => void;
    const writeText = vi.fn(() => new Promise<void>(resolve => { finish = resolve; }));
    vi.stubGlobal('navigator', Object.create(window.navigator, { clipboard: { value: { writeText } } }));
    const h = await openQueue();
    await h.answer(0, [question()]);
    fireEvent.click(screen.getByRole('button', { name: '复制答复「面」' }));
    expect(writeText).toHaveBeenCalledWith('面');
    h.reload();
    await h.answer(1, [question({ requestId: 'new' })]);
    await act(async () => finish());
    expect(screen.queryByText('已复制答复，请在 QQ 私聊中发送。')).toBeNull();
    expect(screen.getByText('待办已变化，请勿发送刚复制的内容。')).toBeVisible();
    expect(h.writes).toEqual([]);
  });
  it('reports clipboard success and rejection without POSTing actions', async () => {
    const writeText = vi.fn<Clipboard['writeText']>().mockResolvedValueOnce(undefined).mockRejectedValueOnce(new Error('denied'));
    vi.stubGlobal('navigator', Object.create(window.navigator, { clipboard: { value: { writeText } } }));
    const h = await openQueue();
    await h.answer(0, [question()]);
    h.type('reply');
    fireEvent.click(screen.getByRole('button', { name: '复制回复' }));
    await waitFor(() => expect(screen.getByText('已复制答复，请在 QQ 私聊中发送。')).toBeVisible());
    fireEvent.click(screen.getByRole('button', { name: '复制回复' }));
    await waitFor(() => expect(screen.getByText('无法访问剪贴板，请手动复制答复。')).toBeVisible());
    expect(writeText).toHaveBeenCalledTimes(2);
    expect(writeText).toHaveBeenCalledWith('reply');
    expect(h.values()).toEqual(['reply']);
    expect(h.writes).toEqual([]);
  });
});

describe('OverviewPage quota backoff surfacing', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('renders active quota backoff banner with remaining time, pools, daily cap, and zero inline styles', async () => {
    installFetchMock({
      active: true,
      dailyCapExceeded: true,
      untilMs: 1_790_000_600_000,
      remainingSecs: 540,
      pools: [
        {
          poolKey: 'http://127.0.0.1:18080/v1#openai',
          untilMs: 1_790_000_600_000,
          remainingSecs: 540,
          hits: 2,
          reason: '429',
        },
      ],
      dailyTokensToday: 1200,
      dailyTokensCap: 1000,
      sleepMultiplier: 3,
    });

    const { container } = render(
      <ConsoleProvider>
        <OverviewPage />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(screen.getAllByText(/配额退避中/).length).toBeGreaterThanOrEqual(2);
    });
    const banner = screen.getByRole('alert');
    expect(banner.textContent).toContain('剩余退避 540s');
    expect(banner.textContent).toContain('1200 / 1000');
    expect(banner.textContent).toContain('3x');
    expect(banner.textContent).toContain('http://127.0.0.1:18080/v1#openai');
    expect(container.querySelector('[style]')).toBeNull();
  });

  it('renders healthy quota backoff status badge when inactive', async () => {
    installFetchMock({
      active: false,
      dailyCapExceeded: false,
      untilMs: null,
      remainingSecs: 0,
      pools: [],
      dailyTokensToday: 50,
      dailyTokensCap: 0,
      sleepMultiplier: 3,
    });

    render(
      <ConsoleProvider>
        <OverviewPage />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('配额正常')).toBeTruthy();
    });
  });
});
