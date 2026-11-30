import React from 'react';
import { render, screen } from '@testing-library/react';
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
});
