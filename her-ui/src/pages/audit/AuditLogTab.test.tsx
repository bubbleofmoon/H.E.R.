import React from 'react';
import { fireEvent, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { AuditLogTab } from './AuditLogTab';

describe('AuditLogTab loading skeletons and empty-state variants', () => {
  it('renders skeleton lines while initial loading is active with no entries', () => {
    const { container } = render(
      <AuditLogTab
        entries={[]}
        error={null}
        limit={50}
        loading={true}
        inspector={null}
        onInspect={vi.fn()}
        onRetry={vi.fn()}
        onLoadMore={vi.fn()}
      />,
    );

    expect(container.querySelectorAll('.animate-pulse').length).toBeGreaterThan(0);
    expect(screen.queryByText('正在读取审计记录…')).not.toBeInTheDocument();
  });

  it('distinguishes zero-data empty state from filtered-empty state with one-click clear-filters', async () => {
    const user = userEvent.setup();
    const { rerender } = render(
      <AuditLogTab
        entries={[]}
        error={null}
        limit={50}
        loading={false}
        inspector={null}
        onInspect={vi.fn()}
        onRetry={vi.fn()}
        onLoadMore={vi.fn()}
      />,
    );

    expect(screen.getByText('暂无审计日志')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: '清空筛选' })).not.toBeInTheDocument();

    rerender(
      <AuditLogTab
        entries={[
          {
            id: 'audit-1',
            ts: Date.UTC(2025, 0, 1),
            method: 'POST',
            path: '/api/settings/set',
            status: 200,
            ok: true,
            files: [
              {
                file: 'settings.json',
                backup: 'settings.json.bak',
                beforeSha: 'aaa',
                afterSha: 'bbb',
              },
            ],
          },
        ]}
        error={null}
        limit={50}
        loading={false}
        inspector={null}
        onInspect={vi.fn()}
        onRetry={vi.fn()}
        onLoadMore={vi.fn()}
      />,
    );

    expect(screen.getByText('/api/settings/set')).toBeInTheDocument();

    await user.type(screen.getByPlaceholderText('搜索路径、ID、对象或报错…'), 'nonexistent');
    expect(screen.getByText('没有匹配的审计日志')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '清空筛选' }));
    expect(screen.getByText('/api/settings/set')).toBeInTheDocument();
  });

  it('includes settings-only changes and legacy file snapshots in 可撤销, excluding token rotations and empty entries', async () => {
    const user = userEvent.setup();
    const onInspect = vi.fn();
    const security = {
      id: 'policy',
      version: 2,
      ts: Date.UTC(2025, 0, 1),
      method: 'POST',
      path: '/api/security',
      status: 200,
      files: [],
      settingsChanges: [{ key: 'security.interceptNotify', priorRevision: null, revision: 1 }],
    };
    render(
      <AuditLogTab
        entries={[
          security,
          { ...security, id: 'rotate', path: '/api/console/token' },
          { ...security, id: 'empty', path: '/api/whitelist', settingsChanges: [] },
          {
            id: 'legacy',
            ts: security.ts,
            method: 'POST',
            path: '/api/socialV2/config',
            status: 200,
            files: [{ file: 'config/config.json', backup: 'config.bak', beforeSha: 'a', afterSha: 'b' }],
          },
        ]}
        error={null}
        limit={50}
        loading={false}
        inspector={null}
        onInspect={onInspect}
        onRetry={vi.fn()}
        onLoadMore={vi.fn()}
      />,
    );

    await user.click(screen.getByRole('button', { name: '可撤销' }));
    expect(screen.getByText('/api/security')).toBeInTheDocument();
    expect(screen.getByText('/api/socialV2/config')).toBeInTheDocument();
    expect(screen.queryByText('/api/console/token')).not.toBeInTheDocument();
    expect(screen.queryByText('/api/whitelist')).not.toBeInTheDocument();
    const actions = screen.getAllByRole('button', { name: '检视 / 撤销' });
    expect(actions).toHaveLength(2);
    await user.click(actions[0]);
    expect(onInspect).toHaveBeenCalledWith('policy');
  });

  it('supports keyboard Enter/Space row activation with tabIndex={0} on audit and restore rows', () => {
    const onInspect = vi.fn();
    render(
      <AuditLogTab
        entries={[
          {
            id: 'audit-1',
            ts: Date.UTC(2025, 0, 1),
            method: 'POST',
            path: '/api/settings/set',
            status: 200,
            ok: true,
            files: [],
          },
          {
            at: Date.UTC(2025, 0, 2),
            archive: 'snap-1.zip',
            action: 'backup.restore',
            scope: 'memory',
            by: 'admin',
            result: 'succeeded',
            rollbackStatus: 'none',
            preRestoreArchive: null,
            detail: 'ok',
          },
        ]}
        error={null}
        limit={50}
        loading={false}
        inspector={null}
        onInspect={onInspect}
        onRetry={vi.fn()}
        onLoadMore={vi.fn()}
      />,
    );

    const stdRow = screen.getByText('/api/settings/set').closest('tr');
    const restoreRow = screen.getByText('snap-1.zip').closest('tr');
    expect(stdRow).toHaveAttribute('tabindex', '0');
    expect(restoreRow).toHaveAttribute('tabindex', '0');

    fireEvent.keyDown(stdRow!, { key: 'Enter' });
    fireEvent.keyDown(restoreRow!, { key: ' ' });
    expect(onInspect).toHaveBeenCalledTimes(2);
  });
});
