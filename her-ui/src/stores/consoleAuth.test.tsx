// @vitest-environment-options {"url":"http://her.localhost/"}
import { App } from '../App';
import { ConfirmModal } from '../components/Primitives';
import { SecurityPage } from '../pages/SecurityPage';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { apiRequest } from '../api/client';
import { LoginPage } from '../pages/LoginPage';
import { SetupPage } from '../pages/SetupPage';
import { ConsoleProvider, useConsole } from './consoleStore';

function hold() {
  let release!: () => void;
  const pending = new Promise<void>((resolve) => { release = resolve; });
  return { pending, release };
}

function Session() {
  const { page, authStatus, authLoading, signOut, navigate, refreshAuthAndShell, setInspectorDirty } = useConsole();
  return (
    <>
      <output data-testid="session">{[page, authStatus?.authenticated, authLoading].join('/')}</output>
      {page === 'login' && <LoginPage />}
      {page === 'setup' && <SetupPage />}
      {page === 'security' && <SecurityPage />}
      <ConfirmModal />
      <button onClick={() => setInspectorDirty(true)}>Edit</button>
      <button onClick={() => navigate('login')}>Login</button>
      <button onClick={() => navigate('setup')}>Setup</button>
      <button onClick={() => navigate('security')}>Security</button>
      <button onClick={() => void signOut()}>Sign out</button>
      <button onClick={() => navigate('models')}>Models</button>
      <button onClick={() => void refreshAuthAndShell()}>Refresh status</button>
    </>
  );
}

async function start(path: string) {
  window.history.replaceState(null, '', path);
  const server = {
    authenticated: path === '/',
    passwordSet: !path.startsWith('/setup'),
    status: Promise.resolve(),
    live: Promise.resolve(),
    login: Promise.resolve(),
    deny: false,
    statuses: 0,
    conflict: false,
    switches: 0,
    rotations: 0,
    shells: 0,
    logout: Promise.resolve(),
    logouts: 0,
  };
  vi.stubGlobal('fetch', async (input: string, init: RequestInit) => {
    if (input === '/api/auth/status') {
      server.statuses++;
      const { authenticated, passwordSet } = server;
      await server.status;
      return Response.json({ ok: true, passwordSet, authenticated, requirePasswordLocally: true });
    }
    if (input === '/api/auth/first-run' || input === '/api/auth/login') {
      await server.login;
      if (server.conflict) return Response.json({ ok: false, passwordSet: input === '/api/auth/first-run' }, { status: 409 });
      server.passwordSet = true;
      server.authenticated = !server.deny;
    }
    if (input === '/api/auth/logout') {
      server.logouts++;
      await server.logout;
      server.authenticated = false;
    }
    if (input === '/api/releases') {
      server.shells++;
      await server.live;
    }
    if (input === '/api/auth/change-password') {
      server.rotations++;
      await server.login;
      return Response.json({ ok: false }, { status: 401 });
    }
    if (input === '/api/whitelist') return Response.json({ ok: true, allow: {}, deny: {} });
    if (input === '/api/security' && init.method === 'POST') {
      server.switches++;
      await server.login;
    }
    if (input === '/api/security') return Response.json({ ok: true, security: {}, stateDir: {} });
    if (input === '/api/expired') return Response.json({ ok: false }, { status: 401 });
    return Response.json({ ok: true, settings: [], pending: [], conversations: [] });
  });
  await act(async () => {
    render(<ConsoleProvider><Session /></ConsoleProvider>);
  });
  return server;
}

const click = (name: string) => fireEvent.click(screen.getByRole('button', { name }));
const session = () => screen.getByTestId('session').textContent;

function submit(page: 'login' | 'setup') {
  const ids = page === 'login' ? ['login-password'] : ['setup-console-token', 'setup-password', 'setup-password-confirm'];
  for (const id of ids) {
    fireEvent.change(document.getElementById(id)!, { target: { value: 'test-only-input' } });
  }
  click(page === 'login' ? '登录控制台' : '完成设置并进入控制台');
}

describe('Console authentication ordering', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('identifies the first invalid setup field and keeps the other entries intact', async () => {
    await start('/setup');
    const token = screen.getByLabelText('控制台令牌');
    const password = screen.getByLabelText(/新管理员密码/);
    const confirmation = screen.getByLabelText('确认新密码');
    const submitSetup = () => click('完成设置并进入控制台');
    expect(token).toHaveAccessibleDescription(/data\/console-token/);
    submitSetup();
    expect(token).toHaveFocus();
    expect(token).toHaveAttribute('aria-invalid', 'true');
    expect(token).toHaveAccessibleDescription(/请.*控制台令牌/);
    fireEvent.change(token, { target: { value: 'fixture-entry' } });
    expect(token).not.toHaveAttribute('aria-invalid', 'true');
    expect(screen.queryByRole('alert')).toBeNull();
    submitSetup();
    expect(password).toHaveFocus();
    expect(password).toHaveAccessibleDescription(/至少.*8/);
    fireEvent.change(password, { target: { value: 'fixture-phrase' } });
    submitSetup();
    expect(confirmation).toHaveFocus();
    expect(confirmation).toHaveAccessibleDescription(/不一致/);
    expect(token).toHaveValue('fixture-entry');
    expect(password).toHaveValue('fixture-phrase');
    fireEvent.change(confirmation, { target: { value: 'fixture-phrase' } });
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('returns focus to the missing login password and clears its error on edit', async () => {
    await start('/login');
    const password = screen.getByLabelText('管理员密码');
    click('登录控制台');
    expect(password).toHaveFocus();
    expect(password).toHaveAttribute('aria-invalid', 'true');
    expect(password).toHaveAccessibleDescription('请输入管理员密码');
    fireEvent.change(password, { target: { value: 'local' } });
    expect(password).not.toHaveAttribute('aria-invalid', 'true');
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it.each(['login', 'setup'] as const)('does not reopen the workbench when the %s shell finishes after logout', async (page) => {
    const server = await start(page === 'login' ? '/login?next=%2Fsettings' : '/setup');
    const live = hold();
    server.live = live.pending;
    submit(page);
    const destination = page === 'login' ? 'settings' : 'overview';
    await waitFor(() => expect(session()).toBe(destination + '/true/true'));
    click('Sign out');
    await waitFor(() => expect(window.location.pathname).toBe('/login'));
    await act(async () => live.release());
    expect(session()).toBe('login/false/false');
    expect(window.location.pathname).toBe('/login');
  });

  it('keeps manual navigation after login with an invalid return URL', async () => {
    const server = await start('/login?next=%2F%2Fexample.invalid');
    const live = hold();
    server.live = live.pending;
    submit('login');
    await waitFor(() => expect(session()).toBe('overview/true/true'));
    click('Models');
    await act(async () => live.release());
    expect(session()).toBe('models/true/false');
  });

  it('does not leave login when status rejects a completed submission', async () => {
    const server = await start('/login');
    server.deny = true;
    await act(async () => { submit('login'); });
    expect(server.statuses).toBe(2);
    expect(session()).toBe('login/false/false');
  });

  it.each(['setup', 'login'] as const)('reconciles the session after leaving a pending %s form', async (page) => {
    const server = await start('/' + page);
    const post = hold();
    server.login = post.pending;
    submit(page);
    click('Models');
    await act(async () => post.release());
    expect(window.location.pathname).toBe('/models');
    expect(session()).toBe('models/true/false');
    expect(server.shells).toBe(1);
  });

  it.each(['setup', 'login'] as const)('ignores a conflict from a discarded %s form', async (page) => {
    const server = await start('/' + page);
    const post = hold();
    server.login = post.pending;
    server.conflict = true;
    submit(page);
    click('Models');
    click(page === 'login' ? 'Login' : 'Setup');
    await act(async () => post.release());
    expect(window.location.pathname).toBe('/' + page);
  });

  it('preserves a newer auth page when login status was delayed', async () => {
    const server = await start('/login');
    const status = hold();
    server.status = status.pending;
    server.deny = true;
    await act(async () => { submit('login'); });
    expect(server.statuses).toBe(2);
    click('Setup');
    await act(async () => status.release());
    expect(window.location.pathname).toBe('/setup');
  });

  it('discovers first run before any protected dashboard requests', async () => {
    window.history.replaceState(null, '', '/');
    const status = hold();
    const reads: string[] = [];
    vi.stubGlobal('fetch', async (input: string) => {
      if (input === '/api/auth/status') {
        await status.pending;
        return Response.json({ ok: true, passwordSet: false, authenticated: false });
      }
      reads.push(input);
      return Response.json({ ok: false }, { status: 401 });
    });
    await act(async () => { render(<App />); });
    await act(async () => status.release());
    expect(window.location.pathname).toBe('/setup');
    expect(screen.getByRole('heading', { name: '首次设置管理员密码' })).toBeVisible();
    expect(reads).toEqual([]);
  });

  it('offers a retry without loading the dashboard when initial browser status fails', async () => {
    window.history.replaceState(null, '', '/');
    let attempts = 0;
    const reads: string[] = [];
    vi.stubGlobal('fetch', async (input: string) => {
      if (input === '/api/auth/status') {
        if (++attempts === 1) return Response.json({ ok: false }, { status: 503 });
        return Response.json({ ok: true, authenticated: false, passwordSet: true });
      }
      reads.push(input);
      return Response.json({ ok: false }, { status: 401 });
    });
    await act(async () => { render(<App />); });
    expect(reads).toEqual([]);
    click('重试');
    expect(await screen.findByRole('button', { name: '登录控制台' })).toBeVisible();
    expect(attempts).toBe(2);
    expect(reads).toEqual([]);
  });

  it('ignores a late password change error after leaving security settings', async () => {
    const server = await start('/');
    const post = hold();
    server.login = post.pending;
    await act(async () => { click('Security'); });
    for (const label of ['当前密码', '新密码', '确认新密码']) {
      fireEvent.change(screen.getByLabelText(label), { target: { value: 'test-only-input' } });
    }
    click('更新密码');
    expect(server.rotations).toBe(1);
    click('Models');
    await act(async () => post.release());
    expect(server.statuses).toBe(1);
  });

  it('keeps a confirmed Back navigation when status was already pending', async () => {
    const server = await start('/login');
    await act(async () => { submit('login'); });
    expect(session()).toBe('overview/true/false');
    const status = hold();
    server.status = status.pending;
    click('Edit');
    click('Refresh status');
    window.history.back();
    const confirm = await screen.findByRole('button', { name: '放弃并离开' });
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    fireEvent.click(confirm);
    await waitFor(() => expect(session()).toBe('login/true/true'));
    await act(async () => status.release());
    expect(window.location.pathname).toBe('/login');
  });

  it('does not restart an auth check on a new page when a security switch finishes', async () => {
    const server = await start('/');
    const save = hold();
    server.login = save.pending;
    await act(async () => { click('Security'); });
    fireEvent.click(screen.getByRole('switch', { name: '本机回环仍需密码登录' }));
    click('确认修改');
    await waitFor(() => expect(server.switches).toBe(1));
    click('Login');
    await act(async () => save.release());
    expect(window.location.pathname).toBe('/login');
    expect(server.statuses).toBe(1);
  });

  it('ignores a status response captured before sign out', async () => {
    const server = await start('/');
    const stale = hold();
    server.status = stale.pending;
    click('Refresh status');
    expect(server.statuses).toBe(2);
    click('Sign out');
    await waitFor(() => expect(window.location.pathname).toBe('/login'));
    await act(async () => stale.release());
    expect(session()).toBe('login/false/false');
  });

  it('accepts only one logout while the request is pending', async () => {
    const server = await start('/');
    const logout = hold();
    server.logout = logout.pending;
    click('Sign out');
    click('Sign out');
    await act(async () => logout.release());
    expect(server.logouts).toBe(1);
    expect(session()).toBe('login/false/false');
  });

  it('keeps an expired session on the login page when a stale auth check completes', async () => {
    const server = await start('/');
    const stale = hold();
    server.status = stale.pending;
    click('Refresh status');
    await act(async () => {
      await expect(apiRequest('/api/expired')).rejects.toMatchObject({ status: 401 });
    });
    expect(window.location.pathname).toBe('/login');
    await act(async () => stale.release());
    expect(session()).toBe('login/false/false');
  });

  it('keeps a newer signed-out status over an older successful one', async () => {
    const server = await start('/');
    const stale = hold();
    server.status = stale.pending;
    click('Refresh status');
    server.authenticated = false;
    server.status = Promise.resolve();
    click('Refresh status');
    await waitFor(() => expect(session()).toBe('login/false/false'));
    await act(async () => stale.release());
    expect(session()).toBe('login/false/false');
  });
});
