import React from 'react';
import { AlertTriangle } from 'lucide-react';
import { EmptyState } from '../../components/ConsoleWidgets';
import { Button, Callout, Card, CardHeader, TextInput, Textarea } from '../../components/Primitives';

export interface WhitelistDraft {
  allowPrivate: string;
  allowGroups: string;
  denyPrivate: string;
  denyGroups: string;
  ownerQQ: string;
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
            icon={<AlertTriangle className="h-6 w-6 text-danger-fg" />}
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
              <Callout
                tone="warn"
                role="status"
                compact
                actions={
                  <Button size="sm" variant="ghost" onClick={onRetry}>
                    重试
                  </Button>
                }
              >
                最近刷新失败，当前显示缓存名单：{error}
              </Callout>
            )}
            {ignoredCount > 0 && (
              <Callout tone="warn" compact>
                配置文件中有 {ignoredCount} 条被服务端忽略的无效白名单条目（例如含逗号或前导零），已过滤以免保存对应列表时意外激活。
              </Callout>
            )}
            {formError && (
              <Callout tone="danger" role="alert" compact>
                {formError}
              </Callout>
            )}
            <div className="max-w-sm">
              <label
                htmlFor="wl-owner-qq"
                className="mb-1 block text-compact font-medium text-fg"
              >
                主人 QQ 号 (ownerQQ)
              </label>
              <TextInput
                id="wl-owner-qq"
                type="text"
                mono
                disabled={!ready || saving}
                invalid={Boolean(ownerErr)}
                aria-describedby={ownerErr ? 'wl-owner-qq-error' : undefined}
                value={draft.ownerQQ}
                onChange={(e) => onUpdateField('ownerQQ', e.target.value)}
                placeholder={ready ? '留空表示取消绑定主人 QQ' : '加载中…'}
              />
              {ownerErr && (
                <p id="wl-owner-qq-error" role="alert" className="mt-1 text-micro text-danger-fg">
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
                      className="mb-1 block text-compact font-medium text-fg"
                    >
                      {label}
                    </label>
                    <Textarea
                      id={id}
                      rows={rows}
                      mono
                      disabled={!ready || saving}
                      invalid={Boolean(err)}
                      aria-describedby={err ? errId : undefined}
                      value={draft[field]}
                      onChange={(e) => onUpdateField(field, e.target.value)}
                      className="leading-relaxed"
                      placeholder={placeholder}
                    />
                    {err && (
                      <p id={errId} role="alert" className="mt-1 text-micro text-danger-fg">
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
