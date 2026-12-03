import React from 'react';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../../stores/consoleStore';
import { SpendTab } from './SpendTab';

describe('SpendTab and SpendChart interactions', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/models');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('supports keyboard Enter/Space row activation to load turn details and renders SpendChart and partial-error alert', async () => {
    const turnsCalls: string[] = [];
    let failAttribution = false;

    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url.startsWith('/api/usage/attribution') && failAttribution) {
          return new Response(JSON.stringify({ ok: false, error: 'attribution failed' }), {
            status: 500,
            headers: { 'content-type': 'application/json' },
          });
        }
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url.startsWith('/api/tokens/series')) {
          payload = {
            ok: true,
            symbol: '¥',
            countedSamples: 2,
            totals: { cost: 0.1234, tokens: 1200, turns: 2 },
            buckets: [
              { t: Date.UTC(2026, 5, 1, 10, 0), cost: 0.05, tokens: 500, turns: 1, steps: 2 },
              { t: Date.UTC(2026, 5, 1, 11, 0), cost: 0.0734, tokens: 700, turns: 1, steps: 3 },
            ],
          };
        } else if (url.startsWith('/api/tokens/summary')) {
          payload = {
            ok: true,
            symbol: '¥',
            totals: {
              cost: 0.5,
              attributedCost: 0.4,
              unattributedCost: 0.1,
              cacheHitRate: 0.5,
              avgCostPerTurn: 0.1,
              conversations: 1,
              steps: 5,
            },
            conversations: [
              {
                key: 'group:12345',
                turns: 2,
                steps: 5,
                cost: 0.1234,
                lastAt: Date.UTC(2026, 5, 1, 11, 0),
              },
            ],
          };
        } else if (url.startsWith('/api/tokens/by-provider')) {
          payload = { ok: true, totalSamples: 2, totalCost: 0.1234, providers: [] };
        } else if (url.startsWith('/api/usage/attribution')) {
          payload = { ok: true, days: 1, symbol: '¥' };
        } else if (url.startsWith('/api/tokens/recent')) {
          payload = { ok: true, entries: [] };
        } else if (url.startsWith('/api/tokens/turns')) {
          turnsCalls.push(url);
          payload = {
            ok: true,
            turns: [
              {
                turn: 1,
                sessionId: 'sess-1',
                model: 'gpt-5',
                provider: 'relay',
                steps: 2,
                attempts: 1,
                tier: 'standard',
                cost: 0.05,
                startedAt: Date.UTC(2026, 5, 1, 10, 0),
              },
            ],
          };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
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

    render(
      <ConsoleProvider>
        <SpendTab />
      </ConsoleProvider>,
    );

    expect(await screen.findByRole('img', { name: '花费时间序列柱状图' })).toBeInTheDocument();

    const convCell = await screen.findByText('group:12345');
    const row = convCell.closest('tr');
    expect(row).not.toBeNull();
    expect(row).toHaveAttribute('tabindex', '0');

    fireEvent.keyDown(row!, { key: 'Enter' });

    await waitFor(() => {
      expect(turnsCalls.length).toBe(1);
    });
    expect(await screen.findByText(/gpt-5 \(relay\)/)).toBeInTheDocument();

    failAttribution = true;
    fireEvent.click(screen.getByRole('button', { name: '刷新数据' }));
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('部分统计加载失败');
  });
});
