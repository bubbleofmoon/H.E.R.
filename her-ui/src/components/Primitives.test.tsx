import React, { useState } from 'react';
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it } from 'vitest';
import { Tabs } from './Primitives';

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
