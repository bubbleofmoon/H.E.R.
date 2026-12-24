import React from 'react';
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { UpcomingScheduleTab } from './UpcomingScheduleTab';
import { markSessionChanged } from '../../api/client';

const runScheduleActionMock = vi.fn().mockResolvedValue({ ok: true });
const openConfirmMock = vi.fn();
const pushToastMock = vi.fn();
const refreshAfterDecision = vi.fn().mockResolvedValue(undefined);
const runScheduleDecision = vi.fn(async (_id: string, submit: () => Promise<unknown>) => {
  await submit();
  return true;
});

vi.mock('../../stores/consoleStore', () => ({
  usePageEditor: vi.fn(),
  useConsole: () => ({
    refreshAfterDecision,
    runScheduleDecision,
    openConfirm: openConfirmMock,
    pushToast: pushToastMock,
  }),
}));

vi.mock('../../api/system', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../api/system')>();
  return {
    ...actual,
    runScheduleAction: (...args: unknown[]) => runScheduleActionMock(...args),
  };
});

describe('UpcomingScheduleTab HER attribution and group approvals', () => {
  it.each(['approve', 'deny'])('refreshes the verified queue after %s of a group reminder', async (action) => {
    vi.clearAllMocks();
    const user = userEvent.setup();
    const setBusy = vi.fn();
    const setCreateOpen = vi.fn();
    const onRefreshUpcoming = vi.fn().mockResolvedValue(undefined);

    render(
      <UpcomingScheduleTab
        loading={false}
        busy={false}
        setBusy={setBusy}
        entries={[
          {
            id: 'item:rem-1',
            kind: 'reminder',
            creator: 'her',
            conversation: 'group:420042',
            nextRunAt: Date.UTC(2026, 5, 1, 9, 0),
            repeat: '一次',
            action: '记得交周报',
            status: 'active',
            createdAt: Date.UTC(2026, 5, 1, 8, 0),
            lastResult: null,
            actions: ['pause', 'edit', 'cancel', 'run'],
            targetUserId: '1001',
            targetName: '小明',
          },
          {
            id: 'approval:remapp-1',
            kind: 'reminderApproval',
            creator: 'her',
            conversation: 'group:420042',
            nextRunAt: Date.UTC(2026, 5, 1, 10, 0),
            repeat: '一次',
            action: '群内待审批提醒',
            status: 'pending',
            createdAt: Date.UTC(2026, 5, 1, 8, 5),
            lastResult: null,
            actions: ['approve', 'deny'],
          },
        ]}
        history={[]}
        timeZone={{ name: 'UTC', offsetSeconds: 0, label: 'UTC' }}
        conversations={[]}
        scheduleSettings={[]}
        dirtyDrafts={{}}
        onDraftChange={vi.fn()}
        onResetSetting={vi.fn()}
        createOpen={false}
        setCreateOpen={setCreateOpen}
        createGenRef={{ current: 0 }}
        mountedRef={{ current: true }}
        onRefreshUpcoming={onRefreshUpcoming}
      />,
    );

    expect(screen.getAllByText('HER').length).toBe(2);
    expect(screen.getByText(/小明/)).toBeInTheDocument();
    expect(screen.getByText(/1001/)).toBeInTheDocument();
    expect(screen.getAllByText('群聊提醒待批').length).toBeGreaterThanOrEqual(2);

    await user.click(screen.getByRole('button', { name: action === 'approve' ? '批准' : '拒绝' }));
    if (action === 'deny') await openConfirmMock.mock.calls[0][0].onConfirm();
    expect(runScheduleActionMock).toHaveBeenCalledWith('approval:remapp-1', action, {});
    expect(refreshAfterDecision).toHaveBeenCalledTimes(1);
    expect(runScheduleDecision).toHaveBeenCalledWith('approval:remapp-1', expect.any(Function));
    expect(onRefreshUpcoming).not.toHaveBeenCalled();
  });

  it('drops a late action failure after the browser session changes', async () => {
    vi.clearAllMocks();
    let rejectAction!: (reason?: unknown) => void;
    runScheduleActionMock.mockReturnValueOnce(new Promise((_, reject) => { rejectAction = reject; }));
    const user = userEvent.setup();
    const setBusy = vi.fn();
    const onRefreshUpcoming = vi.fn().mockResolvedValue(undefined);

    render(
      <UpcomingScheduleTab
        loading={false}
        busy={false}
        setBusy={setBusy}
        entries={[{
          id: 'item:late-failure', kind: 'reminder', creator: 'her', conversation: 'group:420042',
          nextRunAt: Date.UTC(2026, 5, 1, 9, 0), repeat: '一次', action: '旧会话动作',
          status: 'active', createdAt: Date.UTC(2026, 5, 1, 8, 0), lastResult: null,
          actions: ['pause'], targetUserId: '1001', targetName: '小明',
        }]}
        history={[]}
        timeZone={{ name: 'UTC', offsetSeconds: 0, label: 'UTC' }}
        conversations={[]}
        scheduleSettings={[]}
        dirtyDrafts={{}}
        onDraftChange={vi.fn()}
        onResetSetting={vi.fn()}
        createOpen={false}
        setCreateOpen={vi.fn()}
        createGenRef={{ current: 0 }}
        mountedRef={{ current: true }}
        onRefreshUpcoming={onRefreshUpcoming}
      />,
    );

    await user.click(screen.getByRole('button', { name: '暂停' }));
    expect(runScheduleActionMock).toHaveBeenCalledWith('item:late-failure', 'pause', {});
    await act(async () => {
      markSessionChanged();
      rejectAction(new Error('late failure'));
      await Promise.resolve();
    });
    await waitFor(() => expect(setBusy).toHaveBeenLastCalledWith(false));
    expect(pushToastMock).not.toHaveBeenCalled();
    expect(onRefreshUpcoming).not.toHaveBeenCalled();
  });
});
