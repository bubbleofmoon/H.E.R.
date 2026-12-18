import { afterEach, expect, it, vi } from 'vitest';

// The embedded page runs in jsdom's own window, outside the Vitest globals.
declare const jsdom: { window: Window };
const originalFetch = jsdom.window.fetch;

afterEach(() => {
  document.body.replaceChildren();
  window.history.replaceState(null, '', '/');
  jsdom.window.fetch = originalFetch;
});

it('renders marker events, unknown usage and measured zero through the end of a turn', async () => {
  const events = [
    { kind: 'search_granted', payload: null },
    { kind: 'search_possible_charge', payload: null },
    { kind: 'search_uncertain', payload: null },
    { kind: 'search', payload: { mode: 'native', status: 'unknown', possibleCharge: true } },
    { kind: 'model_receipt', payload: { usage: { total: null, state: 'unavailable' } } },
    { kind: 'model_receipt', payload: { usage: { total: 106, state: 'reported' } } },
    { kind: 'assistant', payload: { usage: { tokens: 0, cost: 0, currency: 'USD' } } },
    { kind: 'assistant', payload: { usage: { tokens: 7, cost: null, state: 'partial' } } },
    { kind: 'model_receipt', payload: { usage: { total: 12, state: 'contradictory' } } },
    { kind: 'model_receipt', payload: { usage: { input: 0, output: 0, total: null, state: 'reported' } } },
    { kind: 'model_receipt', payload: { usage: { input: 21, output: 3, reasoning: 2, state: 'reported' } } },
    { kind: 'turn_ended', payload: { state: 'completed' } },
  ].map((event, at) => ({ ...event, at }));

  window.history.replaceState(null, '', '/inspector?turnId=test');
  const request = vi.fn(async () => Response.json({
    turn: { conversation: 'fixture', code: 'test', engine: 'harness', state: 'completed', beganAt: 0, endedAt: 9 },
    events, more: false, live: false,
  }));
  jsdom.window.fetch = request;
  const moduleName: string = 'node:fs';
  const { readFileSync } = await import(/* @vite-ignore */ moduleName);
  const inspector = readFileSync('../her/src/console/inspector.html', 'utf8');
  const page = new DOMParser().parseFromString(inspector, 'text/html');
  const script = document.createElement('script');
  script.textContent = page.querySelector('script')!.textContent;
  page.querySelector('script')!.remove();
  document.body.replaceChildren(...page.body.childNodes);
  document.body.append(script);

  await vi.waitFor(() => expect(document.querySelector('#status')?.textContent).toContain('completed'));
  const rows = [...document.querySelectorAll('#rows > li')];
  expect(rows.map(row => row.getAttribute('data-kind'))).toEqual(events.map(event => event.kind));
  expect(rows[0].querySelector('details')).toBeNull();
  expect(JSON.parse(rows[3].querySelector('pre')!.textContent!)).toEqual(events[3].payload);
  expect(rows[4].textContent).toContain('用量未知 · 费用未知');
  expect(rows[5].textContent).toContain('106 tokens · 费用未知');
  expect(rows[6].textContent).toContain('0 tokens · 0.000 USD');
  for (const row of rows.slice(7, 9)) {
    expect(row.textContent).toContain('用量未知 · 费用未知');
  }
  expect(rows[9].textContent).toContain('0 tokens · 费用未知');
  expect(rows[10].textContent).toContain('24 tokens · 费用未知');
  expect(request).toHaveBeenCalledTimes(1);
});
