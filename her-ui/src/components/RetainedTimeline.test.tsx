import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { markSessionChanged } from '../api/client';
import { RetainedTimeline } from './RetainedTimeline';

const conversation = 'group:42';
const turnId = 'turn-756-full-id';
const baseTurn = { turnId, conversation, code: 'shared', engine: 'harness', state: 'completed' };
const evidence = (seq: number) => ({ seq, kind: 'message', payload: { seq, token: `token-${seq}` } });
const page = (after: number, seqs: number[], { more = false, live = false, ledger = null, engine = 'harness' }:
  { more?: boolean; live?: boolean; ledger?: unknown; engine?: string } = {}) => ({
  ok: true, conversation, after, turn: { ...baseTurn, engine, state: live ? 'running' : 'completed' }, events: seqs.map(evidence), more,
  nextAfter: seqs.length ? seqs[seqs.length - 1] : after, live, ledger,
});
const json = (data: unknown, status = 200) => new Response(JSON.stringify(data), {
  status, headers: { 'content-type': 'application/json' },
});
function setup(read: (query: URLSearchParams) => Promise<Response>) {
  const reads: URLSearchParams[] = [];
  const writes: string[] = [];
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    const url = new URL(String(input), window.location.origin);
    if (init?.method && init.method !== 'GET') writes.push(url.pathname);
    if (url.pathname === '/api/inspector/turn') { reads.push(url.searchParams); return read(url.searchParams); }
    return json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
  }));
  return { reads, writes };
}
const flush = () => act(async () => { await Promise.resolve(); });
const renderTimeline = () => render(
  <RetainedTimeline conversation={conversation} turnId={turnId} />,
);
afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe('retained turn timeline', () => {
  it('orders nonconsecutive committed evidence and catches up immediately when a terminal page has more', async () => {
    let finish!: (reply: Response) => void;
    const last = new Promise<Response>(resolve => { finish = resolve; });
    const { reads, writes } = setup(async query => {
      expect(query.get('conversation')).toBe(conversation);
      expect(query.get('turnId')).toBe(turnId);
      return query.get('after') === '0' ? json(page(0, [2, 5], { more: true })) : last;
    });
    renderTimeline();
    expect(await screen.findByText('事件 #5')).toBeVisible();
    expect(screen.getByRole('status')).not.toHaveTextContent('已读取全部已提交证据');
    await act(async () => finish(json(page(5, [9]))));
    expect(await screen.findByText('事件 #9')).toBeVisible();
    expect(screen.getAllByText(/^事件 #\d+$/).map(node => node.textContent)).toEqual(['事件 #2', '事件 #5', '事件 #9']);
    expect(reads.map(query => query.get('after'))).toEqual(['0', '5']);
    expect(screen.getByRole('status')).toHaveTextContent('已读取全部已提交证据');
    expect(writes).toEqual([]);
  });

  it('shows null markers, zero usage and cost independently without double counting reasoning', async () => {
    const events = [
      { seq: 2, kind: 'turn_started', at: 42, payload: null },
      { seq: 3, kind: 'attempt', at: 45, payload: { usage: { total: 0 } } },
      { seq: 4, kind: 'attempt', at: 55, payload: { usage: { input: 5, output: 2, reasoning: 1 } } },
      { seq: 5, kind: 'attempt', at: 60, payload: { usage: { state: 'contradictory', total: 8, cost: 0, currency: 'CNY' } } },
    ];
    setup(async () => json({ ...page(0, [2, 3, 4, 5]), events }));
    renderTimeline();
    const marker = (await screen.findByText('事件 #2')).closest('li')!;
    expect(marker.querySelector('details')).toBeNull();
    expect(marker).toHaveTextContent('turn_started');
    expect(marker.querySelector('time')).toBeVisible();
    expect(screen.getByText('事件 #3').closest('li')).toHaveTextContent('0 tokens · 费用未知');
    expect(screen.getByText('事件 #4').closest('li')).toHaveTextContent('7 tokens · 费用未知');
    expect(screen.getByText('事件 #5').closest('li')).toHaveTextContent(/用量未知 · 0(\.0+)? CNY/);
  });

  it('renders legacy dsh evidence and its ledger', async () => {
    const ledger = { engine: 'dsh', attempts: [{ id: 'legacy-attempt', tools: ['shell'] }] };
    const { reads, writes } = setup(async () => json(page(0, [], { engine: 'dsh', ledger })));
    renderTimeline();
    expect(await screen.findByText('旧版尝试与工具')).toBeVisible();
    expect(screen.getByText(/dsh · completed/)).toBeVisible();
    expect(screen.getByText(/"legacy-attempt"/)).toBeInTheDocument();
    expect(reads).toHaveLength(1);
    expect(writes).toEqual([]);
  });

  it.each([
    { name: 'conversation', body: { ...page(0, [7]), conversation: 'group:other' } },
    { name: 'turn conversation', body: { ...page(0, [7]), turn: { ...baseTurn, conversation: 'group:other' } } },
    { name: 'cursor', body: { ...page(0, [7]), after: 9 } },
    { name: 'continuation', body: { ...page(0, [7]), nextAfter: 9 } },
    { name: 'live flag', body: { ...page(0, [7]), live: true } },
    { name: 'foreign ledger', body: { ...page(0, [7]), ledger: { attempts: ['other'] } } },
    { name: 'order', body: page(0, [7, 7]) },
    { name: 'turn id', body: { ...page(0, [7]), turn: { ...baseTurn, turnId: 'turn-other' } } },
  ])('never shows evidence with a mismatched $name', async ({ body }) => {
    const { reads, writes } = setup(async () => json(body));
    renderTimeline();
    expect(await screen.findByRole('alert')).toHaveTextContent('时间线数据无效。');
    expect(reads).toHaveLength(1);
    expect(screen.queryByText('事件 #7')).toBeNull();
    expect(screen.queryByText(/token-7/)).toBeNull();
    expect(writes).toEqual([]);
  });

  it('drops a late response after choosing another turn', async () => {
    let resolve!: (value: Response) => void;
    const first = new Promise<Response>(done => { resolve = done; });
    const next = 'another-full-id';
    const { reads } = setup(async q => q.get('turnId') === turnId ? first :
      json({ ...page(0, [61]), turn: { ...baseTurn, turnId: next } }));
    const { rerender } = renderTimeline();
    await waitFor(() => expect(reads).toHaveLength(1));
    rerender(<RetainedTimeline conversation={conversation} turnId={next} />);
    expect(await screen.findByText('事件 #61')).toBeVisible();
    resolve(json(page(0, [55])));
    await flush();
    expect(screen.queryByText('事件 #55')).toBeNull();
    expect(screen.getByText('事件 #61')).toBeVisible();
  });

  it('preserves omitted and masked payloads and separates an empty event list from a missing turn', async () => {
    const read = vi.fn()
      .mockResolvedValueOnce(json({ ok: false }, 404))
      .mockResolvedValueOnce(json(page(0, [])));
    setup(read);
    const mounted = renderTimeline();
    expect(await screen.findByRole('alert')).toHaveTextContent('轮次不存在');
    expect(screen.queryByText(/暂无已提交/)).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText(/暂无已提交/)).toBeVisible();
    mounted.unmount();
    setup(async () => json({ ...page(0, [6]), events: [{ seq: 6, kind: 'message', payload: { omitted: 'too large', text: '[MASKED]' } }] }));
    renderTimeline();
    fireEvent.click(await screen.findByText('事件 #6'));
    expect(screen.getByText(/too large/)).toHaveTextContent('[MASKED]');
  });

  it('never shows stale evidence after the browser session changes mid-read', async () => {
    let release!: (response: Response) => void;
    const held = new Promise<Response>(resolve => { release = resolve; });
    let call = 0;
    const { reads, writes } = setup(async () => (++call === 1 ? json(page(0, [3], { more: true })) : held));
    renderTimeline();
    expect(await screen.findByText('事件 #3')).toBeVisible();
    await waitFor(() => expect(reads).toHaveLength(2));
    act(() => markSessionChanged());
    expect(screen.getByRole('alert')).toHaveTextContent('浏览器会话已变化，请返回后重新打开。');
    expect(screen.queryByText('事件 #3')).toBeNull();
    release(json(page(3, [9])));
    await flush();
    expect(screen.queryByText('事件 #9')).toBeNull();
    expect(screen.queryByText(/token-9/)).toBeNull();
    expect(reads).toHaveLength(2);
    expect(writes).toEqual([]);
  });

  it('keeps live evidence and detail state across a failed refresh, then retries from the last cursor', async () => {
    vi.useFakeTimers();
    let call = 0;
    const { reads, writes } = setup(async () => {
      if (++call === 1) return json(page(0, [3, 5], { live: true }));
      if (call === 2) return json({ ok: false }, 503);
      return json(page(5, [8]));
    });
    renderTimeline();
    await flush();
    expect(screen.getByRole('status')).toHaveTextContent('实时更新中');
    const open = screen.getByText('事件 #3').closest('details')!;
    const closed = screen.getByText('事件 #5').closest('details')!;
    open.open = true;
    await act(async () => { await vi.advanceTimersByTimeAsync(2000); });
    await flush();
    expect(screen.getByRole('alert')).toHaveTextContent('时间线读取失败。');
    expect(screen.getByRole('status')).toHaveTextContent('读取中断，已保留上次结果。');
    expect(reads.map(query => query.get('after'))).toEqual(['0', '5']);
    expect(open.open).toBe(true);
    expect(closed.open).toBe(false);
    expect(screen.getByText('事件 #3').closest('details')).toBe(open);
    fireEvent.click(screen.getByRole('button', { name: '重试' }));
    await flush();
    expect(reads.map(query => query.get('after'))).toEqual(['0', '5', '5']);
    expect(screen.queryByRole('alert')).toBeNull();
    expect(screen.getByRole('status')).toHaveTextContent('已读取全部已提交证据');
    expect(screen.getAllByText(/^事件 #\d+$/).map(node => node.textContent)).toEqual(['事件 #3', '事件 #5', '事件 #8']);
    expect(screen.getByText('事件 #3').closest('details')).toBe(open);
    expect(screen.getByText('事件 #5').closest('details')).toBe(closed);
    expect(open.open).toBe(true);
    expect(closed.open).toBe(false);
    expect(screen.getByText('事件 #8').closest('details')?.open).toBe(false);
    expect(writes).toEqual([]);
  });

    it('polls one page at a time, stops at a terminal page, and ignores an in-flight poll after close', async () => {
    vi.useFakeTimers();
    let resolveHeld!: (response: Response) => void;
    let holdPoll = true;
    const { reads } = setup(async query => {
      const after = query.get('after');
      if (after === '0') return json(page(0, [2, 5], { live: true }));
      if (after !== '5') throw new Error(`unexpected after=${after}`);
      if (holdPoll) {
        holdPoll = false;
        return new Promise<Response>(resolve => { resolveHeld = resolve; });
      }
      return json(page(5, [8], { live: false }));
    });

    const view = renderTimeline();
    await flush();
    expect(reads.map(query => query.get('after'))).toEqual(['0']);
    expect(screen.getByRole('status')).toHaveTextContent('实时更新中');

    const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
    await advance(1999);
    expect(reads).toHaveLength(1);
    await advance(1);
    await advance(3000);
    expect(reads.map(q => q.get('after'))).toEqual(['0', '5']);

    view.unmount();
    resolveHeld(json(page(5, [8], { live: true })));
    await flush();
    await advance(3000);
    expect(reads).toHaveLength(2);

    renderTimeline();
    await flush();
    await advance(2000);
    expect(screen.getByRole('status')).toHaveTextContent('已读取全部已提交证据');
    expect(screen.getByText('事件 #8')).toBeVisible();
    await advance(5000);
    expect(reads.map(q => q.get('after'))).toEqual(['0', '5', '0', '5']);
  });
});
