import React, { useState } from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider, useConsole } from '../stores/consoleStore';
import { ConfirmModal, StickySaveBar, Tabs, ToastHost } from './Primitives';

function mockConsoleFetch() {
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>(async (input) => {
      const url = typeof input === 'string' ? input : input.toString();
      const payload =
        url === '/api/auth/status'
          ? { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' }
          : { ok: true };
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    }),
  );
}

const StickyBarProbe: React.FC<{ hasValidationErrors?: boolean }> = ({
  hasValidationErrors = false,
}) => {
  const { setDirtyEntry } = useConsole();
  return (
    <div>
      <button
        type="button"
        onClick={() =>
          setDirtyEntry({
            count: 1,
            label: '待保存更改',
            hasValidationErrors,
            onSave: () => {},
            onDiscard: () => {},
          })
        }
      >
        set-dirty
      </button>
      <StickySaveBar />
    </div>
  );
};

describe('StickySaveBar', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/');
    mockConsoleFetch();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('disables the Save button when dirtyEntry.hasValidationErrors is true', async () => {
    await act(async () => {
      render(
        <ConsoleProvider>
          <StickyBarProbe hasValidationErrors={true} />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'set-dirty' }).click();
    });

    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
    expect(screen.getByRole('button', { name: '放弃' })).toBeEnabled();
  });
});

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const ConfirmProbe: React.FC<{ onConfirm: () => Promise<void> | void }> = ({ onConfirm }) => {
  const { openConfirm } = useConsole();
  return (
    <div>
      <button
        type="button"
        onClick={() =>
          openConfirm({
            title: '确认重置会话？',
            description: '此操作将清除当前上下文。',
            danger: true,
            onConfirm,
          })
        }
      >
        trigger-confirm
      </button>
      <ConfirmModal />
    </div>
  );
};

describe('ConfirmModal', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/');
    mockConsoleFetch();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('sets aria-labelledby/aria-describedby, focuses Cancel on open, traps Tab/Shift+Tab, and restores focus on close', async () => {
    const user = userEvent.setup();
    await act(async () => {
      render(
        <ConsoleProvider>
          <ConfirmProbe onConfirm={() => {}} />
        </ConsoleProvider>,
      );
    });

    const trigger = screen.getByRole('button', { name: 'trigger-confirm' });
    trigger.focus();
    await user.click(trigger);

    const dialog = screen.getByRole('dialog');
    expect(dialog).toHaveAttribute('aria-modal', 'true');
    const labelledBy = dialog.getAttribute('aria-labelledby');
    const describedBy = dialog.getAttribute('aria-describedby');
    expect(labelledBy).toBeTruthy();
    expect(describedBy).toBeTruthy();
    expect(document.getElementById(labelledBy!)?.textContent).toBe('确认重置会话？');
    expect(document.getElementById(describedBy!)?.textContent).toBe('此操作将清除当前上下文。');

    const cancelBtn = screen.getByRole('button', { name: '取消' });
    const confirmBtn = screen.getByRole('button', { name: '确认执行' });
    expect(document.activeElement).toBe(cancelBtn);

    await user.tab();
    expect(document.activeElement).toBe(confirmBtn);

    await user.tab();
    expect(document.activeElement).toBe(cancelBtn);

    await user.tab({ shift: true });
    expect(document.activeElement).toBe(confirmBtn);

    await user.click(cancelBtn);
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });

  it('shows 执行中… and blocks Cancel, backdrop click, and Escape while onConfirm is in flight', async () => {
    const user = userEvent.setup();
    const pending = deferred<void>();
    await act(async () => {
      render(
        <ConsoleProvider>
          <ConfirmProbe onConfirm={() => pending.promise} />
        </ConsoleProvider>,
      );
    });

    await user.click(screen.getByRole('button', { name: 'trigger-confirm' }));
    await user.click(screen.getByRole('button', { name: '确认执行' }));

    const busyConfirm = screen.getByRole('button', { name: '执行中…' });
    const cancelBtn = screen.getByRole('button', { name: '取消' });
    expect(busyConfirm).toBeDisabled();
    expect(cancelBtn).toBeDisabled();

    // Backdrop click and Escape must NOT close while busy.
    fireEvent.click(screen.getByRole('button', { name: '关闭确认对话框' }));
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.getByRole('dialog')).toBeInTheDocument();

    await act(async () => {
      pending.resolve();
    });
    await waitFor(() => {
      expect(screen.queryByRole('dialog')).toBeNull();
    });
  });

  it('keeps modal open, re-enables controls, and renders inline alert when onConfirm throws', async () => {
    const user = userEvent.setup();
    await act(async () => {
      render(
        <ConsoleProvider>
          <ConfirmProbe
            onConfirm={async () => {
              throw new Error('后端连接超时');
            }}
          />
        </ConsoleProvider>,
      );
    });

    await user.click(screen.getByRole('button', { name: 'trigger-confirm' }));
    await user.click(screen.getByRole('button', { name: '确认执行' }));

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('后端连接超时');
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '取消' })).toBeEnabled();
    expect(screen.getByRole('button', { name: '确认执行' })).toBeEnabled();

    // Backdrop click now dismisses once no longer busy.
    fireEvent.click(screen.getByRole('button', { name: '关闭确认对话框' }));
    expect(screen.queryByRole('dialog')).toBeNull();
  });
});

const ToastProbe: React.FC = () => {
  const { pushToast, setDirtyEntry } = useConsole();
  return (
    <div>
      <button type="button" onClick={() => pushToast('普通消息', 'info')}>
        push-info
      </button>
      <button type="button" onClick={() => pushToast('保存成功', 'success')}>
        push-success
      </button>
      <button type="button" onClick={() => pushToast('注意警告', 'warn')}>
        push-warn
      </button>
      <button type="button" onClick={() => pushToast('发生错误', 'danger')}>
        push-danger
      </button>
      <button
        type="button"
        onClick={() => pushToast('可撤销操作', 'info', { label: '撤销', run: () => {} })}
      >
        push-undo
      </button>
      <button
        type="button"
        onClick={() =>
          setDirtyEntry({ count: 1, label: '有修改', onSave: () => {}, onDiscard: () => {} })
        }
      >
        set-dirty
      </button>
      <button type="button" onClick={() => setDirtyEntry(null)}>
        clear-dirty
      </button>
      <ToastHost />
    </div>
  );
};

describe('ToastHost', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    window.history.replaceState(null, '', '/');
    mockConsoleFetch();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('lifts position to bottom-16 when dirtyEntry is active and returns to bottom-4 when clean', async () => {
    await act(async () => {
      render(
        <ConsoleProvider>
          <ToastProbe />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'push-info' }).click();
    });

    const host = screen.getByText('普通消息').closest('[aria-live="polite"]');
    expect(host?.className).toContain('bottom-4');
    expect(host?.className).not.toContain('bottom-16');

    await act(async () => {
      screen.getByRole('button', { name: 'set-dirty' }).click();
    });
    expect(host?.className).toContain('bottom-16');

    await act(async () => {
      screen.getByRole('button', { name: 'clear-dirty' }).click();
    });
    expect(host?.className).toContain('bottom-4');
  });

  it('gives danger toasts role="alert" with danger tokens and non-danger toasts role="status"', async () => {
    await act(async () => {
      render(
        <ConsoleProvider>
          <ToastProbe />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'push-info' }).click();
      screen.getByRole('button', { name: 'push-danger' }).click();
    });

    const infoToast = screen.getByRole('status');
    expect(infoToast.textContent).toContain('普通消息');

    const dangerToast = screen.getByRole('alert');
    expect(dangerToast.textContent).toContain('发生错误');
    expect(dangerToast.className).toContain('border-[var(--danger)]');
    expect(dangerToast.className).toContain('bg-[var(--danger-soft)]');
    const icon = dangerToast.querySelector('svg');
    expect(icon?.getAttribute('class')).toContain('text-[var(--danger)]');
  });

  it('auto-dismisses info/success at 4500ms and warn/danger/undo at 8000ms', async () => {
    await act(async () => {
      render(
        <ConsoleProvider>
          <ToastProbe />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'push-info' }).click();
      screen.getByRole('button', { name: 'push-warn' }).click();
      screen.getByRole('button', { name: 'push-danger' }).click();
      screen.getByRole('button', { name: 'push-undo' }).click();
    });

    await act(async () => {
      vi.advanceTimersByTime(4499);
    });
    expect(screen.getByText('普通消息')).toBeInTheDocument();
    expect(screen.getByText('注意警告')).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    expect(screen.queryByText('普通消息')).toBeNull();
    expect(screen.getByText('注意警告')).toBeInTheDocument();
    expect(screen.getByText('发生错误')).toBeInTheDocument();
    expect(screen.getByText('可撤销操作')).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(3499);
    });
    expect(screen.getByText('注意警告')).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    expect(screen.queryByText('注意警告')).toBeNull();
    expect(screen.queryByText('发生错误')).toBeNull();
    expect(screen.queryByText('可撤销操作')).toBeNull();
  });

  it('pauses countdown on pointer hover and keyboard focus and resumes remaining duration', async () => {
    await act(async () => {
      render(
        <ConsoleProvider>
          <ToastProbe />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'push-success' }).click();
    });

    const toast = screen.getByRole('status');
    // 2000ms elapsed -> 2500ms remaining
    await act(async () => {
      vi.advanceTimersByTime(2000);
    });
    expect(screen.getByText('保存成功')).toBeInTheDocument();

    // Hover pauses timer
    await act(async () => {
      fireEvent.mouseEnter(toast);
      vi.advanceTimersByTime(10000);
    });
    expect(screen.getByText('保存成功')).toBeInTheDocument();

    // Mouse leave resumes remaining 2500ms
    await act(async () => {
      fireEvent.mouseLeave(toast);
      vi.advanceTimersByTime(1000);
    });
    expect(screen.getByText('保存成功')).toBeInTheDocument();

    // Focus inside toast pauses remaining 1500ms
    const closeBtn = screen.getByRole('button', { name: '关闭通知' });
    await act(async () => {
      fireEvent.focus(closeBtn);
      vi.advanceTimersByTime(10000);
    });
    expect(screen.getByText('保存成功')).toBeInTheDocument();

    // Blur outside toast resumes remaining 1500ms
    await act(async () => {
      fireEvent.blur(closeBtn, { relatedTarget: null });
      vi.advanceTimersByTime(1499);
    });
    expect(screen.getByText('保存成功')).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    expect(screen.queryByText('保存成功')).toBeNull();
  });
});

function ControlledTabs({ initial = 'first' }: { initial?: string }) {
  const [active, setActive] = useState(initial);
  return (
    <Tabs
      tabs={[
        { id: 'first', label: '第一项' },
        { id: 'second', label: '第二项', count: 2 },
        { id: 'third', label: '第三项' },
      ]}
      active={active}
      onChange={setActive}
    />
  );
}

describe('Tabs WAI-ARIA keyboard navigation', () => {
  it('uses roving tabIndex and switches tabs with ArrowRight, ArrowLeft, Home, and End while moving focus', async () => {
    const user = userEvent.setup();
    render(<ControlledTabs />);

    const first = screen.getByRole('tab', { name: '第一项' });
    const second = screen.getByRole('tab', { name: /第二项/ });
    const third = screen.getByRole('tab', { name: '第三项' });

    expect(first).toHaveAttribute('aria-selected', 'true');
    expect(first).toHaveAttribute('tabindex', '0');
    expect(second).toHaveAttribute('aria-selected', 'false');
    expect(second).toHaveAttribute('tabindex', '-1');
    expect(third).toHaveAttribute('tabindex', '-1');

    first.focus();
    expect(first).toHaveFocus();

    await user.keyboard('{ArrowRight}');
    expect(second).toHaveAttribute('aria-selected', 'true');
    expect(second).toHaveAttribute('tabindex', '0');
    expect(first).toHaveAttribute('tabindex', '-1');
    expect(second).toHaveFocus();

    await user.keyboard('{End}');
    expect(third).toHaveAttribute('aria-selected', 'true');
    expect(third).toHaveFocus();

    await user.keyboard('{ArrowRight}');
    expect(first).toHaveAttribute('aria-selected', 'true');
    expect(first).toHaveFocus();

    await user.keyboard('{ArrowLeft}');
    expect(third).toHaveAttribute('aria-selected', 'true');
    expect(third).toHaveFocus();

    await user.keyboard('{Home}');
    expect(first).toHaveAttribute('aria-selected', 'true');
    expect(first).toHaveFocus();
  });
});
