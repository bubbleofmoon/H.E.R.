import { ApiRequestError } from '../../api/client';
import type { PersonaSuggestion, UndoSuggestionResponse } from '../../api/persona';

const isVersion = (v: unknown): v is number => typeof v === 'number' && Number.isSafeInteger(v) && v > 0;
const reasons: Record<string, string> = {
  'previous persona name is already in use': '原人设名称已被占用',
  'persona not found': '人设已删除',
  'persona active version changed': '生效版本已改变',
  'active version is ambiguous or damaged': '生效版本重复或已损坏',
  'suggestion predecessor is inconsistent': '原版本与应用记录不符',
  'previous version is missing, unapproved or damaged': '原版本已丢失、未获批准或已损坏',
  'previous name is unavailable': '无法读取原人设名称',
  'suggestion decision changed': '处理结果已改变',
  'suggestion activation is unavailable or was superseded': '已有新的生效选择',
  'suggestion activation proof is inconsistent': '生效记录不匹配',
  'suggestion acceptance is missing or inconsistent': '缺少匹配的接受记录',
  'suggestion application proof is missing or inconsistent': '缺少匹配的应用凭据',
};

export function undoAction(item: PersonaSuggestion) {
  const { applicationId, appliedVersion, previousActiveVersion, undoState } = item;
  if (item.status !== 'applied' && item.status !== 'approved') return null;
  if (!applicationId || !isVersion(appliedVersion) || !isVersion(previousActiveVersion) ||
      previousActiveVersion >= appliedVersion || !item.personaName || !item.personaId) return null;
  const retry = undoState === 'uncertain';
  if (!retry && (undoState !== 'eligible' || item.currentVersion !== appliedVersion)) return null;
  const target = `「${item.personaName}」(${item.personaId})`;
  return {
    applicationId,
    label: retry ? '核实撤销' : '撤销',
    description: `${target} 的 v${appliedVersion} 将恢复到 v${previousActiveVersion}。` +
      (retry ? '将核实上次撤销并在仍可撤销时继续。不会覆盖后续生效的版本。' : ''),
  };
}

function history(restored: number, current: unknown) {
  const now = current === null ? '当前没有生效版本' : isVersion(current) ? `当前生效 v${current}` : '当前版本未知';
  return `已撤销，当时恢复至 v${restored}，${now}。`;
}

export function undoNotice(item: PersonaSuggestion, failedRead: boolean) {
  if (item.status === 'reverted' && item.resolvedBy === 'faithfulness') return null;
  if (item.status === 'reverted' && item.undoState === 'unknown' && item.undoReason) return item.undoReason;
  if (item.undoState === 'settled' && isVersion(item.restoredVersion)) {
    return history(item.restoredVersion, failedRead ? undefined : item.currentVersion);
  }
  if (item.undoState === 'uncertain') return '上次撤销的发布结果尚未确认。';
  if (item.undoState === 'unavailable' && item.undoReason) {
    return `无法撤销，${reasons[item.undoReason] ?? item.undoReason}。`;
  }
  if (item.status !== 'approved' && item.status !== 'applied' && item.status !== 'reverted') return null;
  if (failedRead || !undoAction(item)) return '撤销资格未知，请刷新后核实。';
  return `可以撤销至 v${item.previousActiveVersion}。`;
}

export function sameRestore(item: PersonaSuggestion, row: PersonaSuggestion) {
  return row?.id === item.id && row.personaId === item.personaId && row.applicationId === item.applicationId &&
    row.status === 'reverted' && row.appliedVersion === item.appliedVersion &&
    isVersion(row.restoredVersion) && row.restoredVersion === item.previousActiveVersion;
}

export function undoReceipt(item: PersonaSuggestion, res: UndoSuggestionResponse) {
  return res?.ok === true && res.id === item.id && res.personaId === item.personaId &&
    res.restoredVersion === item.previousActiveVersion && sameRestore(item, res.suggestion);
}

export function undoFailure(error: unknown): string {
  if (error instanceof ApiRequestError) {
    if (error.status === 503) return '撤销发布结果尚未确认，请刷新并核实。';
    if ([400, 401, 403, 404, 409].includes(error.status)) return '撤销请求被拒绝，请核对权限和最新版本。';
  }
  return '未收到可核实的撤销回复，结果未知，请刷新核实。';
}
