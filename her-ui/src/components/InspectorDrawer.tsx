import React, { useEffect, useRef, useState } from 'react';
import { X } from 'lucide-react';
import { sessionRevisionNow, type SettingItemView } from '../api/client';
import { applyRouteEdits, isRouteKey, previewRouteEdits, type RoutePlan } from '../api/routeEdits';
import { useConsole } from '../stores/consoleStore';
import { formatAppliesLabel } from '../utils/format';
import {
  MODEL_CREDENTIAL_KEYS,
  MODEL_ENDPOINT_KEY,
  formatSettingWriteError,
  requireCurrentSetting,
  previewRouteReset,
  isSettingDraftDirty,
  parseSettingDraftForSave,
  resolveActiveModelEndpoint,
  useLatestCallback,
} from '../utils/herHelpers';
import { localizeSettingItem } from '../utils/settingSearch';
import { focusSettingEditor } from '../utils/settingFocus';
import { validateSettingDraft } from '../utils/settingValidation';
import { AuditInspector } from './AuditInspector';
import { Badge, Button, IconButton, SettingField } from './Primitives';
import { ConversationInspector } from './ConversationInspector';
import { ErrorBoundary } from './ErrorBoundary';
import { PersonaInspector } from './PersonaInspector';

export const InspectorDrawer: React.FC = () => {
  const {
    inspector,
    setInspector,
    navigate,
    refreshLiveData,
    settings,
    settingsAvailable,
    conversations,
    saveSetting,
    resetSetting,
    openConfirm,
    pushToast,
    setInspectorDirty,
    settingJump,
  } = useConsole();

  const panel = useRef<HTMLElement>(null);
  const [draft, setDraft] = useState<{ key: string; value: unknown }>();
  const draftValue = inspector?.kind === 'setting' && draft?.key === inspector.key ? draft.value : undefined;
  const [busy, setBusy] = useState(false);
  const prevSettingKeyRef = useRef<string | null>(null);
  const draftRevRef = useRef(0);
  const draftBaselineRef = useRef<SettingItemView | null>(null);
  const draftEndpointRef = useRef<string | undefined>(undefined);

  const rawSettingItem =
    inspector?.kind === 'setting'
      ? settings.find((item) => item.key === inspector.key) ?? null
      : null;
  const settingItem = rawSettingItem ? localizeSettingItem(rawSettingItem) : null;

  const isSettingDirty = settingItem ? isSettingDraftDirty(settingItem, draftValue) : draftValue !== undefined;
  const settingValidationError = isSettingDirty && (!settingsAvailable || !settingItem)
    ? '设置暂不可用，已保留草稿。'
    : settingItem && isSettingDirty ? validateSettingDraft(settingItem, draftValue) : null;

  useEffect(() => {
    if (inspector?.kind !== 'setting') {
      if (prevSettingKeyRef.current !== null) {
        prevSettingKeyRef.current = null;
        draftRevRef.current += 1;
        setDraft(undefined);
      }
      return;
    }
    if (prevSettingKeyRef.current !== inspector.key) {
      prevSettingKeyRef.current = inspector.key;
      draftBaselineRef.current = null;
      draftEndpointRef.current = undefined;
      draftRevRef.current += 1;
      setDraft(undefined);
    }
  }, [inspector]);

  const handleDraftChange = (next: unknown) => {
    if (!settingItem) return;
    if (isSettingDraftDirty(settingItem, next)) {
      if (!draftBaselineRef.current) {
        draftBaselineRef.current = settingItem;
        if (MODEL_CREDENTIAL_KEYS.has(settingItem.key)) {
          draftEndpointRef.current = resolveActiveModelEndpoint(settings);
        }
      }
    } else {
      draftBaselineRef.current = null;
      draftEndpointRef.current = undefined;
    }
    draftRevRef.current += 1;
    setDraft({ key: settingItem.key, value: next });
  };

  const handleSaveSetting = async () => {
    if (!settingItem || busy || settingValidationError) return;
    let parsedValue: unknown;
    try {
      parsedValue = parseSettingDraftForSave(settingItem, draftValue);
    } catch (err) {
      pushToast(err instanceof Error ? err.message : '设置格式无效', 'danger');
      return;
    }
    const saveRev = draftRevRef.current;
    const baseline = draftBaselineRef.current ?? settingItem;
    const session = sessionRevisionNow();
    let routePlan: RoutePlan | undefined;
    if (isRouteKey(settingItem.key)) {
      setBusy(true);
      try {
        routePlan = await previewRouteEdits([{ key: settingItem.key, value: parsedValue, baseline }]);
        if (draftRevRef.current !== saveRev) return;
      } catch (err) {
        if (session === sessionRevisionNow()) pushToast(formatSettingWriteError(settingItem, err, '预览路由更改失败'), 'danger');
        return;
      } finally {
        setBusy(false);
      }
    }
    let expectedEndpoint: string | undefined;
    if (MODEL_CREDENTIAL_KEYS.has(settingItem.key)) {
      const resolvedEndpoint = draftEndpointRef.current;
      if (!resolvedEndpoint || resolvedEndpoint !== resolveActiveModelEndpoint(settings)) {
        pushToast('模型接口地址已更改或不可用。密钥草稿已保留，请核对接口地址。', 'warn');
        return;
      }
      expectedEndpoint = resolvedEndpoint;
    }
    const isClearedEndpoint =
      (settingItem.kind.type === 'model endpoint' || settingItem.key === MODEL_ENDPOINT_KEY) &&
      parsedValue === null;
    const executeSave = async (confirm: boolean) => {
      setBusy(true);
      try {
        if (!routePlan) await requireCurrentSetting(baseline);
        if (session !== sessionRevisionNow() || draftRevRef.current !== saveRev) return;
        if (routePlan) {
          const result = await applyRouteEdits(routePlan);
          await refreshLiveData();
          if (session !== sessionRevisionNow()) return;
          pushToast(result === 'verified' ? '路由已保存，已重新读取核对。' : '路由已保存。', 'success');
        } else if (isClearedEndpoint) {
          await resetSetting(settingItem.key, confirm, baseline.editRevision);
        } else {
          await saveSetting(settingItem.key, parsedValue, confirm, expectedEndpoint, baseline.editRevision);
        }
        if (draftRevRef.current === saveRev) {
          draftBaselineRef.current = null;
          draftEndpointRef.current = undefined;
          setDraft(undefined);
        }
      } catch (err) {
        if (session !== sessionRevisionNow()) return;
        if (confirm) {
          throw new Error(formatSettingWriteError(settingItem, err, '保存设置失败'));
        }
        pushToast(formatSettingWriteError(settingItem, err, '保存设置失败'), 'danger');
      } finally {
        setBusy(false);
      }
    };

    if (settingItem.confirm || routePlan?.description) {
      openConfirm({
        title: routePlan ? '确认保存路由设置更改？' : `确认修改安全设置 ${settingItem.key}`,
        description: routePlan?.description ??
          '修改安全允许/拒绝列表、所有者或安全开关前需要显式确认，并在必要时立即吊销失去权限的会话。',
        confirmLabel: '确认保存',
        danger: true,
        onConfirm: () => executeSave(true),
      });
      return;
    }
    await executeSave(false);
  };

  const stableSaveSetting = useLatestCallback(handleSaveSetting);

  useEffect(() => {
    if (inspector?.kind === 'setting') {
      setInspectorDirty(isSettingDirty, {
        busy,
        hasValidationErrors: Boolean(settingValidationError),
        onSave: isSettingDirty && !settingValidationError ? stableSaveSetting : undefined,
      });
      return () => setInspectorDirty(false);
    }
    if (!inspector) {
      setInspectorDirty(false);
    }
    return undefined;
  }, [inspector, draftValue, busy, isSettingDirty, settingValidationError, setInspectorDirty, stableSaveSetting]);

  const focused = useRef<typeof settingJump>(null);
  useEffect(() => {
    if (!settingJump?.openDrawer || focused.current === settingJump ||
        rawSettingItem?.key !== settingJump.key || !panel.current) return;
    focused.current = settingJump;
    focusSettingEditor(panel.current, rawSettingItem);
  }, [settingJump, rawSettingItem]);

  if (!inspector) return null;

  const drawerResetKey =
    inspector.kind === 'setting'
      ? `${inspector.kind}:${inspector.key}`
      : `${inspector.kind}:${inspector.id}`;

  const handleResetSetting = async () => {
    if (!settingItem) return;
    const session = sessionRevisionNow();
    const resetRev = draftRevRef.current;
    const baseline = draftBaselineRef.current ?? settingItem;
    const executeReset = async (confirm: boolean, expectedRevision = baseline.editRevision) => {
      setBusy(true);
      try {
        await requireCurrentSetting(baseline);
        if (draftRevRef.current !== resetRev || sessionRevisionNow() !== session) return;
        await resetSetting(settingItem.key, confirm, expectedRevision);
        if (session === sessionRevisionNow() && draftRevRef.current === resetRev) {
          draftBaselineRef.current = null;
          draftEndpointRef.current = undefined;
          setDraft(undefined);
        }
      } catch (err) {
        if (confirm) {
          throw new Error(formatSettingWriteError(settingItem, err, '恢复默认值失败'));
        }
        pushToast(formatSettingWriteError(settingItem, err, '恢复默认值失败'), 'danger');
      } finally {
        setBusy(false);
      }
    };

    if (settingItem.key === 'harness.routes') {
      try {
        const preview = await previewRouteReset();
        if (draftRevRef.current !== resetRev || sessionRevisionNow() !== session) return;
        openConfirm({
          title: '确认重置路由链？',
          description: preview.description,
          confirmLabel: '确认重置',
          danger: true,
          onConfirm: () => executeReset(true, preview.revision),
        });
      } catch (err) {
        if (sessionRevisionNow() === session) pushToast(formatSettingWriteError(settingItem, err, '获取路由重置预览失败'), 'danger');
      }
      return;
    }

    if (settingItem.confirm) {
      openConfirm({
        title: `确认恢复安全设置 ${settingItem.key} 为默认值`,
        description: '此操作会重置该安全设置并在必要时重新计算访问权限。',
        confirmLabel: '确认重置',
        danger: true,
        onConfirm: () => executeReset(true),
      });
      return;
    }
    await executeReset(false);
  };

  return (
    <aside
      ref={panel}
      tabIndex={-1}
      aria-label="右侧详情检视抽屉"
      className="fixed inset-y-0 right-0 z-drawer flex w-full max-w-[440px] flex-col border-l border-hairline bg-overlay shadow-overlay"
    >
      <div className="flex items-start justify-between gap-2 border-b border-hairline px-4 py-3">
        <div className="min-w-0">
          {inspector.kind === 'setting' && settingItem ? (
            <>
              <div className="flex items-center gap-2">
                <h3 className="min-w-0 break-all text-heading font-semibold text-fg">
                  {settingItem.label}
                </h3>
                <Badge tone={settingItem.confirm ? 'warn' : 'accent'}>
                  {formatAppliesLabel(settingItem.applies)}
                </Badge>
              </div>
              <div className="mt-0.5 break-all font-mono text-micro text-fg-muted">
                {settingItem.key}
              </div>
            </>
          ) : inspector.kind === 'conversation' ? (
            <>
              <h3 className="truncate text-heading font-semibold text-fg">
                {conversations.find((c) => c.key === inspector.id)?.name || inspector.id}
              </h3>
              <div className="mt-0.5 font-mono text-micro text-fg-muted">
                {inspector.id}
              </div>
            </>
          ) : inspector.kind === 'persona' ? (
            <>
              <h3 className="truncate text-heading font-semibold text-fg">
                人设详情
              </h3>
              <div className="mt-0.5 font-mono text-micro text-fg-muted">
                {inspector.id}
              </div>
            </>
          ) : inspector.kind === 'audit' ? (
            <h3 className="truncate text-heading font-semibold text-fg">
              审计详情 ({inspector.id})
            </h3>
          ) : (
            <h3 className="truncate text-heading font-semibold text-fg">
              详情检视 ({inspector.key})
            </h3>
          )}
        </div>
        <IconButton
          size="sm"
          variant="ghost"
          label="关闭抽屉"
          onClick={() => setInspector(null)}
          className="text-fg-muted hover:text-fg"
        >
          <X className="h-4 w-4" />
        </IconButton>
      </div>

      <ErrorBoundary
        scope="drawer"
        resetKey={drawerResetKey}
        onGoOverview={() => {
          setInspector(null);
          navigate('overview');
        }}
        onCloseDrawer={() => setInspector(null)}
      >
        {inspector.kind === 'conversation' ? (
          <ConversationInspector key={inspector.id} conversationKey={inspector.id} />
        ) : inspector.kind === 'persona' ? (
          <PersonaInspector key={inspector.id} personaId={inspector.id} />
        ) : (
          <>
            <div className="flex-1 space-y-4 overflow-y-auto p-4 text-compact">
              {inspector.kind === 'setting' && settingItem ? (
                <>
                  <SettingField
                    setting={settingItem}
                    draftValue={draftValue}
                    disabled={busy || !settingsAvailable}
                    onDraftChange={handleDraftChange}
                    onReset={() => void handleResetSetting()}
                  />
                  {rawSettingItem && (rawSettingItem.label !== settingItem.label || rawSettingItem.hint !== settingItem.hint) && (
                    <details className="text-compact text-fg-secondary">
                      <summary className="cursor-pointer text-accent-fg">查看原始名称和说明</summary>
                      <p className="mt-1 break-all">{rawSettingItem.label}</p>
                      <p className="break-words">{rawSettingItem.hint}</p>
                    </details>
                  )}
                </>
              ) : inspector.kind === 'audit' ? (
                <AuditInspector key={inspector.id} auditId={inspector.id} />
              ) : (
                <p className="text-fg-muted">详情视图将在对应功能切片中接入。</p>
              )}
            </div>

            <footer className="flex shrink-0 items-center justify-between gap-2 border-t border-hairline bg-subtle/60 px-4 py-2.5">
              {inspector.kind === 'setting' &&
              settingItem &&
              settingItem.managedBy !== 'consoleAuth' ? (
                <>
                  <span className="text-micro text-fg-muted">
                    {isSettingDirty ? '有未保存的更改' : '与服务端同步'}
                  </span>
                  <div className="flex items-center gap-2">
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={!isSettingDirty || busy}
                      onClick={() => {
                        draftRevRef.current += 1;
                        draftBaselineRef.current = null;
                        draftEndpointRef.current = undefined;
                        setDraft(undefined);
                      }}
                    >
                      放弃
                    </Button>
                    <Button
                      size="sm"
                      variant="primary"
                      disabled={!isSettingDirty || busy || Boolean(settingValidationError)}
                      onClick={() => void handleSaveSetting()}
                    >
                      保存
                    </Button>
                  </div>
                </>
              ) : (
                <div className="ml-auto">
                  <Button size="sm" variant="secondary" onClick={() => setInspector(null)}>
                    关闭
                  </Button>
                </div>
              )}
            </footer>
          </>
        )}
      </ErrorBoundary>
    </aside>
  );
};
