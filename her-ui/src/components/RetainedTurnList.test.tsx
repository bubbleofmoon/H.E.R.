import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { markSessionChanged } from '../api/client';
import { ConsoleProvider } from '../stores/consoleStore';
import { ConversationInspector } from './ConversationInspector';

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

function setup(read: (query: URLSearchParams) => Promise<Response>) {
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
    if (url.pathname === '/api/inspector/turn') {
      details.push(url.searchParams);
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
  render(<ConsoleProvider><ConversationInspector conversationKey={conversation} /></ConsoleProvider>);
  async function open() {
    await user.click(await screen.findByRole('tab', { name: '恢复与队列' }));
    const trigger = await screen.findByRole('button', { name: '检视保留轮次' });
    trigger.focus();
    await user.keyboard('{Enter}');
    const dialog = await screen.findByRole('dialog', { name: '已保留轮次' });
    return { trigger, dialog };
  }
  return { user, open, reads, details, writes };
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
    back.focus();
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
