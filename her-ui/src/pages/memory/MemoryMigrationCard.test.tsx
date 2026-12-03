import React from 'react';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ToastHost } from '../../components/Primitives';
import { ConsoleProvider } from '../../stores/consoleStore';
import { formatDateTimeMs } from '../../utils/format';
import { MemoryMigrationCard } from './MemoryMigrationCard';

interface FetchCall {
  url: string;
  method: string;
  body?: string;
}

function makeStatus(overrides: Record<string, unknown> = {}) {
  return {
    complete: false,
    backupPath: null,
    provenance: {
      key: 'provenance',
      status: 'pending',
      lastId: 0,
      backupPath: null,
      updatedAt: 0,
    },
    embeddings: {
      key: 'embeddings',
      status: 'pending',
      lastId: 0,
      backupPath: null,
      updatedAt: 0,
    },
    initialCards: {
      key: 'initial_cards',
      status: 'pending',
      lastId: 0,
      backupPath: null,
      updatedAt: 0,
    },
    ...overrides,
  };
}

function stubConsoleFetch(
  handler: (url: string, method: string, body?: string) => Response | Promise<Response>,
): FetchCall[] {
  const calls: FetchCall[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>(async (input, init) => {
      const url = typeof input === 'string' ? input : input.toString();
      const method = init?.method ?? 'GET';
      const body = typeof init?.body === 'string' ? init.body : undefined;
      calls.push({ url, method, body });

      if (url === '/api/auth/status') {
        return new Response(
          JSON.stringify({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      }
      if (url === '/api/settings') {
        return new Response(JSON.stringify({ ok: true, settings: [] }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
      return handler(url, method, body);
    }),
  );
  return calls;
}

describe('MemoryMigrationCard', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/memory');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('loads migration status on mount and renders phases, backupPath, and localized statuses', async () => {
    const calls = stubConsoleFetch((url) => {
      if (url === '/api/memory/migration') {
        return new Response(
          JSON.stringify({
            ok: true,
            dbExists: true,
            status: makeStatus({
              complete: false,
              backupPath: 'C:/backups/pre-migration-1.db',
              provenance: {
                key: 'provenance',
                status: 'completed',
                lastId: 12,
                backupPath: 'C:/backups/pre-migration-1.db',
                updatedAt: 1_760_000_001_000,
              },
              embeddings: {
                key: 'embeddings',
                status: 'skipped_unavailable',
                lastId: 0,
                backupPath: null,
                updatedAt: 1_760_000_002_000,
              },
              initialCards: {
                key: 'initial_cards',
                status: 'in_progress',
                lastId: 4,
                backupPath: null,
                updatedAt: 1_760_000_003_000,
              },
            }),
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      }
      return new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    render(
      <ConsoleProvider>
        <MemoryMigrationCard />
        <ToastHost />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('迁移中')).toBeInTheDocument();
    });

    expect(calls.some((c) => c.url === '/api/memory/migration' && c.method === 'GET')).toBe(true);
    expect(screen.getByText('来源标注回填')).toBeInTheDocument();
    expect(screen.getByText('向量索引构建')).toBeInTheDocument();
    expect(screen.getByText('初始印象卡生成')).toBeInTheDocument();
    expect(screen.getByText('已完成')).toBeInTheDocument();
    expect(screen.getByText('模型不可用已跳过')).toBeInTheDocument();
    expect(screen.getByText('进行中')).toBeInTheDocument();
    expect(screen.getByText('进度 ID #12')).toBeInTheDocument();
    expect(screen.getByText('进度 ID #4')).toBeInTheDocument();
    expect(screen.getByText('C:/backups/pre-migration-1.db')).toBeInTheDocument();
    expect(
      screen.getByText(new RegExp(formatDateTimeMs(1_760_000_001_000).replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))),
    ).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '执行记忆迁移' })).toBeEnabled();
  });

  it('renders dbExists=false state and disables run button', async () => {
    stubConsoleFetch((url) => {
      if (url === '/api/memory/migration') {
        return new Response(
          JSON.stringify({
            ok: true,
            dbExists: false,
            status: makeStatus(),
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      }
      return new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    render(
      <ConsoleProvider>
        <MemoryMigrationCard />
        <ToastHost />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('未创建记忆库')).toBeInTheDocument();
    });

    expect(screen.getByRole('button', { name: '执行记忆迁移' })).toBeDisabled();
    expect(screen.getAllByText('待执行')).toHaveLength(3);
  });

  it('validates maxSteps, triggers POST /api/memory/migration/run, and keeps run button clickable after completion', async () => {
    const calls = stubConsoleFetch((url, method) => {
      if (url === '/api/memory/migration' && method === 'GET') {
        return new Response(
          JSON.stringify({
            ok: true,
            dbExists: true,
            status: makeStatus(),
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      }
      if (url === '/api/memory/migration/run' && method === 'POST') {
        return new Response(
          JSON.stringify({
            ok: true,
            status: makeStatus({
              complete: true,
              backupPath: 'C:/backups/pre-migration-2.db',
              provenance: {
                key: 'provenance',
                status: 'completed',
                lastId: 5,
                backupPath: 'C:/backups/pre-migration-2.db',
                updatedAt: 1_760_000_010_000,
              },
              embeddings: {
                key: 'embeddings',
                status: 'skipped_unavailable',
                lastId: 0,
                backupPath: null,
                updatedAt: 1_760_000_010_500,
              },
              initialCards: {
                key: 'initial_cards',
                status: 'completed',
                lastId: 5,
                backupPath: null,
                updatedAt: 1_760_000_011_000,
              },
            }),
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      }
      return new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    render(
      <ConsoleProvider>
        <MemoryMigrationCard />
        <ToastHost />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('待迁移')).toBeInTheDocument();
    });

    const maxStepsInput = screen.getByLabelText('单次最大步数（可选）');
    const runBtn = screen.getByRole('button', { name: '执行记忆迁移' });

    const invalidValues = ['0', '-2', '1.5', 'abc'];
    for (let i = 0; i < invalidValues.length; i += 1) {
      fireEvent.change(maxStepsInput, { target: { value: invalidValues[i] } });
      fireEvent.click(runBtn);
      await waitFor(() => {
        expect(screen.getAllByText(/正整数/)).toHaveLength(i + 1);
      });
      expect(calls.some((c) => c.url === '/api/memory/migration/run')).toBe(false);
    }

    fireEvent.change(maxStepsInput, { target: { value: '3' } });
    fireEvent.click(runBtn);

    await waitFor(() => {
      const runCall = calls.find((c) => c.url === '/api/memory/migration/run' && c.method === 'POST');
      expect(runCall).toBeDefined();
      expect(JSON.parse(runCall?.body ?? '{}')).toEqual({ maxSteps: 3 });
      expect(screen.getAllByText('已完成').length).toBeGreaterThanOrEqual(1);
    });

    expect(screen.getByText('C:/backups/pre-migration-2.db')).toBeInTheDocument();
    expect(runBtn).toBeEnabled();

    fireEvent.change(maxStepsInput, { target: { value: '' } });
    fireEvent.click(runBtn);

    await waitFor(() => {
      const runCalls = calls.filter((c) => c.url === '/api/memory/migration/run' && c.method === 'POST');
      expect(runCalls).toHaveLength(2);
      expect(JSON.parse(runCalls[1]?.body ?? '{}')).toEqual({});
    });
  });

  it('displays error alert on status fetch failure and toast on run failure, and supports refresh', async () => {
    let failGet = true;
    const calls = stubConsoleFetch((url, method) => {
      if (url === '/api/memory/migration' && method === 'GET') {
        if (failGet) {
          return new Response(JSON.stringify({ ok: false, error: 'sqlite read failed' }), {
            status: 503,
            headers: { 'Content-Type': 'application/json' },
          });
        }
        return new Response(
          JSON.stringify({
            ok: true,
            dbExists: true,
            status: makeStatus(),
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      }
      if (url === '/api/memory/migration/run' && method === 'POST') {
        return new Response(JSON.stringify({ ok: false, error: 'migration lock busy' }), {
          status: 503,
          headers: { 'Content-Type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    render(
      <ConsoleProvider>
        <MemoryMigrationCard />
        <ToastHost />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(screen.getByRole('alert')).toHaveTextContent('sqlite read failed');
    });

    failGet = false;
    fireEvent.click(screen.getByRole('button', { name: '刷新迁移状态' }));

    await waitFor(() => {
      expect(screen.getByText('待迁移')).toBeInTheDocument();
    });
    expect(calls.filter((c) => c.url === '/api/memory/migration')).toHaveLength(2);

    fireEvent.click(screen.getByRole('button', { name: '执行记忆迁移' }));
    await waitFor(() => {
      expect(screen.getByText(/migration lock busy/)).toBeInTheDocument();
    });
  });

  it('preserves in-flight running lock across unmount and remount', async () => {
    let resolveRun!: (value: Response) => void;
    let migrationComplete = false;
    stubConsoleFetch((url, method) => {
      if (url === '/api/memory/migration' && method === 'GET') {
        return new Response(
          JSON.stringify({
            ok: true,
            dbExists: true,
            status: makeStatus({ complete: migrationComplete }),
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      }
      if (url === '/api/memory/migration/run' && method === 'POST') {
        return new Promise<Response>((resolve) => {
          resolveRun = resolve;
        });
      }
      return new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    const view = render(
      <ConsoleProvider>
        <MemoryMigrationCard />
        <ToastHost />
      </ConsoleProvider>,
    );

    const startBtn = await screen.findByRole('button', { name: '执行记忆迁移' });
    await waitFor(() => expect(startBtn).toBeEnabled());
    fireEvent.click(startBtn);

    await waitFor(() => {
      expect(screen.getByRole('button', { name: /迁移执行中/ })).toBeDisabled();
    });

    view.unmount();

    render(
      <ConsoleProvider>
        <MemoryMigrationCard />
        <ToastHost />
      </ConsoleProvider>,
    );

    const remountedBusyBtn = await screen.findByRole('button', { name: /迁移执行中/ });
    expect(remountedBusyBtn).toBeDisabled();

    migrationComplete = true;
    resolveRun(
      new Response(
        JSON.stringify({ ok: true, status: makeStatus({ complete: true }) }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    await waitFor(() => {
      expect(screen.getByRole('button', { name: '执行记忆迁移' })).toBeEnabled();
      expect(screen.getByText('已完成')).toBeInTheDocument();
    });
  });
});
