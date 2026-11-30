import React from 'react';
import { AlertTriangle } from 'lucide-react';
import { EmptyState } from '../../components/ConsoleWidgets';
import { Button, Card, CardHeader } from '../../components/Primitives';

export interface WhitelistDraft {
  allowPrivate: string;
  allowGroups: string;
  denyPrivate: string;
  denyGroups: string;
  ownerQQ: string;
}

const INPUT_BASE_CLASS =
  'w-full rounded-md border bg-[var(--bg-surface)] px-2.5 py-1.5 text-xs font-mono text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none disabled:opacity-50';

function fieldClass(hasError: boolean, extra = ''): string {
  const border = hasError
    ? 'border-[var(--danger)] focus:border-[var(--danger)]'
    : 'border-[var(--border-strong)] focus:border-[var(--accent)]';
  return `${INPUT_BASE_CLASS} ${border}${extra ? ` ${extra}` : ''}`;
}

interface WhitelistCardProps {
  ready: boolean;
  error: string | null;
  ignoredCount?: number;
  draft: WhitelistDraft;
  fieldErrors?: Partial<Record<keyof WhitelistDraft, string>>;
  formError?: string | null;
  dirty: boolean;
  saving: boolean;
  onUpdateField: (field: keyof WhitelistDraft, value: string) => void;
  onSave: () => void;
  onDiscard: () => void;
  onRetry: () => void;
}

const LIST_FIELDS: {
  field: Exclude<keyof WhitelistDraft, 'ownerQQ'>;
  id: string;
  label: string;
  rows: number;
  placeholder: string;
}[] = [
  {
    field: 'allowPrivate',
    id: 'wl-allow-private',
    label: '允许私聊列表 (allow.private)',
    rows: 4,
    placeholder: '每行一个 QQ 号',
  },
  {
    field: 'allowGroups',
    id: 'wl-allow-groups',
    label: '允许群聊列表 (allow.groups)',
    rows: 4,
    placeholder: '每行一个群号',
  },
  {
    field: 'denyPrivate',
    id: 'wl-deny-private',
    label: '拒绝私聊黑名单 (deny.private)',
    rows: 3,
    placeholder: '每行一个拦截 QQ 号',
  },
  {
    field: 'denyGroups',
    id: 'wl-deny-groups',
    label: '拒绝群聊黑名单 (deny.groups)',
    rows: 3,
    placeholder: '每行一个拦截群号',
  },
];

export const WhitelistCard: React.FC<WhitelistCardProps> = ({
  ready,
  error,
  ignoredCount = 0,
  draft,
  fieldErrors,
  formError,
  dirty,
  saving,
  onUpdateField,
  onSave,
  onDiscard,
  onRetry,
}) => {
  const hasErrors =
    Boolean(formError) || Object.values(fieldErrors ?? {}).some((msg) => Boolean(msg));
  const ownerErr = fieldErrors?.ownerQQ;

  return (
    <Card>
      <CardHeader
        title="准入黑白名单与主人账号"
        subtitle="每行或逗号分隔填写纯数字 QQ 号/群号（无前导零）；仅逐项提交本次修改过的列表或主人字段"
        actions={
          <div className="flex items-center gap-2">
            {dirty && (
              <Button size="sm" variant="ghost" onClick={onDiscard} disabled={saving}>
                放弃更改
              </Button>
            )}
            <Button
              size="sm"
              variant="primary"
              disabled={!ready || !dirty || saving || hasErrors}
              onClick={onSave}
            >
              {saving ? '保存中…' : '保存白名单'}
            </Button>
          </div>
        }
      />
      <div className="space-y-4 p-4">
        {error && !ready ? (
          <EmptyState
            icon={<AlertTriangle className="h-6 w-6 text-[var(--danger)]" />}
            title="白名单读取失败"
            description={error}
            action={
              <Button size="sm" onClick={onRetry}>
                重新加载
              </Button>
            }
          />
        ) : (
          <>
            {error && (
              <div className="flex items-center justify-between gap-2 rounded-md border border-amber-300 bg-[var(--warn-soft)] px-3 py-2 text-[11px] text-[var(--warn)] dark:border-amber-900">
                <span>最近刷新失败，当前显示缓存名单：{error}</span>
                <Button size="sm" variant="ghost" onClick={onRetry}>
                  重试
                </Button>
              </div>
            )}
            {ignoredCount > 0 && (
              <div className="rounded-md border border-amber-300 bg-[var(--warn-soft)] px-3 py-2 text-[11px] text-[var(--warn)] dark:border-amber-900">
                配置文件中有 {ignoredCount} 条被服务端忽略的无效白名单条目（例如含逗号或前导零），已过滤以免保存对应列表时意外激活。
              </div>
            )}
            {formError && (
              <div
                role="alert"
                className="rounded-md border border-[var(--danger)]/40 bg-[var(--danger-soft)] px-3 py-2 text-[11.5px] text-[var(--danger)]"
              >
                {formError}
              </div>
            )}
            <div className="max-w-sm">
              <label
                htmlFor="wl-owner-qq"
                className="mb-1 block text-xs font-medium text-[var(--text-primary)]"
              >
                主人 QQ 号 (ownerQQ)
              </label>
              <input
                id="wl-owner-qq"
                type="text"
                disabled={!ready || saving}
                aria-invalid={ownerErr ? 'true' : undefined}
                aria-describedby={ownerErr ? 'wl-owner-qq-error' : undefined}
                value={draft.ownerQQ}
                onChange={(e) => onUpdateField('ownerQQ', e.target.value)}
                className={fieldClass(Boolean(ownerErr))}
                placeholder={ready ? '留空表示取消绑定主人 QQ' : '加载中…'}
              />
              {ownerErr && (
                <p id="wl-owner-qq-error" role="alert" className="mt-1 text-[11.5px] text-[var(--danger)]">
                  {ownerErr}
                </p>
              )}
            </div>

            <div className="grid gap-4 md:grid-cols-2">
              {LIST_FIELDS.map(({ field, id, label, rows, placeholder }) => {
                const err = fieldErrors?.[field];
                const errId = `${id}-error`;
                return (
                  <div key={field}>
                    <label
                      htmlFor={id}
                      className="mb-1 block text-xs font-medium text-[var(--text-primary)]"
                    >
                      {label}
                    </label>
                    <textarea
                      id={id}
                      rows={rows}
                      disabled={!ready || saving}
                      aria-invalid={err ? 'true' : undefined}
                      aria-describedby={err ? errId : undefined}
                      value={draft[field]}
                      onChange={(e) => onUpdateField(field, e.target.value)}
                      className={fieldClass(Boolean(err), 'leading-relaxed')}
                      placeholder={placeholder}
                    />
                    {err && (
                      <p id={errId} role="alert" className="mt-1 text-[11.5px] text-[var(--danger)]">
                        {err}
                      </p>
                    )}
                  </div>
                );
              })}
            </div>
          </>
        )}
      </div>
    </Card>
  );
};
