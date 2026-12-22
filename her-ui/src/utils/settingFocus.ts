import type { SettingItemView } from '../api/client';

export function focusSettingEditor(root: HTMLElement, item: SettingItemView) {
  const protectedValue = item.redacted || item.managedBy === 'consoleAuth' ||
    item.kind.type === 'password' || item.kind.type === 'password list';
  const editor = !protectedValue && root.querySelector<HTMLElement>(
    'input:not(:disabled):not([type="password"]):not([type="hidden"]), ' +
    'textarea:not(:disabled), select:not(:disabled), [role="switch"]:not(:disabled), [role="list"][tabindex]',
  );
  (editor || root).focus({ preventScroll: true });
}
