import React from 'react';
import { render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../stores/consoleStore';
import { OverviewPage } from './OverviewPage';
import { BehaviorParamsTab } from './behavior/BehaviorParamsTab';

function installFetchMock(quotaBackoff: Record<string, unknown>, mode = 'mimic') {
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
        payload = { ok: true, pending: [] };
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

describe('participation mode controls', () => {
  afterEach(() => vi.unstubAllGlobals());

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
