import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { markSessionChanged } from '../api/client';
import { ConsoleProvider } from '../stores/consoleStore';
import { ConversationInspector } from './ConversationInspector';
import { RecoveryTab } from '../pages/audit/RecoveryTab';

const conversation = 'group:42';
const anchor = 'turn-shared-full-id-a';
const older = 'turn-shared-full-id-b';
const row = (turnId: string) => ({ turnId, conversation, code: 'shared', state: 'completed', engine: 'harness' });
const page = (turns: unknown[], nextBefore: string | null = null, before: string | null = null) => ({
  ok: true, conversation, before, conversations: ['group:other'], turns, nextBefore,
});
const json = (data: unknown, status = 200) => new Response(JSON.stringify(data), {
  status, headers: { 'content-type': 'application/json' },
});

function setup(read: (query: URLSearchParams) => Promise<Response> = async () => json(page([])), options: {
  turns?: unknown;
  detail?: () => Promise<Response>;
  content?: React.ReactNode;
} = {}) {
  const reads: URLSearchParams[] = [];
  const details: URLSearchParams[] = [];
  const writes: string[] = [];
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    const url = new URL(String(input), window.location.origin);
    if (init?.method && init.method !== 'GET') writes.push(url.pathname);
    if (url.pathname === '/api/inspector/conversations') {
      reads.push(url.searchParams);
      return read(url.searchParams);
    }
    if (url.pathname === '/api/turns' && options.turns) return json(options.turns);
    if (url.pathname === '/api/inspector/turn') {
      details.push(url.searchParams);
      if (options.detail) return options.detail();
      return json({ ok: true, conversation, turn: row(older), events: [], more: false, live: false,
        after: 0, nextAfter: 0, ledger: null });
    }
    if (url.pathname === '/api/auth/status') {
      return json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
    }
    return json({
      ok: true, sessions: [], turns: [], paused: [], gaps: [], batches: [], pending: [],
      conversations: [], routes: [], personas: [], overrides: {}, settings: [],
    });
  }));
  const user = userEvent.setup();
  const view = render(<ConsoleProvider>{options.content ?? <ConversationInspector conversationKey={conversation} />}</ConsoleProvider>);
  async function open() {
    await user.click(await screen.findByRole('tab', { name: '恢复与队列' }));
    const trigger = await screen.findByRole('button', { name: '检视保留轮次' });
    trigger.focus();
    await user.keyboard('{Enter}');
    const dialog = await screen.findByRole('dialog', { name: '已保留轮次' });
    return { trigger, dialog };
  }
  return { view, user, open, reads, details, writes };
}

describe('retained turn inspection', () => {
  beforeEach(() => {
    // jsdom has no modal top layer. The real Tab boundary runs in WebView2.
    Object.defineProperties(HTMLDialogElement.prototype, {
      showModal: { configurable: true, value(this: HTMLDialogElement) { this.open = true; } },
      close: { configurable: true, value(this: HTMLDialogElement) { this.open = false; } },
    });
  });
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    Reflect.deleteProperty(HTMLDialogElement.prototype, 'showModal');
    Reflect.deleteProperty(HTMLDialogElement.prototype, 'close');
  });

  const paused = { key: conversation, turnId: older, reason: 'send-unresolved', code: 'same' };
  const recent = { key: conversation, turnId: anchor, state: 'completed', code: 'same' };
  const recovery = (rows = [paused]) => (
    <RecoveryTab
      turnsData={{ turns: [], paused: rows, pausedCount: rows.length }} turnsError={null}
      gapsData={null} gapsError={null} recoveryRows={[]} recoveryError={null} nextBefore={null}
      componentFilter="all" setComponentFilter={vi.fn()} outcomeFilter="all" setOutcomeFilter={vi.fn()}
      loading={false} loadingMore={false} onRefresh={vi.fn()} onLoadMore={vi.fn()}
    />
  );

  it.each([anchor, older])('reads the full drawer target %s without guessing from a shared code', async turnId => {
    const { user, reads, details, writes } = setup(undefined, {
      turns: { turns: [recent], paused: [paused] },
      detail: async () => json({ ok: true, conversation, turn: row(turnId), events: [], more: false,
        live: false, after: 0, nextAfter: 0, ledger: null }),
    });
    await user.click(await screen.findByRole('tab', { name: '恢复与队列' }));
    const origin = await screen.findByRole('button', { name: `检视轮次 ${turnId}` });
    origin.focus();
    await user.keyboard('{Enter}');
    const dialog = await screen.findByRole('dialog', { name: '轮次时间线' });
    expect(await within(dialog).findByText(/暂无已提交证据/)).toBeVisible();
    expect(details.map(params => Object.fromEntries(params))).toEqual([{ turnId, conversation, after: '0' }]);
    expect(reads).toEqual([]);
    await user.click(within(dialog).getByRole('button', { name: '返回' }));
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(origin).toHaveFocus();
    expect(writes).toEqual([]);
  });

  it('keeps the original unresolved Audit target through replacement and returns to the section on 404', async () => {
    let resolve!: (response: Response) => void;
    const { view, user, reads, details, writes } = setup(undefined, {
      content: recovery(), detail: () => new Promise<Response>(done => { resolve = done; }),
    });
    await user.click(await screen.findByRole('button', { name: `检视轮次 ${older}` }));
    const dialog = await screen.findByRole('dialog', { name: '轮次时间线' });
    await waitFor(() => expect(details).toHaveLength(1));
    view.rerender(<ConsoleProvider>{recovery([{ ...paused, turnId: anchor }])}</ConsoleProvider>);
    await act(async () => resolve(json({ ok: false }, 404)));
    expect(await within(dialog).findByText('轮次不存在。')).toBeVisible();
    expect(details.map(params => Object.fromEntries(params))).toEqual([{ turnId: older, conversation, after: '0' }]);
    expect(reads).toEqual([]);
    await user.keyboard('{Escape}');
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(screen.getByRole('region', { name: '全局回合账本' })).toHaveFocus();
    expect(writes).toEqual([]);
  });

  it('omits direct inspection without full identity and drops a delayed result at session expiry', async () => {
    let resolve!: (response: Response) => void;
    const { user, details, writes } = setup(undefined, {
      content: recovery([paused, { ...paused, key: ' ', turnId: 'unbound' }, { ...paused, turnId: '' }]),
      detail: () => new Promise<Response>(done => { resolve = done; }),
    });
    const origin = await screen.findByRole('button', { name: /^检视轮次/ });
    await user.click(origin);
    const dialog = await screen.findByRole('dialog', { name: '轮次时间线' });
    await waitFor(() => expect(details).toHaveLength(1));
    act(() => markSessionChanged());
    await act(async () => resolve(json({ ok: true, conversation, turn: row(older), events: [], more: false,
      live: false, after: 0, nextAfter: 0, ledger: null })));
    expect(within(dialog).getByText(/浏览器会话已变化/)).toBeVisible();
    expect(within(dialog).queryByText(/暂无已提交证据/)).toBeNull();
    expect(writes).toEqual([]);
  });

  it('keeps focus inside during and after a held older-page read', async () => {
    let release!: (reply: Response) => void;
    const held = new Promise<Response>(resolve => { release = resolve; });
    const { open, user, writes } = setup(async q => q.get('before') ? held : json(page([row(anchor)], anchor)));
    const { dialog } = await open();
    const more = await within(dialog).findByRole('button', { name: '加载更早轮次' });
    more.focus();
    await user.keyboard('{Enter}');
    expect(dialog.contains(document.activeElement)).toBe(true);
    await user.keyboard('{Control>}sk{/Control}');
    await act(async () => release(json(page([row(older)], null, anchor))));
    expect(await within(dialog).findByText(older)).toBeVisible();
    expect(dialog.contains(document.activeElement)).toBe(true);
    await user.keyboard('{Escape}');
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(writes).toEqual([]);
  });

  it('uses complete cursors independently of the capped conversation menu and keeps the originating tab', async () => {
    const { user, open, reads, details, writes } = setup(async q => json(q.get('before')
      ? page([row(older)], null, anchor) : page([row(anchor)], anchor)));
    const { trigger, dialog } = await open();
    expect(await within(dialog).findByText(anchor)).toBeVisible();
    expect(reads[0].get('conversation')).toBe(conversation);
    expect(reads[0].get('limit')).toBe('20');
    const earlier = within(dialog).getByRole('button', { name: '加载更早轮次' });
    const back = within(dialog).getByRole('button', { name: '返回' });
    back.focus();
    await user.tab({ shift: true });
    expect(earlier).toHaveFocus();
    await user.tab();
    expect(back).toHaveFocus();
    await user.click(earlier);
    expect(await within(dialog).findByText(older)).toBeVisible();
    expect(reads[1].get('before')).toBe(anchor);
    expect(within(dialog).getByText(anchor)).toBeVisible();
    expect(back).toHaveFocus();
    await user.tab();
    expect(within(dialog).getByText(anchor)).toHaveFocus();
    await user.tab();
    const selected = within(dialog).getByRole('button', { name: older });
    expect(selected).toHaveFocus();
    dialog.scrollTop = 80;
    await user.keyboard('{Enter}');
    expect(await within(dialog).findByText(/暂无已提交证据/)).toBeVisible();
    expect(screen.getAllByRole('dialog')).toHaveLength(1);
    expect(details).toHaveLength(1);
    expect(Object.fromEntries(details[0])).toEqual({ turnId: older, conversation, after: '0' });
    expect(dialog.scrollTop).toBe(0);
    const returnList = within(dialog).getByRole('button', { name: '返回列表' });
    expect(returnList).toHaveFocus();
    await user.tab({ shift: true });
    expect(returnList).toHaveFocus();
    await user.keyboard('{Escape}');
    expect(selected).toHaveFocus();
    expect(dialog.scrollTop).toBe(80);
    expect(reads).toHaveLength(2);
    await user.tab();
    expect(back).toHaveFocus();
    for (const key of ['k', 's']) expect(fireEvent.keyDown(back, { ctrlKey: true, key })).toBe(false);
    await user.keyboard('{Escape}');
    await waitFor(() => expect(trigger).toHaveFocus());
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(screen.getByRole('tab', { name: '恢复与队列' })).toHaveAttribute('aria-selected', 'true');
    expect(writes).toEqual([]);
  });

  it('distinguishes a pending read, a failure and an independently verified empty result', async () => {
    let release!: (response: Response) => void;
    const held = new Promise<Response>(resolve => { release = resolve; });
    let first = true;
    const { user, open } = setup(async () => {
      if (first) { first = false; return held; }
      return json(page([]));
    });
    const { dialog } = await open();
    expect(within(dialog).getByText(/正在加载已保留轮次/)).toBeVisible();
    expect(within(dialog).queryByText(/暂无/)).toBeNull();
    release(json({ ok: false }, 503));
    await user.click(await within(dialog).findByRole('button', { name: '重试' }));
    expect(await within(dialog).findByText('此对话暂无已保留轮次。')).toBeVisible();
  });

  it('retries the same failed page and restarts only on explicit invalid-anchor refresh', async () => {
    let attempt = 0;
    const { user, open, reads } = setup(async q => {
      if (!q.has('before')) return json(page([row(anchor)], anchor));
      return json({ ok: false }, ++attempt === 1 ? 503 : 400);
    });
    const { dialog } = await open();
    await user.click(await within(dialog).findByRole('button', { name: '加载更早轮次' }));
    await user.click(await within(dialog).findByRole('button', { name: '重试' }));
    expect(await within(dialog).findByText(/游标已失效/)).toBeVisible();
    expect(within(dialog).getByText(anchor)).toBeVisible();
    await user.click(within(dialog).getByRole('button', { name: '刷新列表' }));
    await within(dialog).findByText(anchor);
    expect(reads.map(q => q.get('before'))).toEqual([null, anchor, anchor, null]);
  });

  it.each([
    { ...page([]), conversation: 'group:else' },
    page([{ ...row(older), conversation: 'group:else' }]),
    page([row(older), row(older)]),
    page([row(older)], anchor),
    page([row(older)], null, anchor),
  ])('refuses mismatched or ambiguous evidence %#', async bad => {
    const { open } = setup(async () => json(bad));
    const { dialog } = await open();
    expect(await within(dialog).findByRole('alert')).toBeVisible();
    expect(within(dialog).queryByText(older)).toBeNull();
    expect(within(dialog).queryByText(/暂无/)).toBeNull();
  });

  it('drops the old list as well as the late result when the browser session changes', async () => {
    let release!: (response: Response) => void;
    const held = new Promise<Response>(resolve => { release = resolve; });
    const { open, user } = setup(async q => q.has('before') ? held : json(page([row(anchor)], anchor)));
    const { dialog } = await open();
    await user.click(await within(dialog).findByRole('button', { name: '加载更早轮次' }));
    act(() => markSessionChanged());
    release(json(page([row(older)], null, anchor)));
    expect(await within(dialog).findByText(/浏览器会话已变化/)).toBeVisible();
    expect(within(dialog).queryByText(older)).toBeNull();
    expect(within(dialog).queryByText(anchor)).toBeNull();
  });
});
