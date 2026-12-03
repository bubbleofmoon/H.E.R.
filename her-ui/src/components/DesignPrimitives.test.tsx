import React, { createRef, useState } from 'react';
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import {
  Callout,
  CalloutTone,
  IconButton,
  Select,
  TextInput,
  Textarea,
} from './DesignPrimitives';

describe('Callout', () => {
  it('defaults to role="note" and renders title, body, default icon, and actions without inline styles', () => {
    const onRetry = vi.fn();
    const { container } = render(
      <Callout
        title="配置提醒"
        actions={
          <button type="button" onClick={onRetry}>
            重试
          </button>
        }
      >
        请检查当前设置。
      </Callout>,
    );

    const callout = screen.getByRole('note');
    expect(callout).toHaveTextContent('配置提醒');
    expect(callout).toHaveTextContent('请检查当前设置。');
    expect(callout.querySelector('svg')).not.toBeNull();
    expect(callout).not.toHaveAttribute('style');
    expect(container.querySelector('[style]')).toBeNull();
    expect(screen.getByRole('button', { name: '重试' })).toBeInTheDocument();
  });

  it('supports explicit status/alert roles, all 5 tones, custom or hidden icon, and compact layout', () => {
    const tones: CalloutTone[] = ['neutral', 'accent', 'success', 'warn', 'danger'];
    for (const tone of tones) {
      const { unmount } = render(
        <Callout tone={tone} role={tone === 'danger' ? 'alert' : 'status'} compact>
          {`tone-${tone}`}
        </Callout>,
      );
      const role = tone === 'danger' ? 'alert' : 'status';
      const el = screen.getByRole(role);
      expect(el).toHaveTextContent(`tone-${tone}`);
      expect(el).not.toHaveAttribute('style');
      unmount();
    }

    const { rerender } = render(
      <Callout icon={<span data-testid="custom-icon">!</span>}>自定义图标</Callout>,
    );
    expect(screen.getByTestId('custom-icon')).toBeInTheDocument();

    rerender(<Callout icon={false}>无图标</Callout>);
    expect(screen.getByRole('note').querySelector('svg')).toBeNull();
  });
});

describe('IconButton', () => {
  it('sets aria-label and default title from label, forwards ref, and fires clicks', async () => {
    const user = userEvent.setup();
    const onClick = vi.fn();
    const ref = createRef<HTMLButtonElement>();

    render(
      <IconButton
        ref={ref}
        label="刷新状态"
        size="sm"
        variant="secondary"
        onClick={onClick}
      >
        <span>R</span>
      </IconButton>,
    );

    const btn = screen.getByRole('button', { name: '刷新状态' });
    expect(btn).toHaveAttribute('title', '刷新状态');
    expect(btn).toHaveAttribute('type', 'button');
    expect(btn).not.toHaveAttribute('style');
    expect(ref.current).toBe(btn);

    await user.click(btn);
    expect(onClick).toHaveBeenCalledTimes(1);
  });

  it('respects explicit title, size="md", variant="ghost", and disabled state', async () => {
    const user = userEvent.setup();
    const onClick = vi.fn();

    render(
      <IconButton
        label="关闭面板"
        title="Esc 关闭"
        size="md"
        variant="ghost"
        disabled
        onClick={onClick}
      >
        <span>X</span>
      </IconButton>,
    );

    const btn = screen.getByRole('button', { name: '关闭面板' });
    expect(btn).toHaveAttribute('title', 'Esc 关闭');
    expect(btn).toBeDisabled();
    await user.click(btn);
    expect(onClick).not.toHaveBeenCalled();
  });
});

describe('TextInput', () => {
  it('supports controlled value, ref forwarding, mono, controlSize, and zero focus:outline-none or inline styles', async () => {
    const user = userEvent.setup();
    const ref = createRef<HTMLInputElement>();

    const Harness: React.FC = () => {
      const [val, setVal] = useState('');
      return (
        <div>
          <label htmlFor="endpoint-input">模型端点</label>
          <TextInput
            id="endpoint-input"
            ref={ref}
            controlSize="sm"
            mono
            placeholder="https://example.com"
            value={val}
            onChange={(e) => setVal(e.target.value)}
          />
        </div>
      );
    };

    render(<Harness />);
    const input = screen.getByLabelText('模型端点');
    expect(ref.current).toBe(input);
    expect(input).toHaveClass('h-7', 'text-compact');
    expect(input.className).not.toContain('text-body');
    expect(input.className).not.toContain('focus:outline-none');
    expect(input).not.toHaveAttribute('style');

    await user.type(input, 'abc');
    expect(input).toHaveValue('abc');
  });

  it('wires invalid state to aria-invalid, aria-describedby, and disabled', () => {
    render(
      <div>
        <label htmlFor="port-input">端口</label>
        <TextInput
          id="port-input"
          controlSize="md"
          invalid
          disabled
          aria-describedby="port-err"
        />
        <p id="port-err" role="alert">
          端口必须在有效范围内
        </p>
      </div>,
    );

    const input = screen.getByLabelText('端口');
    expect(input).toHaveClass('h-8', 'text-body');
    expect(input.className).not.toContain('text-compact');
    expect(input).toBeDisabled();
    expect(input).toHaveAttribute('aria-invalid', 'true');
    expect(input).toHaveAccessibleDescription('端口必须在有效范围内');
  });
});

describe('Select', () => {
  it('supports accessible labeling via aria-label or htmlFor, selection changes, ref, and invalid/disabled states', async () => {
    const user = userEvent.setup();
    const ref = createRef<HTMLSelectElement>();
    const onChange = vi.fn();

    const { rerender } = render(
      <div>
        <label htmlFor="mode-select">参与模式</label>
        <Select
          id="mode-select"
          ref={ref}
          controlSize="sm"
          defaultValue="chat"
          onChange={onChange}
        >
          <option value="chat">普通聊天</option>
          <option value="reserved2">二代仿真</option>
        </Select>
      </div>,
    );

    const select = screen.getByLabelText('参与模式');
    expect(ref.current).toBe(select);
    expect(select).toHaveClass('h-7', 'text-compact');
    expect(select.className).not.toContain('text-body');
    expect(select.className).not.toContain('focus:outline-none');
    expect(select).not.toHaveAttribute('style');

    await user.selectOptions(select, 'reserved2');
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(select).toHaveValue('reserved2');

    rerender(
      <Select aria-label="日志级别" controlSize="md" invalid disabled defaultValue="info">
        <option value="info">info</option>
        <option value="warn">warn</option>
      </Select>,
    );

    const selectByAria = screen.getByLabelText('日志级别');
    expect(selectByAria).toHaveClass('h-8', 'text-body');
    expect(selectByAria.className).not.toContain('text-compact');
    expect(selectByAria).toBeDisabled();
    expect(selectByAria).toHaveAttribute('aria-invalid', 'true');
  });
});

describe('Textarea', () => {
  it('supports rows, mono, invalid state, disabled, ref forwarding, and zero focus:outline-none or inline styles', async () => {
    const user = userEvent.setup();
    const ref = createRef<HTMLTextAreaElement>();

    const Harness: React.FC = () => {
      const [val, setVal] = useState('');
      return (
        <div>
          <label htmlFor="notes-area">人设核心</label>
          <Textarea
            id="notes-area"
            ref={ref}
            rows={4}
            mono
            invalid={val.length === 0}
            value={val}
            onChange={(e) => setVal(e.target.value)}
          />
        </div>
      );
    };

    const { rerender } = render(<Harness />);
    const area = screen.getByLabelText('人设核心');
    expect(ref.current).toBe(area);
    expect(area).toHaveAttribute('rows', '4');
    expect(area).toHaveAttribute('aria-invalid', 'true');
    expect(area.className).not.toContain('focus:outline-none');
    expect(area).not.toHaveAttribute('style');

    await user.type(area, 'hello');
    expect(area).toHaveValue('hello');
    expect(area).not.toHaveAttribute('aria-invalid', 'true');

    rerender(
      <Textarea aria-label="只读文本" disabled rows={3} defaultValue="locked" />,
    );
    const disabledArea = screen.getByLabelText('只读文本');
    expect(disabledArea).toBeDisabled();
  });
});
