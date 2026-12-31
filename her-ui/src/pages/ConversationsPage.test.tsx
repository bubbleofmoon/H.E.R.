import React from 'react';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider, useConsole } from '../stores/consoleStore';
import { ConversationsPage } from './ConversationsPage';

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { 'content-type': 'application/json' },
  });
}

function InspectorProbe() {
  const { inspector } = useConsole();
  return (
    <div data-testid="inspector-probe">
      {inspector ? `${inspector.kind}:${'id' in inspector ? inspector.id : inspector.key}` : 'none'}
    </div>
  );
}

function stubConversationsFetch(opts: {
  conversations?: { conversation: string; admitted: boolean }[];
  holdSettingsPromise?: Promise<Response>;
}) {
  const convs = opts.conversations ?? [];
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>(async (input) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.startsWith('/api/settings/conversations') && opts.holdSettingsPromise) {
        return opts.holdSettingsPromise;
      }
      if (url.startsWith('/api/auth/status')) {
        return jsonResponse({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
      }
      if (url.startsWith('/api/status')) {
        return jsonResponse({ ok: true, mode: 'mimic', socialV2Paused: false });
      }
      if (url.startsWith('/api/pending')) {
        return jsonResponse({ ok: true, pending: [] });
      }
      if (url.startsWith('/api/settings/conversations')) {
        return jsonResponse({ ok: true, conversations: convs });
      }
      if (url.startsWith('/api/settings/models')) {
        return jsonResponse({ ok: true, conversations: [] });
      }
      if (url.startsWith('/api/settings')) {
        return jsonResponse({ ok: true, settings: [] });
      }
      if (url.startsWith('/api/socialV2/states')) {
        return jsonResponse({ ok: true, conversations: [] });
      }
      if (url.startsWith('/api/qq/login-state')) {
        return jsonResponse({ ok: true, state: 'ready' });
      }
      if (url.startsWith('/api/releases')) {
        return jsonResponse({ ok: true, available: null });
      }
      if (url.startsWith('/api/personas')) {
        return jsonResponse({ ok: true, personas: [], default: null, overrides: {} });
      }
      if (url.startsWith('/api/sessions')) {
        return jsonResponse({ ok: true, sessions: [] });
      }
      if (url.startsWith('/api/turns')) {
        return jsonResponse({ ok: true, paused: [] });
      }
      if (url.startsWith('/api/inbound/gaps')) {
        return jsonResponse({ ok: true, unresolvedGaps: [] });
      }
      return jsonResponse({ ok: true });
    }),
  );
}

describe('ConversationsPage keyboard access, loading skeletons, and empty states', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    window.history.replaceState(null, '', '/');
  });

  it('shows skeleton loading rows while initial load is in flight and transitions to zero-data CTA opening Add Conversation', async () => {
    const held = deferred<Response>();
    stubConversationsFetch({ conversations: [], holdSettingsPromise: held.promise });
    const user = userEvent.setup();

    const { container } = render(
      <ConsoleProvider>
        <ConversationsPage />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(container.querySelectorAll('tbody tr .animate-pulse').length).toBeGreaterThan(0);
    });
    const refreshBtn = screen.getByRole('button', { name: '刷新' });
    expect(refreshBtn.querySelector('.animate-spin')).not.toBeNull();

    held.resolve(jsonResponse({ ok: true, conversations: [] }));

    const emptyTitle = await screen.findByText('暂无会话记录');
    expect(emptyTitle).toBeInTheDocument();

    const addButtons = screen.getAllByRole('button', { name: '添加会话' });
    expect(addButtons.length).toBeGreaterThanOrEqual(2);
    await user.click(addButtons[addButtons.length - 1]);

    expect(screen.getByPlaceholderText('输入纯数字 ID，例如 123456')).toBeInTheDocument();
  });

  it('supports keyboard Enter/Space row activation without role="button" and one-click clear-filters on filtered-empty', async () => {
    stubConversationsFetch({
      conversations: [
        { conversation: 'group:10001', admitted: true },
        { conversation: 'private:20002', admitted: false },
      ],
    });
    const user = userEvent.setup();

    render(
      <ConsoleProvider>
        <ConversationsPage />
        <InspectorProbe />
      </ConsoleProvider>,
    );

    const groupCell = await screen.findByText('group:10001');
    const groupRow = groupCell.closest('tr')!;
    const privateRow = screen.getByText('private:20002').closest('tr')!;

    expect(groupRow).toHaveAttribute('tabindex', '0');
    expect(groupRow).not.toHaveAttribute('role', 'button');
    expect(privateRow).toHaveAttribute('tabindex', '0');
    expect(privateRow).not.toHaveAttribute('role', 'button');

    groupRow.focus();
    await user.keyboard('{Enter}');
    expect(screen.getByTestId('inspector-probe')).toHaveTextContent('conversation:group:10001');

    privateRow.focus();
    await user.keyboard(' ');
    expect(screen.getByTestId('inspector-probe')).toHaveTextContent('conversation:private:20002');

    await user.click(screen.getByRole('button', { name: '群聊' }));
    expect(screen.getByRole('button', { name: '群聊', pressed: true })).toBeVisible();
    await user.type(screen.getByPlaceholderText('搜索会话名、ID、人设、路由…'), 'no-such-conv');

    expect(screen.getByText('没有匹配的会话')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '清空筛选' }));
    expect(screen.getByRole('button', { name: '全部', pressed: true })).toBeVisible();

    expect(screen.getByText('group:10001')).toBeInTheDocument();
    expect(screen.getByText('private:20002')).toBeInTheDocument();
  });

  it('validates Add Conversation ID inline with aria-invalid, label association, and disabled submit while invalid', async () => {
    stubConversationsFetch({
      conversations: [{ conversation: 'group:10001', admitted: true }],
    });
    const user = userEvent.setup();

    render(
      <ConsoleProvider>
        <ConversationsPage />
      </ConsoleProvider>,
    );

    await screen.findByText('group:10001');
    await user.click(screen.getByRole('button', { name: '添加会话' }));

    const kindSelect = screen.getByLabelText('会话类型');
    const idInput = screen.getByLabelText('QQ 群号 / 用户 QQ 号');
    const searchInput = screen.getByPlaceholderText('搜索会话名、ID、人设、路由…');
    expect(kindSelect.className).not.toContain('focus:outline-none');
    expect(idInput.className).not.toContain('focus:outline-none');
    expect(searchInput.className).not.toContain('focus:outline-none');
    const kindLabel = screen.getByText('会话类型', { selector: 'label' });
    const idLabel = screen.getByText('QQ 群号 / 用户 QQ 号', { selector: 'label' });
    expect(kindLabel).toHaveAttribute('for', kindSelect.getAttribute('id'));
    expect(idLabel).toHaveAttribute('for', idInput.getAttribute('id'));

    const submitBtn = screen.getByRole('button', { name: '确认接入' });
    const cancelBtn = screen.getByRole('button', { name: '取消' });
    expect(submitBtn).toBeDisabled();
    expect(cancelBtn).toBeEnabled();

    await user.type(idInput, 'abc');
    expect(idInput).toHaveAttribute('aria-invalid', 'true');
    const errAlert = screen.getByRole('alert');
    expect(idInput.getAttribute('aria-describedby')).toBe(errAlert.getAttribute('id'));
    expect(submitBtn).toBeDisabled();
    expect(cancelBtn).toBeEnabled();

    await user.clear(idInput);
    expect(idInput).toHaveAttribute('aria-invalid', 'true');
    expect(submitBtn).toBeDisabled();

    await user.type(idInput, '123456');
    expect(idInput).not.toHaveAttribute('aria-invalid');
    expect(screen.queryByRole('alert')).toBeNull();
    expect(submitBtn).toBeEnabled();
  });

  it('renders loadNotice warning via Callout role="note" without colliding with validation role="alert"', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url.startsWith('/api/auth/status')) {
          return jsonResponse({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
        }
        if (url.startsWith('/api/settings/conversations')) {
          return jsonResponse({ ok: true, conversations: [{ conversation: 'group:10001', admitted: true }] });
        }
        if (url.startsWith('/api/settings/models')) {
          return new Response(JSON.stringify({ ok: false, error: 'route store offline' }), {
            status: 500,
            headers: { 'content-type': 'application/json' },
          });
        }
        return jsonResponse({ ok: true, settings: [], conversations: [], pending: [], personas: [], sessions: [], paused: [], unresolvedGaps: [], overrides: {}, default: null });
      }),
    );

    const user = userEvent.setup();
    render(
      <ConsoleProvider>
        <ConversationsPage />
      </ConsoleProvider>,
    );

    const notice = await screen.findByRole('note');
    expect(notice).toHaveTextContent('模型路由读取失败');

    await user.click(screen.getByRole('button', { name: '添加会话' }));
    const idInput = screen.getByLabelText('QQ 群号 / 用户 QQ 号');
    await user.type(idInput, 'abc');
    expect(screen.getByRole('alert')).toHaveTextContent(/正整数/);
  });
});
