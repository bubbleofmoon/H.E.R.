import React, { useCallback, useEffect, useId, useRef, useState } from 'react';
import { AlertTriangle, ArrowDown, ArrowUp, Check, Info, Plus, RotateCcw, Trash2, X } from 'lucide-react';
import { SettingItemView } from '../api/client';
import { ToastItem, useConsole } from '../stores/consoleStore';
import { isSettingDraftDirty } from '../utils/herHelpers';
import { hasSettingName } from '../utils/settingSearch';
import { formatSettingDefaultPreview, validateSettingDraft } from '../utils/settingValidation';

import {
  Callout,
  IconButton,
  Select,
  TextInput,
  Textarea,
} from './DesignPrimitives';

export type BadgeTone = 'neutral' | 'accent' | 'success' | 'warn' | 'danger';

const BADGE_CLASSES: Record<BadgeTone, string> = {
  neutral: 'bg-subtle text-fg-secondary border-hairline',
  accent: 'bg-accent-soft text-accent-fg border-accent-border',
  success: 'bg-success-soft text-success-fg border-success-border',
  warn: 'bg-warn-soft text-warn-fg border-warn-border',
  danger: 'bg-danger-soft text-danger-fg border-danger-border',
};

export const Badge: React.FC<{
  tone?: BadgeTone;
  children: React.ReactNode;
  className?: string;
}> = ({ tone = 'neutral', children, className = '' }) => (
  <span
    className={`inline-flex items-center gap-1 rounded-md border px-1.5 py-0.5 text-micro font-medium whitespace-nowrap ${BADGE_CLASSES[tone]} ${className}`}
  >
    {children}
  </span>
);

export const Button: React.FC<
  React.ButtonHTMLAttributes<HTMLButtonElement> & {
    variant?: 'primary' | 'secondary' | 'ghost' | 'danger';
    size?: 'sm' | 'md';
    ref?: React.Ref<HTMLButtonElement>;
  }
> = ({ variant = 'secondary', size = 'md', className = '', children, ref, ...rest }) => {
  const base =
    'inline-flex items-center justify-center gap-1.5 rounded-md font-medium transition-[color,background-color,border-color] disabled:opacity-45 disabled:pointer-events-none whitespace-nowrap';
  const sizing = size === 'sm' ? 'h-7 px-2.5 text-compact' : 'h-8 px-3 text-body';
  const variants = {
    primary: 'bg-accent-solid text-fg-on-accent border border-transparent shadow-control hover:bg-accent-solid-hover',
    secondary:
      'bg-surface text-fg border border-strong shadow-control hover:bg-hover',
    ghost:
      'bg-transparent text-fg-secondary border border-transparent hover:bg-hover hover:text-fg',
    danger: 'bg-danger-solid text-fg-on-danger border border-transparent hover:bg-danger-solid-hover',
  };
  return (
    <button
      ref={ref}
      type="button"
      className={`${base} ${sizing} ${variants[variant]} ${className}`}
      {...rest}
    >
      {children}
    </button>
  );
};

export const Switch: React.FC<{
  id?: string;
  checked: boolean;
  onChange: (next: boolean) => void;
  label?: string;
  disabled?: boolean;
}> = ({ id, checked, onChange, label, disabled }) => (
  <button
    id={id}
    type="button"
    role="switch"
    aria-checked={checked}
    aria-label={label}
    disabled={disabled}
    onClick={() => onChange(!checked)}
    className={`relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-[color,background-color,border-color] ${
      checked
        ? 'border-transparent bg-accent-solid'
        : 'border-strong bg-subtle'
    } ${disabled ? 'opacity-50' : ''}`}
  >
    <span
      className={`inline-block h-3.5 w-3.5 rounded-full shadow-control transition-transform ${
        checked ? 'translate-x-4.5 bg-fg-on-accent' : 'translate-x-0.5 bg-fg-muted'
      }`}
    />
  </button>
);

export const Card: React.FC<{
  children: React.ReactNode;
  className?: string;
  danger?: boolean;
}> = ({ children, className = '', danger = false }) => (
  <section
    className={`rounded-lg border ${
      danger
        ? 'border-danger-border bg-danger-soft'
        : 'border-hairline bg-surface'
    } ${className}`}
  >
    {children}
  </section>
);

export const CardHeader: React.FC<{
  title: React.ReactNode;
  subtitle?: React.ReactNode;
  actions?: React.ReactNode;
}> = ({ title, subtitle, actions }) => (
  <div className="flex flex-wrap items-start justify-between gap-3 border-b border-hairline px-4 py-3 last:border-b-0">
    <div className="min-w-0 flex-1 basis-52">
      <h2 className="text-section font-semibold text-fg">{title}</h2>
      {subtitle && <p className="mt-0.5 text-compact text-fg-muted">{subtitle}</p>}
    </div>
    {actions && <div className="flex max-w-full flex-wrap items-center gap-2">{actions}</div>}
  </div>
);

export const PageHeader: React.FC<{
  title: string;
  description?: string;
  actions?: React.ReactNode;
  badge?: React.ReactNode;
}> = ({ title, description, actions, badge }) => (
  <div className="mb-4 flex flex-wrap items-start justify-between gap-3">
    <div className="min-w-0">
      <div className="flex items-center gap-2">
        <h1 className="text-title font-semibold tracking-tight text-fg">
          {title}
        </h1>
        {badge}
      </div>
      {description && <p className="mt-0.5 text-compact text-fg-muted">{description}</p>}
    </div>
    {actions && <div className="flex flex-wrap items-center gap-2">{actions}</div>}
  </div>
);

export const Tabs: React.FC<{
  tabs: { id: string; label: string; count?: number | string }[];
  active: string;
  onChange: (id: string) => void;
  className?: string;
}> = ({ tabs, active, onChange, className = '' }) => {
  const tabRefs = useRef<Record<string, HTMLButtonElement | null>>({});

  const handleKeyDown = (e: React.KeyboardEvent<HTMLButtonElement>, index: number) => {
    if (tabs.length === 0) return;
    let nextIndex: number | null = null;
    if (e.key === 'ArrowRight') {
      nextIndex = (index + 1) % tabs.length;
    } else if (e.key === 'ArrowLeft') {
      nextIndex = (index - 1 + tabs.length) % tabs.length;
    } else if (e.key === 'Home') {
      nextIndex = 0;
    } else if (e.key === 'End') {
      nextIndex = tabs.length - 1;
    }
    if (nextIndex === null) return;
    e.preventDefault();
    const nextTab = tabs[nextIndex];
    if (!nextTab) return;
    onChange(nextTab.id);
    tabRefs.current[nextTab.id]?.focus();
  };

  return (
    <div
      className={`mb-4 flex items-center gap-1 overflow-x-auto border-b border-hairline ${className}`}
      role="tablist"
    >
      {tabs.map((tab, idx) => {
        const isActive = tab.id === active;
        return (
          <button
            key={tab.id}
            ref={(el) => {
              tabRefs.current[tab.id] = el;
            }}
            type="button"
            role="tab"
            tabIndex={isActive ? 0 : -1}
            aria-selected={isActive}
            onClick={() => onChange(tab.id)}
            onKeyDown={(e) => handleKeyDown(e, idx)}
            className={`relative -mb-px flex items-center gap-1.5 whitespace-nowrap border-b-2 px-3 py-2 text-body font-medium transition-[color,background-color,border-color] ${
              isActive
                ? 'border-accent-fg text-accent-fg'
                : 'border-transparent text-fg-secondary hover:text-fg'
            }`}
          >
            <span>{tab.label}</span>
            {tab.count !== undefined && (
              <span className="rounded-sm bg-subtle px-1.5 text-micro text-fg-muted">
                {tab.count}
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
};

function formatSettingDisplay(item: SettingItemView): string {
  if (item.kind.type === 'password') {
    if (item.isSet) return '已设置（设置库绑定）';
    if (item.source === 'file') return '已设置（配置文件兜底）';
    if (item.boundElsewhere) return '端点已变更，需重新输入';
    return '未设置';
  }
  if (item.kind.type === 'password list') {
    if (item.isSet) return `已设置（${item.keyCount ?? 1} 个密钥）`;
    if (item.boundElsewhere) return '端点已变更，需重新输入';
    return '未设置';
  }
  if (item.value === null || item.value === undefined) {
    if (
      item.kind.type === 'model endpoint' &&
      typeof item.fallback?.value === 'string' &&
      item.fallback.value
    ) {
      return `跟随默认：${item.fallback.value}`;
    }
    return '（未配置）';
  }
  if (typeof item.value === 'string') return item.value;
  return JSON.stringify(item.value);
}

export const SettingField: React.FC<{
  setting: SettingItemView;
  draftValue?: unknown;
  disabled?: boolean;
  onDraftChange?: (value: unknown) => void;
  onReset?: () => void;
}> = ({ setting, draftValue, disabled = false, onDraftChange, onReset }) => {
  const inputId = useId();
  const errorId = useId();
  const effective = draftValue !== undefined ? draftValue : setting.value;
  const readOnly = setting.managedBy === 'consoleAuth';
  const kind = setting.kind;
  const isDirty = isSettingDraftDirty(setting, draftValue);
  const validationError = isDirty ? validateSettingDraft(setting, draftValue) : null;
  const defaultPreview = formatSettingDefaultPreview(setting);
  const settingKey = (
    <div className="break-all font-mono text-micro text-fg-muted">
      {setting.key}
      {!hasSettingName(setting.key) && <Badge tone="warn">待翻译</Badge>}
    </div>
  );
  const isInvalid = Boolean(validationError);

  if (readOnly) {
    return (
      <div className="space-y-1.5">
        <div className="flex items-center justify-between gap-2">
          <span className="min-w-0 break-all text-compact font-medium text-fg">{setting.label}</span>
          <Badge tone={setting.isSet ? 'success' : 'warn'}>
            {setting.isSet ? '已设置' : '未设置'}
          </Badge>
        </div>
        {settingKey}
        <p className="text-compact text-fg-secondary">{setting.hint}</p>
      </div>
    );
  }

  // The console walk locates each editable field by its rounded wrapper and setting key.
  return (
    <div className="min-w-0 space-y-1.5 rounded-md">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <label htmlFor={inputId} className="min-w-0 break-all text-compact font-medium text-fg">
          {setting.label}
        </label>
        {(defaultPreview !== null || onReset) && (
          <div className="flex shrink-0 items-center gap-2">
            {defaultPreview !== null && (
              <span
                title={defaultPreview}
                className="max-w-[180px] truncate font-mono text-micro text-fg-muted"
              >
                默认：{defaultPreview}
              </span>
            )}
            {onReset && (
              <button
                type="button"
                disabled={disabled}
                onClick={onReset}
                className="inline-flex items-center gap-1 rounded-sm text-micro text-fg-muted hover:text-accent-fg disabled:cursor-not-allowed disabled:opacity-50"
              >
                <RotateCcw className="h-3 w-3" />
                恢复默认
              </button>
            )}
          </div>
        )}
      </div>
      {settingKey}

      {kind.type === 'switch' ? (
        <div className="flex items-center gap-2 pt-0.5">
          <Switch
            id={inputId}
            checked={effective === true}
            disabled={disabled}
            onChange={(next) => onDraftChange?.(next)}
          />
          <span className="text-compact text-fg-secondary">
            {effective === true ? '开启' : '关闭'}
          </span>
        </div>
      ) : kind.type === 'text' ||
        kind.type === 'route list' ||
        kind.type === 'emotion refs' ||
        (kind.type === 'string' && kind.singleLine === false) ? (
        <Textarea
          id={inputId}
          rows={5}
          mono
          disabled={disabled}
          invalid={isInvalid}
          aria-describedby={validationError ? errorId : undefined}
          value={
            kind.type === 'route list' || kind.type === 'emotion refs'
              ? draftValue === undefined && setting.redacted
                ? ''
                : typeof effective === 'string'
                  ? effective
                  : effective
                    ? JSON.stringify(effective, null, 2)
                    : ''
              : typeof effective === 'string'
                ? effective
                : ''
          }
          onChange={(e) => {
            onDraftChange?.(e.target.value);
          }}
          placeholder={
            setting.redacted
              ? '当前值已脱敏，输入完整 JSON 数组以整体替换（不可包含 [REDACTED]）'
              : kind.type === 'route list'
                ? '[{"id": "primary", "model": "..."}]'
                : kind.type === 'emotion refs'
                  ? '{"happy": {"refAudioPath": "happy.wav", "promptText": "...", "promptLang": "zh"}}'
                  : ''
          }
        />
      ) : kind.type === 'ordered list' ? (
        (() => {
          const allOptions = Array.isArray(kind.options) ? kind.options : [];
          const currentItems = Array.isArray(effective)
            ? effective.filter((v): v is string => typeof v === 'string')
            : [];
          const minItems = typeof kind.minItems === 'number' ? kind.minItems : 1;
          const maxItems =
            typeof kind.maxItems === 'number'
              ? kind.maxItems
              : allOptions.length > 0
                ? allOptions.length
                : 32;
          const unselected = allOptions.filter((opt) => !currentItems.includes(opt));
          const moveItem = (index: number, delta: -1 | 1) => {
            const target = index + delta;
            if (target < 0 || target >= currentItems.length) return;
            const next = [...currentItems];
            const [item] = next.splice(index, 1);
            next.splice(target, 0, item);
            onDraftChange?.(next);
          };
          const removeItem = (index: number) => {
            if (currentItems.length <= minItems) return;
            onDraftChange?.(currentItems.filter((_, i) => i !== index));
          };
          const addItem = (opt: string) => {
            if (currentItems.length >= maxItems || currentItems.includes(opt)) return;
            onDraftChange?.([...currentItems, opt]);
          };
          return (
            <div
              className="space-y-2"
              aria-describedby={validationError ? errorId : undefined}
            >
              <div className="space-y-1.5" role="list" tabIndex={-1} aria-label={`${setting.label} 优先级列表`}>
                {currentItems.map((opt, idx) => (
                  <div
                    key={opt}
                    role="listitem"
                    className="flex items-center justify-between gap-2 rounded-md border border-hairline bg-surface px-2.5 py-1.5"
                  >
                    <div className="flex min-w-0 items-center gap-2">
                      <span className="font-mono text-micro text-fg-muted">{idx + 1}.</span>
                      <span className="truncate font-mono text-compact text-fg">{opt}</span>
                    </div>
                    <div className="flex shrink-0 items-center gap-1">
                      <IconButton
                        id={idx === 0 ? inputId : undefined}
                        size="sm"
                        variant="ghost"
                        label={`上移 ${opt}`}
                        disabled={disabled || idx === 0}
                        onClick={() => moveItem(idx, -1)}
                      >
                        <ArrowUp className="h-3.5 w-3.5" />
                      </IconButton>
                      <IconButton
                        size="sm"
                        variant="ghost"
                        label={`下移 ${opt}`}
                        disabled={disabled || idx === currentItems.length - 1}
                        onClick={() => moveItem(idx, 1)}
                      >
                        <ArrowDown className="h-3.5 w-3.5" />
                      </IconButton>
                      <IconButton
                        size="sm"
                        variant="ghost"
                        label={`移除 ${opt}`}
                        disabled={disabled || currentItems.length <= minItems}
                        onClick={() => removeItem(idx)}
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                      </IconButton>
                    </div>
                  </div>
                ))}
              </div>
              {unselected.length > 0 && (
                <div className="flex flex-wrap items-center gap-1.5">
                  <span className="text-micro text-fg-muted">可添加：</span>
                  {unselected.map((opt, idx) => (
                    <Button
                      key={opt}
                      id={currentItems.length === 0 && idx === 0 ? inputId : undefined}
                      size="sm"
                      variant="secondary"
                      disabled={disabled || currentItems.length >= maxItems}
                      onClick={() => addItem(opt)}
                    >
                      <Plus className="h-3 w-3" />
                      {opt}
                    </Button>
                  ))}
                </div>
              )}
            </div>
          );
        })()
      ) : kind.type === 'password' ? (
        <TextInput
          id={inputId}
          type="password"
          autoComplete="new-password"
          disabled={disabled}
          invalid={isInvalid}
          aria-describedby={validationError ? errorId : undefined}
          value={typeof draftValue === 'string' ? draftValue : ''}
          onChange={(e) => onDraftChange?.(e.target.value)}
          placeholder={
            setting.isSet
              ? '已设置（输入新值以更新）'
              : setting.source === 'file'
                ? '已设置（配置文件兜底，输入新值以覆盖）'
                : setting.boundElsewhere
                  ? '端点已变更，请重新输入凭据…'
                  : '输入凭据…'
          }
        />
      ) : kind.type === 'password list' ? (
        (() => {
          const draftKeys = Array.isArray(draftValue)
            ? draftValue.filter((v): v is string => typeof v === 'string')
            : [];
          const maxItems = typeof kind.maxItems === 'number' ? kind.maxItems : 32;
          const updateAt = (index: number, nextVal: string) => {
            const next = [...draftKeys];
            next[index] = nextVal;
            onDraftChange?.(next);
          };
          const moveAt = (index: number, delta: -1 | 1) => {
            const target = index + delta;
            if (target < 0 || target >= draftKeys.length) return;
            const next = [...draftKeys];
            const [item] = next.splice(index, 1);
            next.splice(target, 0, item);
            onDraftChange?.(next);
          };
          const removeAt = (index: number) => {
            onDraftChange?.(draftKeys.filter((_, i) => i !== index));
          };
          const addRow = () => {
            if (draftKeys.length >= maxItems) return;
            onDraftChange?.([...draftKeys, '']);
          };
          return (
            <div className="space-y-2" aria-describedby={validationError ? errorId : undefined}>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <Badge tone={setting.isSet ? 'success' : setting.boundElsewhere ? 'warn' : 'neutral'}>
                  {formatSettingDisplay(setting)}
                </Badge>
                <Button
                  id={draftKeys.length === 0 ? inputId : undefined}
                  aria-label={draftKeys.length === 0 ? '替换密钥池' : undefined}
                  size="sm"
                  variant="secondary"
                  disabled={disabled || draftKeys.length >= maxItems}
                  onClick={addRow}
                >
                  <Plus className="h-3 w-3" />
                  {draftKeys.length === 0 ? '替换密钥池' : '添加密钥'}
                </Button>
              </div>
              {draftKeys.length > 0 && (
                <div className="space-y-1.5">
                  {draftKeys.map((keyVal, idx) => (
                    <div key={idx} className="flex items-center gap-1.5">
                      <TextInput
                        id={idx === 0 ? inputId : undefined}
                        type="password"
                        autoComplete="new-password"
                        disabled={disabled}
                        invalid={isInvalid}
                        aria-label={`${setting.label} 第 ${idx + 1} 个密钥`}
                        value={keyVal}
                        onChange={(e) => updateAt(idx, e.target.value)}
                        placeholder={`第 ${idx + 1} 个密钥（保存后整体替换，已隐藏）`}
                      />
                      <IconButton
                        size="sm"
                        variant="ghost"
                        label={`上移第 ${idx + 1} 个密钥`}
                        disabled={disabled || idx === 0}
                        onClick={() => moveAt(idx, -1)}
                      >
                        <ArrowUp className="h-3.5 w-3.5" />
                      </IconButton>
                      <IconButton
                        size="sm"
                        variant="ghost"
                        label={`下移第 ${idx + 1} 个密钥`}
                        disabled={disabled || idx === draftKeys.length - 1}
                        onClick={() => moveAt(idx, 1)}
                      >
                        <ArrowDown className="h-3.5 w-3.5" />
                      </IconButton>
                      <IconButton
                        size="sm"
                        variant="ghost"
                        label={`删除第 ${idx + 1} 个密钥`}
                        disabled={disabled}
                        onClick={() => removeAt(idx)}
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                      </IconButton>
                    </div>
                  ))}
                </div>
              )}
            </div>
          );
        })()
      ) : kind.type === 'model endpoint' ? (
        <div className="space-y-1">
          <TextInput
            id={inputId}
            type="text"
            mono
            disabled={disabled}
            maxLength={kind.maxChars}
            invalid={isInvalid}
            aria-describedby={validationError ? errorId : undefined}
            value={typeof effective === 'string' ? effective : ''}
            onChange={(e) => {
              onDraftChange?.(e.target.value);
            }}
            placeholder={
              typeof setting.fallback?.value === 'string' && setting.fallback.value
                ? `跟随默认：${setting.fallback.value}`
                : 'https://api.example.com/v1 或 http://127.0.0.1:8317'
            }
          />
          <div className="flex flex-wrap items-center gap-2 text-micro text-fg-muted">
            {setting.value === null && typeof setting.fallback?.value === 'string' && (
              <Badge tone="neutral">
                当前生效：跟随默认 ({setting.fallback.source || 'dependencies.json'})
              </Badge>
            )}
            {typeof kind.maxChars === 'number' && <span>最多 {kind.maxChars} 字符</span>}
          </div>
        </div>
      ) : kind.type === 'loopback origin' ? (
        <div className="space-y-1">
          <TextInput
            id={inputId}
            type="text"
            mono
            disabled={disabled}
            maxLength={kind.maxChars}
            invalid={isInvalid}
            aria-describedby={validationError ? errorId : undefined}
            value={typeof effective === 'string' ? effective : ''}
            onChange={(e) => {
              onDraftChange?.(e.target.value);
            }}
            placeholder="http://127.0.0.1:9000"
          />
          {typeof kind.maxChars === 'number' && (
            <div className="text-micro text-fg-muted">最多 {kind.maxChars} 字符</div>
          )}
        </div>
      ) : kind.type === 'integer' || kind.type === 'number' || kind.type === 'probability' ? (
        <TextInput
          id={inputId}
          type="number"
          disabled={disabled}
          min={kind.min}
          max={kind.max}
          step={kind.type === 'integer' ? 1 : 'any'}
          invalid={isInvalid}
          aria-describedby={validationError ? errorId : undefined}
          value={effective === null || effective === undefined ? '' : String(effective)}
          onChange={(e) => {
            onDraftChange?.(e.target.value);
          }}
        />
      ) : kind.type === 'choice' && Array.isArray(kind.options) ? (
        <Select
          id={inputId}
          disabled={disabled}
          invalid={isInvalid}
          aria-describedby={validationError ? errorId : undefined}
          value={typeof effective === 'string' ? effective : ''}
          onChange={(e) => onDraftChange?.(e.target.value)}
        >
          {typeof effective !== 'string' && <option value="">（请选择）</option>}
          {kind.options.map((opt) => (
            <option key={opt} value={opt}>
              {opt}
            </option>
          ))}
        </Select>
      ) : kind.type === 'daily time' ? (
        <TextInput
          id={inputId}
          type="time"
          disabled={disabled}
          invalid={isInvalid}
          aria-describedby={validationError ? errorId : undefined}
          value={typeof effective === 'string' ? effective : ''}
          onChange={(e) => onDraftChange?.(e.target.value)}
        />
      ) : (
        <TextInput
          id={inputId}
          type="text"
          disabled={disabled}
          invalid={isInvalid}
          aria-describedby={validationError ? errorId : undefined}
          value={
            (kind.type === 'id list' || kind.type === 'conversation list' || kind.type === 'route tokens') &&
            typeof draftValue === 'string'
              ? draftValue
              : Array.isArray(effective)
                ? effective.join(', ')
                : effective !== null && typeof effective === 'object'
                  ? JSON.stringify(effective)
                  : effective === null || effective === undefined
                    ? ''
                    : String(effective)
          }
          onChange={(e) => {
            onDraftChange?.(e.target.value);
          }}
          placeholder={formatSettingDisplay(setting)}
        />
      )}

      {validationError && (
        <p id={errorId} role="alert" className="text-compact text-danger-fg">
          {validationError}
        </p>
      )}
      <p className="text-compact leading-relaxed text-fg-muted">{setting.hint}</p>
    </div>
  );
};

export const StickySaveBar: React.FC = () => {
  const { dirtyEntry, savingPage: busy, saveDirtyPage: handleSave } = useConsole();
  if (!dirtyEntry || dirtyEntry.count <= 0) return null;

  return (
    <div className="fixed inset-x-0 bottom-0 z-sticky border-t border-strong bg-overlay px-4 py-2.5 shadow-floating">
      <div className="mx-auto flex max-w-6xl items-center justify-between gap-3">
        <div className="text-compact font-medium text-fg">
          {dirtyEntry.label || `有 ${dirtyEntry.count} 项未保存更改`}
        </div>
        <div className="flex items-center gap-2">
          <Button size="sm" variant="ghost" disabled={busy} onClick={dirtyEntry.onDiscard}>
            放弃
          </Button>
          <Button
            size="sm"
            variant="primary"
            disabled={busy || Boolean(dirtyEntry.hasValidationErrors)}
            onClick={() => void handleSave()}
          >
            {busy ? '保存中…' : '保存'}
          </Button>
        </div>
      </div>
    </div>
  );
};

const ToastCard: React.FC<{
  toast: ToastItem;
  onDismiss: (id: string) => void;
}> = ({ toast, onDismiss }) => {
  const remainingRef = useRef(toast.durationMs);
  const startedAtRef = useRef<number | null>(null);
  const timerRef = useRef<number | null>(null);
  const hoveredRef = useRef(false);
  const focusedRef = useRef(false);

  const clearTimer = useCallback(() => {
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
  }, []);

  const startTimer = useCallback(() => {
    if (hoveredRef.current || focusedRef.current || timerRef.current !== null) return;
    if (remainingRef.current <= 0) {
      onDismiss(toast.id);
      return;
    }
    startedAtRef.current = Date.now();
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      startedAtRef.current = null;
      remainingRef.current = 0;
      onDismiss(toast.id);
    }, remainingRef.current);
  }, [onDismiss, toast.id]);

  const pauseTimer = useCallback(() => {
    clearTimer();
    if (startedAtRef.current !== null) {
      const elapsed = Date.now() - startedAtRef.current;
      remainingRef.current = Math.max(0, remainingRef.current - elapsed);
      startedAtRef.current = null;
    }
  }, [clearTimer]);

  useEffect(() => {
    remainingRef.current = toast.durationMs;
    startTimer();
    return () => {
      clearTimer();
      startedAtRef.current = null;
    };
  }, [clearTimer, startTimer, toast.durationMs, toast.id]);

  const isDanger = toast.tone === 'danger';

  return (
    <div
      role={isDanger ? 'alert' : 'status'}
      onMouseEnter={() => {
        hoveredRef.current = true;
        pauseTimer();
      }}
      onMouseLeave={() => {
        hoveredRef.current = false;
        startTimer();
      }}
      onFocus={() => {
        focusedRef.current = true;
        pauseTimer();
      }}
      onBlur={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
          focusedRef.current = false;
          startTimer();
        }
      }}
      className={`flex items-center justify-between gap-3 rounded-lg border px-3.5 py-2.5 text-compact text-fg shadow-floating ${
        isDanger
          ? 'border-danger-border bg-danger-soft'
          : 'border-strong bg-overlay'
      }`}
    >
      <div className="flex items-center gap-2">
        {toast.tone === 'success' ? (
          <Check className="h-3.5 w-3.5 shrink-0 text-success-fg" />
        ) : toast.tone === 'danger' ? (
          <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-danger-fg" />
        ) : toast.tone === 'warn' ? (
          <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-warn-fg" />
        ) : (
          <Info className="h-3.5 w-3.5 shrink-0 text-accent-fg" />
        )}
        <span>{toast.message}</span>
      </div>
      <div className="flex items-center gap-1.5">
        {toast.onUndo && (
          <button
            type="button"
            onClick={() => {
              toast.onUndo?.();
              onDismiss(toast.id);
            }}
            className="font-semibold text-accent-fg hover:underline"
          >
            {toast.undoLabel || '撤销'}
          </button>
        )}
        <IconButton
          size="sm"
          variant="ghost"
          label="关闭通知"
          onClick={() => onDismiss(toast.id)}
          className="text-fg-muted hover:text-fg"
        >
          <X className="h-3.5 w-3.5" />
        </IconButton>
      </div>
    </div>
  );
};

export const ToastHost: React.FC = () => {
  const { toasts, dismissToast, dirtyEntry, inspector } = useConsole();
  if (!toasts.length) return null;

  const lifted = inspector !== null || (dirtyEntry?.count ?? 0) > 0;

  return (
    <div
      className={`fixed ${lifted ? 'bottom-16' : 'bottom-4'} right-4 z-toast flex max-w-sm flex-col gap-2`}
      aria-live="polite"
    >
      {toasts.map((toast) => (
        <ToastCard key={toast.id} toast={toast} onDismiss={dismissToast} />
      ))}
    </div>
  );
};

function tabStops(panel: HTMLElement) {
  return Array.from(panel.querySelectorAll<HTMLElement>(
    'button:not(:disabled), [href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled), summary, [tabindex]:not([tabindex="-1"]):not(:disabled)',
  )).filter(element => element.tabIndex >= 0 && !element.closest('[hidden], [inert]'));
}

export function containTab(event: Pick<KeyboardEvent, 'key' | 'shiftKey' | 'preventDefault'>, panel: HTMLElement) {
  if (event.key !== 'Tab') return;
  const targets = tabStops(panel);
  const first = targets[0];
  const last = targets[targets.length - 1];
  const active = document.activeElement;
  if (!first || !targets.some(target => target === active) || active === (event.shiftKey ? first : last)) {
    event.preventDefault();
    (event.shiftKey ? last : first)?.focus();
  }
}

function topDialog(closingPanel: HTMLElement | null = null) {
  // The workbench mounts the menu, palette and confirmation in stacking order.
  const native = document.querySelector<HTMLElement>('dialog[open]');
  if (native && !native.contains(closingPanel)) return native;
  const dialogs = document.querySelectorAll<HTMLElement>('[role="dialog"][aria-modal="true"]');
  // Layout effect cleanup can run while the closing dialog is still mounted.
  return Array.from(dialogs).reverse().find(dialog => !dialog.contains(closingPanel));
}

function restoreDialogFocus(panel: HTMLElement | null, previous: Element | null) {
  const remaining = topDialog(panel);
  const active = document.activeElement;
  if (remaining?.contains(active)) return;
  // A confirmed action may already have focused its destination, e.g. another setting.
  if (!remaining && active !== document.body && !panel?.contains(active)) return;
  if (previous instanceof HTMLElement && previous.isConnected && (!remaining || remaining.contains(previous))) {
    previous.focus({ preventScroll: true });
  }
  if (remaining && !remaining.contains(document.activeElement)) {
    tabStops(remaining)[0]?.focus();
  }
}

export function useDialogFocus(open: boolean, composing?: React.RefObject<boolean>) {
  const panel = useRef<HTMLDivElement>(null);
  React.useLayoutEffect(() => {
    const dialog = panel.current;
    if (!open || !dialog) return;
    const previous = document.activeElement;
    if (topDialog() === dialog) tabStops(dialog)[0]?.focus();
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Tab' || event.defaultPrevented || topDialog() !== dialog) return;
      if (composing?.current || event.isComposing || event.keyCode === 229) return;
      containTab(event, dialog);
    };
    // Clicking text inside the overlay can leave the document body focused.
    window.addEventListener('keydown', onKeyDown);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      restoreDialogFocus(dialog, previous);
    };
  }, [open, composing]);
  return panel;
}

export const ConfirmModal: React.FC = () => {
  const { confirmRequest, closeConfirm, setConfirmBusy } = useConsole();
  const [busy, setBusy] = useState(false);
  const [errorState, setErrorState] = useState<{
    request: typeof confirmRequest;
    message: string;
  } | null>(null);
  const titleId = useId();
  const descId = useId();
  const panelRef = useRef<HTMLDivElement>(null);
  const cancelBtnRef = useRef<HTMLButtonElement>(null);

  const isOpen = Boolean(confirmRequest);

  useEffect(() => {
    if (!isOpen) return;
    const previous = document.activeElement;
    const panel = panelRef.current;
    cancelBtnRef.current?.focus();
    const onKeyDown = (event: KeyboardEvent) => {
      if (panelRef.current) containTab(event, panelRef.current);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      setConfirmBusy(false);
      restoreDialogFocus(panel, previous);
    };
  }, [isOpen, setConfirmBusy]);

  if (!confirmRequest) return null;

  const inlineError =
    errorState && errorState.request === confirmRequest ? errorState.message : null;

  const runConfirm = async () => {
    if (busy) return;
    setErrorState(null);
    setBusy(true);
    setConfirmBusy(true);
    try {
      await confirmRequest.onConfirm();
      setConfirmBusy(false);
      closeConfirm();
    } catch (err) {
      const message =
        err instanceof Error && err.message ? err.message : '操作执行失败，请稍后重试';
      setErrorState({ request: confirmRequest, message });
    } finally {
      setBusy(false);
      setConfirmBusy(false);
    }
  };

  return (
    <div
      className="fixed inset-0 z-modal flex items-center justify-center p-4"
      role="dialog"
      aria-modal="true"
      aria-labelledby={titleId}
      aria-describedby={descId}
    >
      <button
        type="button"
        tabIndex={-1}
        aria-label="关闭确认对话框"
        disabled={busy}
        onClick={() => {
          if (!busy) closeConfirm();
        }}
        className="absolute inset-0 bg-scrim"
      />
      <div
        ref={panelRef}
        className="relative w-full max-w-md rounded-xl border border-hairline bg-overlay p-5 shadow-overlay"
      >
        <div className="flex items-start gap-3">
          <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full bg-danger-soft text-danger-fg">
            <AlertTriangle className="h-4 w-4" />
          </div>
          <div className="min-w-0 flex-1">
            <h3 id={titleId} className="text-heading font-semibold text-fg">
              {confirmRequest.title}
            </h3>
            <p
              id={descId}
              className="mt-1.5 whitespace-pre-line text-compact leading-relaxed text-fg-secondary"
            >
              {confirmRequest.description}
            </p>
          </div>
        </div>
        {inlineError && (
          <Callout tone="danger" role="alert" compact className="mt-3">
            {inlineError}
          </Callout>
        )}
        <div className="mt-5 flex justify-end gap-2">
          <Button
            ref={cancelBtnRef}
            size="sm"
            variant="secondary"
            disabled={busy}
            onClick={closeConfirm}
          >
            取消
          </Button>
          <Button
            size="sm"
            variant={confirmRequest.danger ? 'danger' : 'primary'}
            disabled={busy}
            onClick={() => void runConfirm()}
          >
            {busy ? '执行中…' : confirmRequest.confirmLabel || '确认执行'}
          </Button>
        </div>
      </div>
    </div>
  );
};

export const ReconnectBanner: React.FC = () => {
  const { liveDisconnected, refreshLiveData } = useConsole();
  const [retrying, setRetrying] = useState(false);

  if (!liveDisconnected) return null;

  const handleRetry = async () => {
    if (retrying) return;
    setRetrying(true);
    try {
      await refreshLiveData();
    } finally {
      setRetrying(false);
    }
  };

  return (
    <div
      role="status"
      className="flex items-center justify-between gap-3 border-b border-warn-border bg-warn-soft px-4 py-1.5 text-compact text-warn-fg"
    >
      <div className="flex items-center gap-2 font-medium">
        <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
        <span>与本地控制台的连接暂时中断，正在尝试重新连接…</span>
      </div>
      <Button
        size="sm"
        variant="secondary"
        disabled={retrying}
        onClick={() => void handleRetry()}
      >
        {retrying ? '重试中…' : '立即重试'}
      </Button>
    </div>
  );
};

export const QqLoginBar: React.FC = () => {
  const { qqLoginState, triggerQqLoginWindow } = useConsole();
  if (qqLoginState !== 'needs-login') return null;

  return (
    <div className="flex items-center justify-between gap-3 border-b border-warn-border bg-warn-soft px-4 py-1.5 text-compact text-warn-fg">
      <div className="flex items-center gap-2 font-medium">
        <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
        <span>QQ 当前需要重新扫码登录（不影响控制台其他配置）</span>
      </div>
      <Button size="sm" variant="primary" onClick={triggerQqLoginWindow}>
        打开 QQ 登录窗口
      </Button>
    </div>
  );
};

export {
  Callout,
  IconButton,
  Select,
  TextInput,
  Textarea,
  type CalloutProps,
  type CalloutTone,
  type ControlSize,
  type IconButtonProps,
  type SelectProps,
  type TextInputProps,
  type TextareaProps,
} from './DesignPrimitives';
