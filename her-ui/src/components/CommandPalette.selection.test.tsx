import { fireEvent, render, screen } from '@testing-library/react';
import { beforeEach, expect, it, vi } from 'vitest';
import { CommandPalette } from './CommandPalette';

function setting(n: number) {
  return {
    key: `tools.fixture${n}`, group: 'tools', hint: 'collection', label: `Fixture ${n}`,
    kind: { type: 'switch' }, applies: 'live', value: false, default: false,
  };
}

const store = {
  paletteOpen: true, settingsAvailable: true, authLoading: false, settings: [setting(0)],
  conversations: [{ key: 'tools.fixture3', name: 'collection' }],
  setPaletteOpen: vi.fn(), jumpToSetting: vi.fn(), navigate: vi.fn(), setInspector: vi.fn(),
};

vi.mock('../stores/consoleStore', () => ({ useConsole: () => store }));

beforeEach(() => {
  vi.clearAllMocks();
  store.settings = Array.from({ length: 38 }, (_, i) => setting(i));
});

it('offers every setting and navigates in announced order, with an exact key first', () => {
  render(<CommandPalette />);
  const input = screen.getByRole('combobox');
  expect(screen.getAllByRole('option')).toHaveLength(14);
  fireEvent.change(input, { target: { value: 'collection' } });
  const rows = screen.getAllByRole('option');
  expect(rows.filter(row => row.dataset.settingKey)).toHaveLength(38);
  for (const option of rows) {
    expect(input).toHaveAttribute('aria-activedescendant', option.id);
    expect(option).toHaveAttribute('aria-selected', 'true');
    fireEvent.keyDown(input, { key: 'ArrowDown' });
  }
  expect(input).toHaveAttribute('aria-activedescendant', rows[0].id);
  fireEvent.keyDown(input, { key: 'ArrowUp' });
  fireEvent.keyDown(input, { key: 'Enter' });
  expect(store.jumpToSetting).toHaveBeenCalledWith('tools.fixture37', true);
  fireEvent.change(input, { target: { value: 'TOOLS.FIXTURE3' } });
  const first = screen.getAllByRole('option')[0];
  expect(first.dataset.settingKey).toBe('tools.fixture3');
  expect(input).toHaveAttribute('aria-activedescendant', first.id);
  fireEvent.keyDown(input, { key: 'Enter' });
  expect(store.jumpToSetting).toHaveBeenLastCalledWith('tools.fixture3', true);
  expect(store.setInspector).not.toHaveBeenCalled();
});

it.each([0, 1])('keeps result identity after reordering and disarms a missing row at index %s', (index) => {
  store.settings = [setting(1), setting(2), setting(3)];
  const { rerender } = render(<CommandPalette />);
  const input = screen.getByRole('combobox');
  fireEvent.change(input, { target: { value: '工具开关' } });
  if (index) fireEvent.keyDown(input, { key: 'ArrowDown' });
  const selected = screen.getAllByRole('option')[index];
  const active = selected.id;
  expect(input).toHaveAttribute('aria-activedescendant', active);
  store.settings = [setting(3), setting(1), setting(2)];
  rerender(<CommandPalette />);
  expect(input).toHaveAttribute('aria-activedescendant', active);
  store.settings = [setting(4), setting(5), setting(6)];
  rerender(<CommandPalette />);
  expect(input).not.toHaveAttribute('aria-activedescendant');
  fireEvent.keyDown(input, { key: 'Enter' });
  expect(store.jumpToSetting).not.toHaveBeenCalled();
  fireEvent.keyDown(input, { key: 'ArrowDown' });
  fireEvent.keyDown(input, { key: 'Enter' });
  expect(store.jumpToSetting).toHaveBeenCalledWith('tools.fixture4', true);
});
