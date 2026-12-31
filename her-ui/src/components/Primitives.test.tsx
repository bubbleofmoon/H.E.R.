import React, { useState } from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider, useConsole } from '../stores/consoleStore';
import {
  Badge,
  Button,
  Card,
  CardHeader,
  ConfirmModal,
  PageHeader,
  QqLoginBar,
  ReconnectBanner,
  SettingField,
  StickySaveBar,
  Switch,
  Tabs,
  ToastHost,
} from './Primitives';
import { EmptyState, KeyValueRow, SearchInput, SegmentedControl, SkeletonLines } from './ConsoleWidgets';
import type { SettingItemView } from '../api/client';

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

  it('keeps focus on the destination selected by a confirmed action', async () => {
    const user = userEvent.setup();
    const destination = React.createRef<HTMLButtonElement>();
    await act(async () => {
      render(
        <ConsoleProvider>
          <button ref={destination} type="button">新设置</button>
          <ConfirmProbe onConfirm={() => destination.current?.focus()} />
        </ConsoleProvider>,
      );
    });
    await user.click(screen.getByRole('button', { name: 'trigger-confirm' }));
    await user.click(screen.getByRole('button', { name: '确认执行' }));
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(destination.current).toHaveFocus();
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
  const { pushToast, setDirtyEntry, setInspector } = useConsole();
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
      <button type="button" onClick={() => setInspector({ kind: 'conversation', id: 'fixture' })}>
        open-inspector
      </button>
      <button type="button" onClick={() => setInspector(null)}>
        close-inspector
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

  it('keeps a success notification clear of the inspector footer until the drawer closes', async () => {
    await act(async () => {
      render(
        <ConsoleProvider>
          <ToastProbe />
        </ConsoleProvider>,
      );
    });

    await act(async () => {
      screen.getByRole('button', { name: 'open-inspector' }).click();
      screen.getByRole('button', { name: 'push-success' }).click();
    });
    const host = screen.getByText('保存成功').closest('[aria-live="polite"]');
    expect(host?.className).toContain('bottom-16');

    await act(async () => {
      screen.getByRole('button', { name: 'close-inspector' }).click();
    });
    expect(host?.className).toContain('bottom-4');
  });

  it('gives danger toasts role="alert" and non-danger toasts role="status" with semantic icon, message, and dismiss IconButton', async () => {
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
    expect(infoToast).toHaveTextContent('普通消息');
    expect(infoToast.querySelector('svg')).not.toBeNull();
    expect(infoToast.className).not.toContain('var(--');

    const dangerToast = screen.getByRole('alert');
    expect(dangerToast).toHaveTextContent('发生错误');
    expect(dangerToast.querySelector('svg')).not.toBeNull();
    expect(dangerToast.className).toContain('bg-danger-soft');
    expect(dangerToast.className).toContain('border-danger-border');
    expect(dangerToast.className).not.toContain('var(--');

    const dismissButtons = screen.getAllByRole('button', { name: '关闭通知' });
    expect(dismissButtons).toHaveLength(2);
    for (const btn of dismissButtons) {
      expect(btn).toHaveAttribute('title', '关闭通知');
    }

    const host = dangerToast.closest('[aria-live="polite"]');
    expect(host?.className).toContain('z-toast');
    expect(host?.className).not.toMatch(/\bz-\d+/);
  });

  it('keeps same-tick notifications independent when one is dismissed', async () => {
    await act(async () => {
      render(<ConsoleProvider><ToastProbe /></ConsoleProvider>);
    });
    vi.spyOn(Math, 'random').mockReturnValue(0.25);
    act(() => {
      screen.getByRole('button', { name: 'push-info' }).click();
      screen.getByRole('button', { name: 'push-warn' }).click();
    });
    expect(screen.getAllByRole('button', { name: '关闭通知' })).toHaveLength(2);
    fireEvent.click(screen.getAllByRole('button', { name: '关闭通知' })[0]);
    expect(screen.queryByText('普通消息')).toBeNull();
    expect(screen.getByText('注意警告')).toBeInTheDocument();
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

function makeSettingItem(
  overrides: Partial<SettingItemView> & { kind: SettingItemView['kind'] },
): SettingItemView {
  return {
    key: 'test.key',
    label: '测试配置项',
    hint: '配置提示说明',
    group: 'test',
    applies: 'live',
    ...overrides,
  };
}

function StatefulSettingField({ setting }: { setting: SettingItemView }) {
  const [draft, setDraft] = useState<unknown>(undefined);
  return (
    <SettingField
      setting={setting}
      draftValue={draft}
      onDraftChange={setDraft}
      onReset={() => setDraft(undefined)}
    />
  );
}

describe('SettingField label association, inline validation, and default previews', () => {
  it('associates visible <label htmlFor> with every editable control kind so getByLabelText and label-click focus work', async () => {
    const user = userEvent.setup();
    const cases: SettingItemView[] = [
      makeSettingItem({ key: 'k.switch', label: '开关项', kind: { type: 'switch' }, value: false }),
      makeSettingItem({ key: 'k.text', label: '文本项', kind: { type: 'text', maxChars: 100 }, value: 'hi' }),
      makeSettingItem({
        key: 'k.strSingle',
        label: '单行字符串项',
        kind: { type: 'string', singleLine: true, maxChars: 200 },
        value: 'gpt-sovits/ref.wav',
      }),
      makeSettingItem({
        key: 'k.strMulti',
        label: '多行字符串项',
        kind: { type: 'string', singleLine: false, maxChars: 200 },
        value: 'line1\nline2',
      }),
      makeSettingItem({ key: 'k.routes', label: '路由链项', kind: { type: 'route list' }, value: [] }),
      makeSettingItem({ key: 'k.pw', label: '密钥项', kind: { type: 'password' } }),
      makeSettingItem({ key: 'k.ep', label: '端点项', kind: { type: 'model endpoint' }, value: null }),
      makeSettingItem({ key: 'k.loopback', label: '回环来源项', kind: { type: 'loopback origin', maxChars: 2048 }, value: null }),
      makeSettingItem({ key: 'k.int', label: '整数项', kind: { type: 'integer', min: 1, max: 64 }, value: 8 }),
      makeSettingItem({
        key: 'k.choice',
        label: '选项项',
        kind: { type: 'choice', options: ['a', 'b'] },
        value: 'a',
      }),
      makeSettingItem({ key: 'k.time', label: '时间项', kind: { type: 'daily time' }, value: '03:00' }),
      makeSettingItem({ key: 'k.ids', label: '群号列表项', kind: { type: 'id list' }, value: [1001] }),
    ];

    render(
      <div>
        {cases.map((s) => (
          <StatefulSettingField key={s.key} setting={s} />
        ))}
      </div>,
    );

    for (const s of cases) {
      const control = screen.getByLabelText(s.label);
      expect(control).toBeInTheDocument();
      const labelEl = screen.getByText(s.label, { selector: 'label' });
      expect(labelEl).toHaveAttribute('for', control.getAttribute('id'));
      await user.click(labelEl);
      expect(control).toHaveFocus();
    }
  });

  it('shows inline validation alert with aria-invalid="true" immediately on invalid edits across kinds and preserves raw numeric input', () => {
    const intSetting = makeSettingItem({
      key: 'socialV2.sticker.promptMaxStickers',
      label: '提示词表情包上限',
      kind: { type: 'integer', min: 1, max: 30 },
      value: 8,
      default: 8,
    });
    const { rerender } = render(<StatefulSettingField setting={intSetting} />);

    const numInput = screen.getByLabelText('提示词表情包上限') as HTMLInputElement;
    expect(numInput).not.toHaveAttribute('aria-invalid');
    expect(screen.queryByRole('alert')).toBeNull();

    // Out of bounds
    fireEvent.change(numInput, { target: { value: '999' } });
    expect(numInput).toHaveAttribute('aria-invalid', 'true');
    const alert1 = screen.getByRole('alert');
    expect(numInput.getAttribute('aria-describedby')).toBe(alert1.getAttribute('id'));
    expect(numInput.value).toBe('999');

    // Empty when current server value is non-null (8)
    fireEvent.change(numInput, { target: { value: '' } });
    expect(numInput).toHaveAttribute('aria-invalid', 'true');
    expect(screen.getByRole('alert')).toBeInTheDocument();

    // Valid edit clears error
    fireEvent.change(numInput, { target: { value: '16' } });
    expect(numInput).not.toHaveAttribute('aria-invalid');
    expect(screen.queryByRole('alert')).toBeNull();

    // Nullable integer untouched/empty shows no false error
    const nullableInt = makeSettingItem({
      key: 'wake.turnHardCapMs',
      label: '硬上限',
      kind: { type: 'integer', min: 1, max: 7_200_000 },
      value: null,
      default: null,
    });
    rerender(<StatefulSettingField setting={nullableInt} />);
    const nullableInput = screen.getByLabelText('硬上限');
    expect(nullableInput).not.toHaveAttribute('aria-invalid');
    expect(screen.queryByRole('alert')).toBeNull();

    // Route list [REDACTED] check
    const routeSetting = makeSettingItem({
      key: 'harness.routes',
      label: '模型路由链',
      kind: { type: 'route list' },
      redacted: true,
      value: [{ id: 'a', model: '[REDACTED]' }],
      default: null,
    });
    rerender(<StatefulSettingField setting={routeSetting} />);
    const routeBox = screen.getByLabelText('模型路由链');
    fireEvent.change(routeBox, {
      target: { value: '[{"id":"a","model":"[REDACTED]"}]' },
    });
    expect(routeBox).toHaveAttribute('aria-invalid', 'true');
    expect(screen.getByRole('alert').textContent).toContain('[REDACTED]');

    // Model endpoint check
    const epSetting = makeSettingItem({
      key: 'harness.apiBaseUrl',
      label: '模型接口地址',
      kind: { type: 'model endpoint', maxChars: 2048 },
      value: null,
      default: null,
    });
    rerender(<StatefulSettingField setting={epSetting} />);
    const epInput = screen.getByLabelText('模型接口地址');
    fireEvent.change(epInput, { target: { value: 'http://example.com/v1' } });
    expect(epInput).toHaveAttribute('aria-invalid', 'true');
    expect(screen.getByRole('alert')).toBeInTheDocument();

    // Loopback origin check (shared across STT and TTS endpoints)
    const loopbackSetting = makeSettingItem({
      key: 'socialV2.voice.tts.endpoint',
      label: '本地语音合成服务地址',
      kind: { type: 'loopback origin', maxChars: 2048 },
      value: null,
      default: null,
    });
    rerender(<StatefulSettingField setting={loopbackSetting} />);
    const loopbackInput = screen.getByLabelText('本地语音合成服务地址') as HTMLInputElement;
    expect(loopbackInput.placeholder).toBe('http://127.0.0.1:9000');
    fireEvent.change(loopbackInput, { target: { value: 'http://localhost:9000' } });
    expect(loopbackInput).toHaveAttribute('aria-invalid', 'true');
    const loopbackAlert = screen.getByRole('alert');
    expect(loopbackAlert.textContent).toContain('本地服务地址');
    expect(loopbackAlert.textContent).not.toContain('转写');
    fireEvent.change(loopbackInput, { target: { value: 'http://127.0.0.1:9000' } });
    expect(loopbackInput).not.toHaveAttribute('aria-invalid');
    expect(screen.queryByRole('alert')).toBeNull();

    // Conversation list check
    const convSetting = makeSettingItem({
      key: 'rollout.rustGroups',
      label: '实时服务会话',
      kind: { type: 'conversation list' },
      value: [],
      default: [],
    });
    rerender(<StatefulSettingField setting={convSetting} />);
    const convInput = screen.getByLabelText('实时服务会话');
    fireEvent.change(convInput, { target: { value: 'invalid_key' } });
    expect(convInput).toHaveAttribute('aria-invalid', 'true');
    expect(screen.getByRole('alert')).toBeInTheDocument();
  });

  it('renders non-secret default-value preview near 恢复默认 and hides previews for secret/redacted settings', () => {
    const { rerender } = render(
      <SettingField
        setting={makeSettingItem({
          key: 'socialV2.sticker.promptMaxStickers',
          label: '提示词表情包上限',
          kind: { type: 'integer', min: 1, max: 30 },
          value: 16,
          default: 8,
        })}
        onReset={() => {}}
      />,
    );
    expect(screen.getByText('默认：8')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '恢复默认' })).toBeInTheDocument();

    rerender(
      <SettingField
        setting={makeSettingItem({
          key: 'harness.apiKey',
          label: 'API 密钥',
          kind: { type: 'password' },
          isSet: true,
          default: 'never-show-this',
        })}
        onReset={() => {}}
      />,
    );
    expect(screen.queryByText(/默认：/)).toBeNull();
    expect(screen.queryByText(/never-show-this/)).toBeNull();

    rerender(
      <SettingField
        setting={makeSettingItem({
          key: 'harness.routes',
          label: '模型路由链',
          kind: { type: 'route list' },
          redacted: true,
          default: [{ id: 'a', model: 'secret-model' }],
        })}
        onReset={() => {}}
      />,
    );
    expect(screen.queryByText(/默认：/)).toBeNull();
    expect(screen.queryByText(/secret-model/)).toBeNull();
  });

  it('renders min-w-0 on root container, break-all on setting.key, input for singleLine string, and textarea for multi-line string', () => {
    const { container, rerender } = render(
      <StatefulSettingField
        setting={makeSettingItem({
          key: 'socialV2.voice.tts.refAudioPath',
          label: '合成参考音频路径',
          kind: { type: 'string', singleLine: true, maxChars: 260 },
          value: 'gpt-sovits/ref.wav',
        })}
      />,
    );

    const root = container.firstElementChild;
    expect(root?.className).toContain('min-w-0');
    const keyEl = screen.getByText('socialV2.voice.tts.refAudioPath');
    expect(keyEl.className).toContain('break-all');
    expect(keyEl.className).toContain('font-mono');

    const singleControl = screen.getByLabelText('合成参考音频路径');
    expect(singleControl.tagName).toBe('INPUT');

    rerender(
      <StatefulSettingField
        setting={makeSettingItem({
          key: 'socialV2.voice.tts.promptText',
          label: '参考音频提示文本',
          kind: { type: 'string', singleLine: false, maxChars: 500 },
          value: '第一行\n第二行',
        })}
      />,
    );

    const multiControl = screen.getByLabelText('参考音频提示文本');
    expect(multiControl.tagName).toBe('TEXTAREA');
  });
});

describe('Semantic design tokens and overlay contracts in Primitives & ConsoleWidgets', () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('renders StickySaveBar with z-sticky, bg-overlay, shadow-floating, and div.fixed.bottom-0 hook', async () => {
    window.history.replaceState(null, '', '/');
    mockConsoleFetch();
    await act(async () => {
      render(
        <ConsoleProvider>
          <StickyBarProbe />
        </ConsoleProvider>,
      );
    });
    await act(async () => {
      screen.getByRole('button', { name: 'set-dirty' }).click();
    });
    const saveBar = screen.getByText('待保存更改').closest('div.fixed.bottom-0');
    expect(saveBar).not.toBeNull();
    expect(saveBar?.className).toContain('z-sticky');
    expect(saveBar?.className).toContain('bg-overlay');
    expect(saveBar?.className).toContain('shadow-floating');
    expect(saveBar?.className).not.toMatch(/\bz-\d+/);
    expect(saveBar?.className).not.toContain('var(--');
  });

  it('renders ConfirmModal with z-modal, bg-scrim backdrop, bg-overlay panel, and Callout inline alert', async () => {
    const user = userEvent.setup();
    window.history.replaceState(null, '', '/');
    mockConsoleFetch();
    await act(async () => {
      render(
        <ConsoleProvider>
          <ConfirmProbe
            onConfirm={async () => {
              throw new Error('执行失败');
            }}
          />
        </ConsoleProvider>,
      );
    });

    await user.click(screen.getByRole('button', { name: 'trigger-confirm' }));
    const dialog = screen.getByRole('dialog');
    expect(dialog.className).toContain('z-modal');
    expect(dialog.className).not.toMatch(/\bz-\d+/);
    const backdrop = screen.getByRole('button', { name: '关闭确认对话框' });
    expect(backdrop.className).toContain('bg-scrim');
    expect(backdrop.className).not.toContain('bg-black/');

    await user.click(screen.getByRole('button', { name: '确认执行' }));
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('执行失败');
    expect(alert.className).toContain('bg-danger-soft');
    expect(alert.className).toContain('border-danger-border');
  });

  it('renders Badge, Button, Switch, Card, CardHeader, PageHeader, and ConsoleWidgets without var(-- or focus:outline-none', () => {
    const { container } = render(
      <div>
        <PageHeader title="测试页" description="描述文本" badge={<Badge tone="accent">新</Badge>} />
        <Card>
          <CardHeader title="卡片标题" subtitle="副标题" />
          <div className="space-y-2 p-3">
            <Button variant="primary" size="sm">主按钮</Button>
            <Button variant="danger" size="md">危险按钮</Button>
            <Switch checked={true} onChange={() => {}} label="开关" />
            <SearchInput value="" onChange={() => {}} placeholder="检索…" />
            <SegmentedControl
              value="a"
              onChange={() => {}}
              options={[
                { value: 'a', label: '选项A' },
                { value: 'b', label: '选项B' },
              ]}
            />
            <KeyValueRow label="键" value="值" />
            <SkeletonLines lines={2} />
            <EmptyState title="空状态" description="暂无内容" />
          </div>
        </Card>
      </div>,
    );

    const html = container.innerHTML;
    expect(html).not.toContain('var(--');
    expect(html).not.toContain('focus:outline-none');
    expect(html).not.toContain('accent-bg');
    expect(html).not.toContain('text-[10px]');

    const search = screen.getByPlaceholderText('检索…');
    expect(search.className).toContain('pl-8');
  });

  it('renders SettingField inputs without focus:outline-none and ReconnectBanner/QqLoginBar with warn tokens', async () => {
    window.history.replaceState(null, '', '/');
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url.startsWith('/api/auth/status')) {
          return new Response(
            JSON.stringify({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        if (url.startsWith('/api/qq/login')) {
          return new Response(JSON.stringify({ ok: true, state: 'needs-login', processes: [] }), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          });
        }
        throw new TypeError('offline');
      }),
    );

    const { container } = render(
      <div>
        <SettingField
          setting={makeSettingItem({ key: 'k.txt', label: '文本字段', kind: { type: 'text' }, value: 'abc' })}
          draftValue="def"
          onDraftChange={() => {}}
        />
        <SettingField
          setting={makeSettingItem({
            key: 'k.sel',
            label: '选择字段',
            kind: { type: 'choice', options: ['x', 'y'] },
            value: 'x',
          })}
          onDraftChange={() => {}}
        />
      </div>,
    );

    expect(container.innerHTML).not.toContain('focus:outline-none');
    expect(container.innerHTML).not.toContain('var(--');

    render(
      <ConsoleProvider>
        <ReconnectBanner />
        <QqLoginBar />
      </ConsoleProvider>,
    );

    const qqBtn = await screen.findByRole('button', { name: '打开 QQ 登录窗口' });
    const qqBar = qqBtn.closest('div');
    expect(qqBar?.className).toContain('bg-warn-soft');
    expect(qqBar?.className).toContain('border-warn-border');
    expect(qqBar?.className).not.toContain('border-amber-');
  });

  it('supports reordering/adding in ordered list and masked editing in password list without inline styles', async () => {
    const user = userEvent.setup();
    const OrderedHarness: React.FC = () => {
      const [draft, setDraft] = useState<unknown>(undefined);
      return (
        <SettingField
          setting={makeSettingItem({
            key: 'webSearch.providerOrder',
            label: '检索通道顺序',
            kind: { type: 'ordered list', options: ['deepseek', 'tavily', 'bing'], minItems: 1, maxItems: 3 },
            value: ['deepseek', 'bing'],
            default: ['deepseek', 'bing'],
          })}
          draftValue={draft}
          onDraftChange={setDraft}
        />
      );
    };

    const { container } = render(
      <div>
        <OrderedHarness />
        <SettingField
          setting={makeSettingItem({
            key: 'webSearch.apiKeys.deepseek',
            label: 'DeepSeek 密钥池',
            kind: { type: 'password list', minItems: 1, maxItems: 32, minBytes: 8, maxBytes: 4096 },
            isSet: false,
          })}
          draftValue={undefined}
          onDraftChange={() => {}}
        />
        <SettingField
          setting={makeSettingItem({
            key: 'webSearch.apiKeys.tavily',
            label: 'Tavily 密钥池',
            kind: { type: 'password list', minItems: 1, maxItems: 32, minBytes: 8, maxBytes: 4096 },
            isSet: true,
            keyCount: 2,
          })}
          draftValue={['']}
          onDraftChange={() => {}}
        />
      </div>,
    );

    await user.click(screen.getByRole('button', { name: 'tavily' }));
    await user.click(screen.getByRole('button', { name: '上移 tavily' }));
    const items = screen.getAllByRole('listitem');
    expect(items[1].textContent).toContain('tavily');

    expect(screen.getByRole('button', { name: '替换密钥池' })).toBeInTheDocument();
    expect(screen.getByText('已设置（2 个密钥）')).toBeInTheDocument();
    const keyInput = screen.getByLabelText('Tavily 密钥池 第 1 个密钥') as HTMLInputElement;
    expect(keyInput.type).toBe('password');
    expect(container.innerHTML).not.toContain('style=');
  });
});
