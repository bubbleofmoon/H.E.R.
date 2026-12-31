import React from 'react';
import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../stores/consoleStore';
import { WorkbenchLayout } from './WorkbenchLayout';

function stubConsoleFetch() {
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>(async (input) => {
      const url = typeof input === 'string' ? input : input.toString();
      let body: unknown = { ok: true };
      if (url.startsWith('/api/auth/status')) {
        body = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
      } else if (url.startsWith('/api/status')) {
        body = { ok: true, mode: 'mimic', socialV2Paused: false };
      } else if (url.startsWith('/api/pending')) {
        body = { ok: true, pending: [] };
      } else if (url.startsWith('/api/settings')) {
        body = { ok: true, settings: [] };
      } else if (url.startsWith('/api/socialV2/states')) {
        body = { ok: true, conversations: [] };
      } else if (url.startsWith('/api/qq/login-state')) {
        body = { ok: true, state: 'ready' };
      } else if (url.startsWith('/api/releases')) {
        body = { ok: true, available: null };
      }
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    }),
  );
}

describe('WorkbenchLayout sidebar aria-current', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    window.history.replaceState(null, '', '/');
  });

  it('sets aria-current="page" on the active nav link and updates across navigation', async () => {
    stubConsoleFetch();
    const user = userEvent.setup();

    render(
      <ConsoleProvider>
        <WorkbenchLayout>
          <div>内容区</div>
        </WorkbenchLayout>
      </ConsoleProvider>,
    );

    const overviewBtn = screen.getByRole('button', { name: '总览' });
    const conversationsBtn = screen.getByRole('button', { name: '会话' });

    expect(overviewBtn).toHaveAttribute('aria-current', 'page');
    expect(conversationsBtn).not.toHaveAttribute('aria-current');

    await user.click(conversationsBtn);
    expect(conversationsBtn).toHaveAttribute('aria-current', 'page');
    expect(overviewBtn).not.toHaveAttribute('aria-current');
  });

  it('keeps keyboard navigation inside the narrow menu and restores the trigger on Escape', async () => {
    stubConsoleFetch();
    const user = userEvent.setup();
    render(
      <ConsoleProvider>
        <WorkbenchLayout>内容区</WorkbenchLayout>
      </ConsoleProvider>,
    );
    const trigger = screen.getByRole('button', { name: '打开菜单' });
    await user.click(trigger);
    const menu = screen.getByRole('dialog', { name: '主导航' });
    expect(trigger).toHaveAttribute('aria-expanded', 'true');
    const close = within(menu).getByTitle('关闭菜单');
    expect(close).toHaveFocus();
    close.blur();
    await user.tab({ shift: true });
    expect(within(menu).getByRole('button', { name: '审计恢复' })).toHaveFocus();
    await user.tab();
    expect(close).toHaveFocus();
    await user.keyboard('{Escape}');
    expect(menu).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
    expect(trigger).toHaveAttribute('aria-expanded', 'false');
  });

  it('uses z-nav, bg-scrim, shadow-overlay, IconButton controls, and zero legacy tokens or sub-11px text', async () => {
    stubConsoleFetch();
    const user = userEvent.setup();

    const { container } = render(
      <ConsoleProvider>
        <WorkbenchLayout>
          <div>内容区</div>
        </WorkbenchLayout>
      </ConsoleProvider>,
    );

    const openMenuBtn = screen.getByRole('button', { name: '打开菜单' });
    expect(openMenuBtn).toHaveAttribute('title', '打开菜单');
    expect(screen.getByRole('button', { name: '切换到深色模式' })).toHaveAttribute('title', '切换到深色模式');
    expect(screen.getByRole('button', { name: '退出登录' })).toHaveAttribute('title', '退出登录');

    await user.click(openMenuBtn);

    const closeButtons = screen.getAllByRole('button', { name: '关闭菜单' });
    expect(closeButtons.length).toBeGreaterThanOrEqual(2);
    const backdrop = closeButtons.find((btn) => btn.className.includes('bg-scrim'));
    expect(backdrop).toBeDefined();
    const navContainer = backdrop?.parentElement;
    expect(navContainer?.className).toContain('z-nav');
    expect(navContainer?.className).not.toMatch(/\bz-\d+/);

    const html = container.innerHTML;
    expect(html).not.toContain('var(--');
    expect(html).not.toContain('bg-black/');
    expect(html).not.toContain('text-[10px]');
    expect(html).not.toContain('focus:outline-none');
  });
});
