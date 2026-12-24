import React from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider, useConsole } from './consoleStore';
import { getSessionRevision, subscribeSession } from '../api/client';

function mockConsoleFetch(authenticated = true) {
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>(async (input) => {
      const url = typeof input === 'string' ? input : input.toString();
      let payload: Record<string, unknown> = { ok: true };
      if (url === '/api/auth/status') {
        payload = { ok: true, passwordSet: true, authenticated, authKind: authenticated ? 'browser' : null };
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
}

function stubMatchMedia(prefersDark: boolean) {
  Object.defineProperty(window, 'matchMedia', {
    writable: true,
    configurable: true,
    value: vi.fn().mockImplementation((query: string) => ({
      matches: query === '(prefers-color-scheme: dark)' ? prefersDark : false,
      media: query,
      onchange: null,
      addListener: vi.fn(),
      removeListener: vi.fn(),
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      dispatchEvent: vi.fn(),
    })),
  });
}

const ThemeProbe: React.FC = () => {
  const { theme, toggleTheme } = useConsole();
  return (
    <div>
      <span data-testid="theme">{theme}</span>
      <button type="button" onClick={toggleTheme}>
        toggle
      </button>
    </div>
  );
};

describe('ConsoleProvider theme initialization and persistence', () => {
  beforeEach(() => {
    window.localStorage.clear();
    document.documentElement.classList.remove('dark');
    window.history.replaceState(null, '', '/');
    mockConsoleFetch(true);
  });

  afterEach(() => {
    vi.restoreAllMocks();
    window.localStorage.clear();
    document.documentElement.classList.remove('dark');
  });

  it('initializes from OS prefers-color-scheme: dark when localStorage.herTheme is unset without persisting on mount', async () => {
    stubMatchMedia(true);

    await act(async () => {
      render(
        <ConsoleProvider>
          <ThemeProbe />
        </ConsoleProvider>,
      );
    });

    expect(screen.getByTestId('theme').textContent).toBe('dark');
    expect(document.documentElement.classList.contains('dark')).toBe(true);
    expect(window.localStorage.getItem('herTheme')).toBeNull();
  });

  it('respects stored localStorage.herTheme over OS preference and persists only on explicit toggleTheme', async () => {
    stubMatchMedia(true);
    window.localStorage.setItem('herTheme', 'light');

    await act(async () => {
      render(
        <ConsoleProvider>
          <ThemeProbe />
        </ConsoleProvider>,
      );
    });

    expect(screen.getByTestId('theme').textContent).toBe('light');
    expect(document.documentElement.classList.contains('dark')).toBe(false);

    await act(async () => {
      screen.getByRole('button', { name: 'toggle' }).click();
    });

    expect(screen.getByTestId('theme').textContent).toBe('dark');
    expect(document.documentElement.classList.contains('dark')).toBe(true);
    expect(window.localStorage.getItem('herTheme')).toBe('dark');
  });
});

const BeforeUnloadProbe: React.FC = () => {
  const { setDirtyEntry, setInspectorDirty } = useConsole();
  return (
    <div>
      <button
        type="button"
        onClick={() =>
          setDirtyEntry({
            count: 2,
            label: '测试修改',
            onSave: () => {},
            onDiscard: () => {},
          })
        }
      >
        dirty-page
      </button>
      <button type="button" onClick={() => setDirtyEntry(null)}>
        clean-page
      </button>
      <button type="button" onClick={() => setInspectorDirty(true)}>
        dirty-inspector
      </button>
      <button type="button" onClick={() => setInspectorDirty(false)}>
        clean-inspector
      </button>
    </div>
  );
};

function dispatchBeforeUnload(): Event {
  const event = new Event('beforeunload', { cancelable: true });
  Object.defineProperty(event, 'returnValue', {
    writable: true,
    value: undefined,
  });
  window.dispatchEvent(event);
  return event;
}

describe('ConsoleProvider beforeunload dirty guard', () => {
  beforeEach(() => {
    window.localStorage.clear();
    window.history.replaceState(null, '', '/');
    mockConsoleFetch(true);
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('registers beforeunload when page or inspector is dirty and unregisters when clean', async () => {
    await act(async () => {
      render(
        <ConsoleProvider>
          <BeforeUnloadProbe />
        </ConsoleProvider>,
      );
    });

    expect(dispatchBeforeUnload().defaultPrevented).toBe(false);

    await act(async () => {
      screen.getByRole('button', { name: 'dirty-page' }).click();
    });
    const pageEvent = dispatchBeforeUnload();
    expect(pageEvent.defaultPrevented).toBe(true);
    expect((pageEvent as BeforeUnloadEvent).returnValue).toBe('');

    await act(async () => {
      screen.getByRole('button', { name: 'clean-page' }).click();
    });
    expect(dispatchBeforeUnload().defaultPrevented).toBe(false);

    await act(async () => {
      screen.getByRole('button', { name: 'dirty-inspector' }).click();
    });
    const inspEvent = dispatchBeforeUnload();
    expect(inspEvent.defaultPrevented).toBe(true);

    await act(async () => {
      screen.getByRole('button', { name: 'clean-inspector' }).click();
    });
    expect(dispatchBeforeUnload().defaultPrevented).toBe(false);
  });
});

interface ShortcutProbeProps {
  onPageSave: () => void;
  onInspectorSave: () => void;
}

const ShortcutProbe: React.FC<ShortcutProbeProps> = ({ onPageSave, onInspectorSave }) => {
  const { setDirtyEntry, setInspector, setInspectorDirty, openConfirm, setPaletteOpen, page } =
    useConsole();
  return (
    <div>
      <span data-testid="page">{page}</span>
      <button
        type="button"
        onClick={() =>
          setDirtyEntry({
            count: 1,
            label: '页面修改',
            onSave: onPageSave,
            onDiscard: () => {},
          })
        }
      >
        page-dirty
      </button>
      <button
        type="button"
        onClick={() =>
          setDirtyEntry({
            count: 1,
            label: '页面有校验错误',
            hasValidationErrors: true,
            onSave: onPageSave,
            onDiscard: () => {},
          })
        }
      >
        page-invalid
      </button>
      <button type="button" onClick={() => setInspector({ kind: 'setting', key: 'reply.enabled' })}>
        open-inspector
      </button>
      <button type="button" onClick={() => setInspector(null)}>
        close-inspector
      </button>
      <button
        type="button"
        onClick={() => setInspectorDirty(true, { onSave: onInspectorSave })}
      >
        inspector-dirty
      </button>
      <button
        type="button"
        onClick={() =>
          setInspectorDirty(true, { hasValidationErrors: true, onSave: onInspectorSave })
        }
      >
        inspector-invalid
      </button>
      <button type="button" onClick={() => setInspectorDirty(false)}>
        inspector-clean
      </button>
      <button
        type="button"
        onClick={() =>
          openConfirm({
            title: '确认',
            description: '确认操作',
            onConfirm: () => {},
          })
        }
      >
        open-confirm
      </button>
      <button type="button" onClick={() => setPaletteOpen(true)}>
        open-palette
      </button>
    </div>
  );
};

function dispatchSaveKey(metaKey = false): KeyboardEvent {
  const event = new KeyboardEvent('keydown', {
    key: 's',
    ctrlKey: !metaKey,
    metaKey,
    cancelable: true,
    bubbles: true,
  });
  window.dispatchEvent(event);
  return event;
}

describe('ConsoleProvider global Ctrl+S / Cmd+S shortcut', () => {
  beforeEach(() => {
    window.localStorage.clear();
    window.history.replaceState(null, '', '/');
    mockConsoleFetch(true);
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('calls preventDefault on authenticated views and skips on login/setup views', async () => {
    const onPageSave = vi.fn();
    const onInspectorSave = vi.fn();

    await act(async () => {
      render(
        <ConsoleProvider>
          <ShortcutProbe onPageSave={onPageSave} onInspectorSave={onInspectorSave} />
        </ConsoleProvider>,
      );
    });

    expect(dispatchSaveKey(false).defaultPrevented).toBe(true);
    expect(dispatchSaveKey(true).defaultPrevented).toBe(true);
    expect(onPageSave).not.toHaveBeenCalled();

    // Unauthenticated /login route should NOT intercept Ctrl+S.
    cleanup();
    window.history.replaceState(null, '', '/login');
    mockConsoleFetch(false);
    await act(async () => {
      render(
        <ConsoleProvider>
          <ShortcutProbe onPageSave={onPageSave} onInspectorSave={onInspectorSave} />
        </ConsoleProvider>,
      );
    });
    expect(dispatchSaveKey(false).defaultPrevented).toBe(false);
  });

  it('leaves composition control keys to the editor, including WebView keyCode 229', async () => {
    const save = vi.fn();
    await act(async () => {
      render(
        <ConsoleProvider>
          <ShortcutProbe onPageSave={save} onInspectorSave={vi.fn()} />
          <input aria-label="editor" />
        </ConsoleProvider>,
      );
    });
    fireEvent.click(screen.getByRole('button', { name: 'page-dirty' }));
    const editor = screen.getByLabelText('editor');
    editor.focus();
    fireEvent.compositionStart(editor);
    fireEvent.keyDown(editor, { key: 's', ctrlKey: true });
    fireEvent.keyDown(editor, { key: 's', metaKey: true });
    fireEvent.compositionEnd(editor);
    fireEvent.keyDown(editor, { key: 's', ctrlKey: true, keyCode: 229 });
    expect(save).not.toHaveBeenCalled();
    fireEvent.keyDown(editor, { key: 's', ctrlKey: true });
    expect(save).toHaveBeenCalledTimes(1);
  });

  it('prioritizes open dirty inspector over page sticky save bar and blocks when invalid, modal, or palette is open', async () => {
    const onPageSave = vi.fn();
    const onInspectorSave = vi.fn();

    await act(async () => {
      render(
        <ConsoleProvider>
          <ShortcutProbe onPageSave={onPageSave} onInspectorSave={onInspectorSave} />
        </ConsoleProvider>,
      );
    });

    // 1. Page dirty only -> invokes page save.
    await act(async () => {
      screen.getByRole('button', { name: 'page-dirty' }).click();
    });
    await act(async () => {
      expect(dispatchSaveKey(false).defaultPrevented).toBe(true);
    });
    expect(onPageSave).toHaveBeenCalledTimes(1);
    expect(onInspectorSave).not.toHaveBeenCalled();

    // 2. Open dirty inspector -> prioritizes inspector save over page save.
    await act(async () => {
      screen.getByRole('button', { name: 'open-inspector' }).click();
      screen.getByRole('button', { name: 'inspector-dirty' }).click();
    });
    await act(async () => {
      expect(dispatchSaveKey(true).defaultPrevented).toBe(true);
    });
    expect(onInspectorSave).toHaveBeenCalledTimes(1);
    expect(onPageSave).toHaveBeenCalledTimes(1);

    // 3. Inspector has validation errors -> blocks BOTH inspector and page save (no fall-through).
    await act(async () => {
      screen.getByRole('button', { name: 'inspector-invalid' }).click();
    });
    await act(async () => {
      expect(dispatchSaveKey(false).defaultPrevented).toBe(true);
    });
    expect(onInspectorSave).toHaveBeenCalledTimes(1);
    expect(onPageSave).toHaveBeenCalledTimes(1);

    // 4. Clean inspector + page validation error -> blocks page save.
    await act(async () => {
      screen.getByRole('button', { name: 'inspector-clean' }).click();
      screen.getByRole('button', { name: 'close-inspector' }).click();
      screen.getByRole('button', { name: 'page-invalid' }).click();
    });
    await act(async () => {
      expect(dispatchSaveKey(false).defaultPrevented).toBe(true);
    });
    expect(onPageSave).toHaveBeenCalledTimes(1);

    // 5. Blocked when confirm modal or palette is open.
    await act(async () => {
      screen.getByRole('button', { name: 'page-dirty' }).click();
      screen.getByRole('button', { name: 'open-confirm' }).click();
    });
    await act(async () => {
      expect(dispatchSaveKey(false).defaultPrevented).toBe(true);
    });
    expect(onPageSave).toHaveBeenCalledTimes(1);

    // Palette open also blocks.
    await act(async () => {
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    });
    await act(async () => {
      screen.getByRole('button', { name: 'open-palette' }).click();
    });
    await act(async () => {
      expect(dispatchSaveKey(false).defaultPrevented).toBe(true);
    });
    expect(onPageSave).toHaveBeenCalledTimes(1);
  });

  it('does not clear an in-flight ConfirmModal on popstate while confirmBusy is true', async () => {
    const BusyConfirmProbe: React.FC = () => {
      const { confirmRequest, confirmBusy, openConfirm, setConfirmBusy } = useConsole();
      return (
        <div>
          <span data-testid="confirm-title">{confirmRequest?.title ?? 'none'}</span>
          <span data-testid="confirm-busy">{String(confirmBusy)}</span>
          <button
            type="button"
            onClick={() =>
              openConfirm({
                title: '正在执行的操作',
                description: '请稍候',
                onConfirm: () => {},
              })
            }
          >
            open
          </button>
          <button type="button" onClick={() => setConfirmBusy(true)}>
            mark-busy
          </button>
          <button type="button" onClick={() => setConfirmBusy(false)}>
            mark-idle
          </button>
        </div>
      );
    };

    await act(async () => {
      render(
        <ConsoleProvider>
          <BusyConfirmProbe />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'open' }).click();
      screen.getByRole('button', { name: 'mark-busy' }).click();
    });
    expect(screen.getByTestId('confirm-title')).toHaveTextContent('正在执行的操作');

    await act(async () => {
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    expect(screen.getByTestId('confirm-title')).toHaveTextContent('正在执行的操作');

    await act(async () => {
      screen.getByRole('button', { name: 'mark-idle' }).click();
    });
    await act(async () => {
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    expect(screen.getByTestId('confirm-title')).toHaveTextContent('none');
  });
});

describe('ConsoleProvider signOut live-poll guard', () => {
  beforeEach(() => {
    window.localStorage.clear();
    window.history.replaceState(null, '', '/');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('suppresses live polling and unauthorized redirect while signOut is in flight', async () => {
    let resolveLogout!: () => void;
    const logoutGate = new Promise<void>((res) => {
      resolveLogout = res;
    });
    let statusCallsAfterLogoutStart = 0;
    let logoutStarted = false;

    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return new Response(
            JSON.stringify({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        if (url === '/api/auth/logout') {
          logoutStarted = true;
          await logoutGate;
          return new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          });
        }
        if (url === '/api/status') {
          if (logoutStarted) statusCallsAfterLogoutStart += 1;
          return new Response(JSON.stringify({ ok: true, mode: 'mimic', socialV2Paused: false }), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          });
        }
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    const SignOutProbe: React.FC = () => {
      const { signOut, refreshLiveData, expiredNotice, page } = useConsole();
      return (
        <div>
          <span data-testid="page">{page}</span>
          <span data-testid="expired">{expiredNotice ?? ''}</span>
          <button type="button" onClick={() => void signOut()}>
            sign-out
          </button>
          <button type="button" onClick={() => void refreshLiveData()}>
            poll-now
          </button>
        </div>
      );
    };

    await act(async () => {
      render(
        <ConsoleProvider>
          <SignOutProbe />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'sign-out' }).click();
    });

    await act(async () => {
      screen.getByRole('button', { name: 'poll-now' }).click();
      document.dispatchEvent(new Event('visibilitychange'));
    });

    expect(statusCallsAfterLogoutStart).toBe(0);

    await act(async () => {
      resolveLogout();
    });

    expect(screen.getByTestId('page')).toHaveTextContent('login');
    expect(screen.getByTestId('expired')).toHaveTextContent('');
  });

  it('notifies session listeners before local desktop sign-out fallback', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
        }
        if (url === '/api/auth/logout') throw new TypeError('network unavailable');
        return Response.json({ ok: true });
      }),
    );
    const listener = vi.fn();
    const unsubscribe = subscribeSession(listener);
    const Probe: React.FC = () => {
      const { signOut, page } = useConsole();
      return (
        <div>
          <span data-testid="fallback-page">{page}</span>
          <button type="button" onClick={() => void signOut()}>fallback-sign-out</button>
        </div>
      );
    };
    try {
      render(<ConsoleProvider><Probe /></ConsoleProvider>);
      const before = getSessionRevision();
      await act(async () => {
        screen.getByRole('button', { name: 'fallback-sign-out' }).click();
      });
      await waitFor(() => expect(screen.getByTestId('fallback-page')).toHaveTextContent('login'));
      expect(getSessionRevision()).toBe(before + 1);
      expect(listener).toHaveBeenCalledTimes(1);
    } finally {
      unsubscribe();
    }
  });
});
