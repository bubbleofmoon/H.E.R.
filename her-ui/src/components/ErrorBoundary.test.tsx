import React from 'react';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ErrorBoundary } from './ErrorBoundary';
import { WorkbenchLayout } from '../layouts/WorkbenchLayout';
import { ConsoleProvider, useConsole } from '../stores/consoleStore';

let throwInAuditInspector = false;

vi.mock('./AuditInspector', () => ({
  AuditInspector: ({ auditId }: { auditId: string }) => {
    if (throwInAuditInspector) {
      throw new Error(`Audit render boom for ${auditId} with token=secret-audit-tok`);
    }
    return <div data-testid="audit-inspector-ok">Audit OK: {auditId}</div>;
  },
}));

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  });
}

function stubAuthenticatedConsoleFetch() {
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>(async (input) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.startsWith('/api/auth/status')) {
        return jsonResponse({
          ok: true,
          passwordSet: true,
          authenticated: true,
          authKind: 'browser',
        });
      }
      if (url.startsWith('/api/status')) {
        return jsonResponse({ ok: true, mode: 'reserved2', socialV2Paused: false });
      }
      if (url.startsWith('/api/pending')) {
        return jsonResponse({ ok: true, pending: [] });
      }
      if (url.startsWith('/api/settings')) {
        return jsonResponse({ ok: true, settings: [] });
      }
      if (url.startsWith('/api/socialV2/states')) {
        return jsonResponse({ ok: true, conversations: [] });
      }
      if (url.startsWith('/api/qq/login')) {
        return jsonResponse({ ok: true, state: 'logged-in', processes: [] });
      }
      if (url.startsWith('/api/releases')) {
        return jsonResponse({ ok: true, available: null });
      }
      return jsonResponse({ ok: true });
    }),
  );
}

const CrashyWidget: React.FC<{
  shouldThrow: boolean | (() => boolean);
  error?: Error;
  label?: string;
}> = ({ shouldThrow, error, label = 'healthy-content' }) => {
  const fails = typeof shouldThrow === 'function' ? shouldThrow() : shouldThrow;
  if (fails) {
    throw error ?? new Error('widget crashed');
  }
  return <div>{label}</div>;
};

describe('ErrorBoundary component', () => {
  let consoleErrorSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
  });

  afterEach(() => {
    consoleErrorSpy.mockRestore();
    vi.restoreAllMocks();
  });

  it('catches page errors, supports Retry and Back to Overview, and auto-resets on resetKey change', () => {
    const onGoOverview = vi.fn();
    let shouldThrow = true;

    const { rerender } = render(
      <ErrorBoundary scope="page" resetKey="settings" onGoOverview={onGoOverview}>
        <CrashyWidget shouldThrow={() => shouldThrow} label="settings-ok" />
      </ErrorBoundary>,
    );

    expect(screen.getByRole('alert')).toBeInTheDocument();
    expect(screen.getByText('页面渲染发生异常')).toBeInTheDocument();
    expect(screen.queryByText('settings-ok')).not.toBeInTheDocument();

    // Retry resets error state and re-renders children.
    shouldThrow = false;
    fireEvent.click(screen.getByRole('button', { name: '重试' }));
    expect(screen.getByText('settings-ok')).toBeInTheDocument();

    // Throw again, then Back to Overview calls onGoOverview and clears error.
    shouldThrow = true;
    rerender(
      <ErrorBoundary scope="page" resetKey="settings" onGoOverview={onGoOverview}>
        <CrashyWidget shouldThrow={shouldThrow} label="settings-ok" />
      </ErrorBoundary>,
    );
    expect(screen.getByText('页面渲染发生异常')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '返回总览' }));
    expect(onGoOverview).toHaveBeenCalledTimes(1);

    // Throw again on 'models', then change resetKey to 'schedule' -> auto-resets cleanly.
    rerender(
      <ErrorBoundary scope="page" resetKey="models" onGoOverview={onGoOverview}>
        <CrashyWidget shouldThrow={true} label="models-ok" />
      </ErrorBoundary>,
    );
    expect(screen.getByText('页面渲染发生异常')).toBeInTheDocument();

    rerender(
      <ErrorBoundary scope="page" resetKey="schedule" onGoOverview={onGoOverview}>
        <CrashyWidget shouldThrow={false} label="schedule-ok" />
      </ErrorBoundary>,
    );
    expect(screen.queryByText('页面渲染发生异常')).not.toBeInTheDocument();
    expect(screen.getByText('schedule-ok')).toBeInTheDocument();
  });

  it('renders drawer recovery actions including Close Drawer when scope is drawer', () => {
    const onGoOverview = vi.fn();
    const onCloseDrawer = vi.fn();

    render(
      <ErrorBoundary
        scope="drawer"
        resetKey="audit:1"
        onGoOverview={onGoOverview}
        onCloseDrawer={onCloseDrawer}
      >
        <CrashyWidget shouldThrow={true} />
      </ErrorBoundary>,
    );

    expect(screen.getByText('抽屉视图渲染异常')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '关闭抽屉' }));
    expect(onCloseDrawer).toHaveBeenCalledTimes(1);
  });

  it('scrubs tokens, Bearer secrets, headers, passwords, and cookies from collapsible details without exposing stack traces', () => {
    const leakyError = new TypeError(
      'GET /api/x?token=tok_secret_123&ok=1 Authorization: Bearer jwt.secret.abc x-console-token: console-secret-999 password=myPass123 Cookie: her_session=sess_xyz; foo=bar',
    );
    leakyError.stack =
      'TypeError: secret stack\n    at SensitiveInternalFn (C:/secret/path/file.tsx:42:9)';

    render(
      <ErrorBoundary scope="page" resetKey="overview">
        <CrashyWidget shouldThrow={true} error={leakyError} />
      </ErrorBoundary>,
    );

    const summary = screen.getByText('错误详情（已脱敏）');
    const details = summary.closest('details');
    expect(details).not.toBeNull();
    expect(details?.open).toBe(false);

    fireEvent.click(summary);
    const text = details?.textContent ?? '';
    expect(text).toContain('TypeError');
    expect(text).toContain('ok=1');
    expect(text).toContain('[REDACTED]');
    expect(text).not.toContain('tok_secret_123');
    expect(text).not.toContain('jwt.secret.abc');
    expect(text).not.toContain('console-secret-999');
    expect(text).not.toContain('myPass123');
    expect(text).not.toContain('sess_xyz');
    expect(text).not.toContain('SensitiveInternalFn');
  });

  it('uses Callout alert and semantic tokens with zero legacy var(-- classes', () => {
    const { container } = render(
      <ErrorBoundary scope="page" resetKey="overview">
        <CrashyWidget shouldThrow={true} />
      </ErrorBoundary>,
    );

    const alert = screen.getByRole('alert');
    expect(alert.className).toContain('bg-danger-soft');
    expect(alert.className).toContain('border-danger-border');
    expect(container.innerHTML).not.toContain('var(--');
    expect(container.innerHTML).not.toContain('border-rose-');
  });
});

const RouteAndDrawerHarness: React.FC = () => {
  const { page, setInspector } = useConsole();
  return (
    <WorkbenchLayout>
      {page === 'settings' ? (
        <CrashyWidget shouldThrow={true} error={new Error('settings page crashed')} />
      ) : (
        <div data-testid="main-page-ok">
          <span>当前页面: {page}</span>
          <button type="button" onClick={() => setInspector({ kind: 'audit', id: 'a-bad' })}>
            打开异常审计
          </button>
          <button type="button" onClick={() => setInspector({ kind: 'audit', id: 'a-good' })}>
            打开正常审计
          </button>
        </div>
      )}
    </WorkbenchLayout>
  );
};

describe('WorkbenchLayout and InspectorDrawer ErrorBoundary integration', () => {
  let consoleErrorSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    throwInAuditInspector = false;
    window.history.replaceState(null, '', '/');
    consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
  });

  afterEach(() => {
    consoleErrorSpy.mockRestore();
    vi.restoreAllMocks();
  });

  it('contains page render crashes in WorkbenchLayout while keeping navigation functional and auto-resetting on route change', async () => {
    stubAuthenticatedConsoleFetch();

    render(
      <ConsoleProvider>
        <RouteAndDrawerHarness />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('main-page-ok')).toBeInTheDocument();
    });

    // Navigate to settings route which throws during render.
    fireEvent.click(screen.getAllByRole('button', { name: '设置' })[0]);
    expect(screen.getByText('页面渲染发生异常')).toBeInTheDocument();

    // Sidebar navigation stays functional and resets ErrorBoundary when navigating away.
    fireEvent.click(screen.getAllByRole('button', { name: '总览' })[0]);
    expect(screen.queryByText('页面渲染发生异常')).not.toBeInTheDocument();
    expect(screen.getByTestId('main-page-ok')).toBeInTheDocument();
  });

  it('contains drawer render crashes without affecting the main page and resets on target switch or close', async () => {
    stubAuthenticatedConsoleFetch();

    render(
      <ConsoleProvider>
        <RouteAndDrawerHarness />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('main-page-ok')).toBeInTheDocument();
    });

    throwInAuditInspector = true;
    fireEvent.click(screen.getByRole('button', { name: '打开异常审计' }));

    // Drawer shows recovery card while main page stays intact.
    expect(screen.getByText('抽屉视图渲染异常')).toBeInTheDocument();
    expect(screen.getByTestId('main-page-ok')).toBeInTheDocument();
    expect(screen.queryByText('页面渲染发生异常')).not.toBeInTheDocument();

    // Switching target resets the drawer boundary cleanly.
    throwInAuditInspector = false;
    fireEvent.click(screen.getByRole('button', { name: '打开正常审计' }));
    expect(screen.queryByText('抽屉视图渲染异常')).not.toBeInTheDocument();
    expect(screen.getByTestId('audit-inspector-ok')).toHaveTextContent('Audit OK: a-good');

    // Crash again and close drawer; reopening same target mounts clean.
    throwInAuditInspector = true;
    fireEvent.click(screen.getByRole('button', { name: '打开异常审计' }));
    expect(screen.getByText('抽屉视图渲染异常')).toBeInTheDocument();
    const closeButtons = screen.getAllByRole('button', { name: '关闭抽屉' });
    fireEvent.click(closeButtons[closeButtons.length - 1]);
    expect(screen.queryByText('抽屉视图渲染异常')).not.toBeInTheDocument();

    throwInAuditInspector = false;
    fireEvent.click(screen.getByRole('button', { name: '打开异常审计' }));
    expect(screen.getByTestId('audit-inspector-ok')).toHaveTextContent('Audit OK: a-bad');
  });
});
