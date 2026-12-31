import React from 'react';
import { fireEvent, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../stores/consoleStore';
import { CommandPalette } from './CommandPalette';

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

describe('CommandPalette combobox ARIA and active item scrolling', () => {
  const originalScrollIntoView = HTMLElement.prototype.scrollIntoView;

  afterEach(() => {
    HTMLElement.prototype.scrollIntoView = originalScrollIntoView;
    vi.restoreAllMocks();
    window.history.replaceState(null, '', '/');
  });

  it('leaves candidate selection and confirmation to the input method until composition ends', async () => {
    stubConsoleFetch();
    const user = userEvent.setup();
    render(<ConsoleProvider><CommandPalette /></ConsoleProvider>);
    await user.keyboard('{Control>}k{/Control}');
    const input = await screen.findByRole('combobox');
    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: '设置' } });
    const active = input.getAttribute('aria-activedescendant');
    expect(active).toBeTruthy();
    for (const key of ['ArrowDown', 'ArrowUp', 'Enter', 'Escape']) {
      expect(fireEvent.keyDown(input, { key, isComposing: true })).toBe(true);
      expect(input).toHaveAttribute('aria-activedescendant', active);
      expect(input).toBeInTheDocument();
    }
    for (const key of ['ArrowDown', 'ArrowUp', 'Enter', 'Escape', 'k']) {
      fireEvent.keyDown(input, { key, ctrlKey: key === 'k' });
      expect(input).toBeInTheDocument();
      expect(input).toHaveAttribute('aria-activedescendant', active);
    }
    fireEvent.compositionEnd(input, { data: '设置' });
    fireEvent.keyDown(input, { key: 'Enter', keyCode: 229 });
    expect(input).toBeInTheDocument();
    await user.keyboard('{Escape}');
    expect(screen.queryByRole('combobox')).toBeNull();
  });

  it('cycles Tab between search and close, then restores focus to the original control', async () => {
    stubConsoleFetch();
    const user = userEvent.setup();
    render(
      <ConsoleProvider>
        <button type="button">原位置</button>
        <CommandPalette />
      </ConsoleProvider>,
    );
    const trigger = screen.getByRole('button', { name: '原位置' });
    trigger.focus();
    await user.keyboard('{Control>}k{/Control}');
    const search = await screen.findByRole('combobox');
    expect(search).toHaveFocus();
    // Clicking static text can move focus to the document in Chromium.
    search.blur();
    await user.tab();
    expect(search).toHaveFocus();
    await user.tab();
    const close = screen.getByRole('button', { name: '关闭命令面板' });
    expect(close).toHaveFocus();
    await user.tab();
    expect(search).toHaveFocus();
    await user.tab({ shift: true });
    expect(close).toHaveFocus();
    await user.keyboard('{Escape}');
    expect(trigger).toHaveFocus();
  });

  it('exposes combobox/listbox/option ARIA semantics and scrolls active option into view on arrow navigation', async () => {
    stubConsoleFetch();
    const scrollSpy = vi.fn();
    HTMLElement.prototype.scrollIntoView = scrollSpy;
    const user = userEvent.setup();

    render(
      <ConsoleProvider>
        <CommandPalette />
      </ConsoleProvider>,
    );

    await user.keyboard('{Control>}k{/Control}');

    const combobox = await screen.findByRole('combobox');
    const listbox = screen.getByRole('listbox');
    const options = screen.getAllByRole('option');

    expect(combobox).toHaveAttribute('aria-expanded', 'true');
    expect(combobox).toHaveAttribute('aria-autocomplete', 'list');
    expect(combobox).toHaveAttribute('aria-controls', listbox.id);
    expect(listbox.id).not.toBe('');

    expect(options.length).toBeGreaterThan(2);
    expect(options[0].id).not.toBe('');
    expect(options[1].id).not.toBe('');
    expect(options[0].id).not.toBe(options[1].id);
    expect(options[0]).toHaveAttribute('aria-selected', 'true');
    expect(options[1]).toHaveAttribute('aria-selected', 'false');
    expect(combobox).toHaveAttribute('aria-activedescendant', options[0].id);

    scrollSpy.mockClear();
    combobox.focus();
    await user.keyboard('{ArrowDown}');

    expect(options[0]).toHaveAttribute('aria-selected', 'false');
    expect(options[1]).toHaveAttribute('aria-selected', 'true');
    expect(combobox).toHaveAttribute('aria-activedescendant', options[1].id);
    expect(scrollSpy).toHaveBeenCalledWith({ block: 'nearest' });
    expect(scrollSpy.mock.instances).toContain(options[1]);

    scrollSpy.mockClear();
    await user.keyboard('{ArrowUp}');

    expect(options[0]).toHaveAttribute('aria-selected', 'true');
    expect(combobox).toHaveAttribute('aria-activedescendant', options[0].id);
    expect(scrollSpy).toHaveBeenCalledWith({ block: 'nearest' });
    expect(scrollSpy.mock.instances).toContain(options[0]);
  });

  it('uses z-palette, bg-scrim backdrop, bg-overlay panel without z-10, IconButton close, and zero legacy tokens', async () => {
    stubConsoleFetch();
    const user = userEvent.setup();

    const { container } = render(
      <ConsoleProvider>
        <CommandPalette />
      </ConsoleProvider>,
    );

    await user.keyboard('{Control>}k{/Control}');

    const dialog = await screen.findByRole('dialog', { name: '全局命令搜索' });
    expect(dialog.className).toContain('z-palette');
    expect(dialog.className).not.toMatch(/\bz-\d+/);

    const backdrop = screen.getByRole('button', { name: '关闭全局命令搜索' });
    expect(backdrop.className).toContain('absolute');
    expect(backdrop.className).toContain('bg-scrim');
    expect(backdrop.className).not.toContain('bg-black/');

    const closeBtn = screen.getByRole('button', { name: '关闭命令面板' });
    expect(closeBtn).toHaveAttribute('title', '关闭命令面板');

    const panel = screen.getByRole('combobox').closest('div.relative');
    expect(panel).not.toBeNull();
    expect(panel?.className).toContain('bg-overlay');
    expect(panel?.className).toContain('shadow-overlay');
    expect(panel?.className).toContain('rounded-xl');
    expect(panel?.className).not.toMatch(/\bz-\d+/);

    const html = container.innerHTML;
    expect(html).not.toContain('var(--');
    expect(html).not.toContain('focus:outline-none');
    expect(html).not.toContain('text-[13.5px]');
  });
});
