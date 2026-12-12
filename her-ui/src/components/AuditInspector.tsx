import React, { useCallback, useEffect, useRef, useState } from 'react';
import {
  ArrowUpRight,
  FileCheck2,
  History,
  RefreshCw,
  RotateCcw,
} from 'lucide-react';
import { ApiRequestError } from '../api/client';
import {
  AuditEntry,
  StandardAuditEntry,
  auditSettingChanges,
  canUndoAuditEntry,
  fetchAuditRecent,
  isRestoreAuditEntry,
  undoAuditEntry,
} from '../api/security';
import { EmptyState, KeyValueRow } from './ConsoleWidgets';
import { Badge, Button, Callout, Card } from './Primitives';
import { useConsole } from '../stores/consoleStore';
import { formatDateTimeMs, formatErrorMessage, shortDigest } from '../utils/format';

export const AUDIT_UPDATED_EVENT = 'her:audit-updated';

export function auditEntryKey(entry: AuditEntry): string {
  if (isRestoreAuditEntry(entry)) {
    return `restore:${entry.at}`;
  }
  return entry.id;
}

export const AuditInspector: React.FC<{ auditId: string }> = ({ auditId }) => {
  const { openConfirm, pushToast, refreshLiveData, navigate } = useConsole();
  const [entry, setEntry] = useState<AuditEntry | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [undoing, setUndoing] = useState(false);
  const [undoResult, setUndoResult] = useState<{
    id: string;
    restored: string[];
    revoked?: string[];
    settingsKept?: string[];
  } | null>(null);
  const mountedRef = useRef(true);
  const loadGenRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadEntry = useCallback(async () => {
    const gen = ++loadGenRef.current;
    setLoading(true);
    setError(null);
    try {
      const res = await fetchAuditRecent(200);
      if (!mountedRef.current || gen !== loadGenRef.current) return;
      const found = res.entries.find((item) => auditEntryKey(item) === auditId) ?? null;
      setEntry(found);
      if (!found) {
        setError('在最近 200 条审计日志中未找到该记录，可能已过期。');
      }
    } catch (err) {
      if (!mountedRef.current || gen !== loadGenRef.current) return;
      setError(formatErrorMessage(err, '加载审计详情失败'));
    } finally {
      if (mountedRef.current && gen === loadGenRef.current) {
        setLoading(false);
      }
    }
  }, [auditId]);

  useEffect(() => {
    void loadEntry();
  }, [loadEntry]);

  const executeUndo = async (stdEntry: StandardAuditEntry, forceConfirm: boolean) => {
    setUndoing(true);
    try {
      const res = await undoAuditEntry(stdEntry.id, forceConfirm);
      if (!mountedRef.current) return;
      setUndoResult({
        id: res.id,
        restored: res.restored ?? [],
        revoked: res.revoked,
        settingsKept: res.settingsKept,
      });
      pushToast(`已撤销操作 ${stdEntry.path}`, 'success');
      window.dispatchEvent(new CustomEvent(AUDIT_UPDATED_EVENT));
      await Promise.all([loadEntry(), refreshLiveData()]);
    } catch (err) {
      if (!mountedRef.current) return;
      const needsConfirm =
        err instanceof ApiRequestError &&
        err.status === 409 &&
        !forceConfirm &&
        (err.message.includes('确认') || err.message.toLowerCase().includes('confirm'));
      if (needsConfirm) {
        window.setTimeout(() => {
          if (!mountedRef.current) return;
          openConfirm({
            title: '需要二次安全确认',
            description: `后端要求对安全类变更进行二次确认 (${err.message})。撤销该变更会影响控制台访问策略，确认强制执行撤销吗？`,
            confirmLabel: '强制确认撤销',
            danger: true,
            onConfirm: () => executeUndo(stdEntry, true),
          });
        }, 0);
        return;
      }
      pushToast(formatErrorMessage(err, '撤销失败'), 'danger');
    } finally {
      if (mountedRef.current) {
        setUndoing(false);
      }
    }
  };

  const requestUndo = (stdEntry: StandardAuditEntry) => {
    openConfirm({
      title: '确认撤销该审计变更？',
      description: `将撤销 ${stdEntry.method} ${stdEntry.path}（记录 ID: ${stdEntry.id}）。若设置或文件已被后续修改，撤销将被拒绝。安全策略变更需要二次确认。`,
      confirmLabel: '确认撤销',
      danger: true,
      onConfirm: () => executeUndo(stdEntry, false),
    });
  };

  if (loading && !entry) {
    return (
      <div className="flex items-center gap-2 py-8 text-compact text-fg-muted">
        <RefreshCw className="h-3.5 w-3.5 animate-spin" />
        <span>正在读取审计记录详情…</span>
      </div>
    );
  }

  if (!entry) {
    return (
      <EmptyState
        icon={<History className="h-6 w-6" />}
        title="未找到审计记录"
        description={error || '未匹配到对应的审计条目。'}
        action={
          <Button size="sm" onClick={() => void loadEntry()}>
            重试加载
          </Button>
        }
      />
    );
  }

  if (isRestoreAuditEntry(entry)) {
    const restoreOk = entry.result === 'succeeded' || entry.result === 'ok';
    const restoreStarted = entry.result === 'started';
    const restoreTone = restoreOk ? 'success' : restoreStarted ? 'accent' : 'danger';
    return (
      <div className="space-y-4">
        <div className="flex items-center justify-between gap-2">
          <Badge tone={restoreOk ? 'success' : restoreStarted ? 'accent' : 'warn'}>
            备份恢复记录
          </Badge>
          <span className="font-mono text-micro text-fg-muted">
            {formatDateTimeMs(entry.at)}
          </span>
        </div>

        <Card className="p-3">
          <KeyValueRow label="动作" value={<span className="font-mono">{entry.action}</span>} />
          <KeyValueRow label="归档文件" value={<span className="font-mono">{entry.archive}</span>} />
          <KeyValueRow label="恢复范围" value={entry.scope} />
          <KeyValueRow label="执行来源" value={entry.by} />
          <KeyValueRow
            label="结果"
            value={
              <Badge tone={restoreTone}>{entry.result}</Badge>
            }
          />
          {entry.rollbackStatus && <KeyValueRow label="回滚状态" value={entry.rollbackStatus} />}
          {entry.preRestoreArchive && (
            <KeyValueRow
              label="恢复前备份"
              value={<span className="font-mono">{entry.preRestoreArchive}</span>}
            />
          )}
        </Card>

        {entry.detail && (
          <Card className="p-3">
            <div className="mb-1 text-micro font-semibold text-fg-muted">详细信息</div>
            <p className="whitespace-pre-wrap break-all font-mono text-micro text-fg-secondary">
              {entry.detail}
            </p>
          </Card>
        )}

        <Callout tone="neutral" compact>
          备份恢复审计记录仅作归档追踪，如需再次恢复请前往「系统维护 / 备份与恢复」选择还原前备份档。
        </Callout>
      </div>
    );
  }

  const tokenRotation = entry.path === '/api/console/token';
  const changes = auditSettingChanges(entry);
  const settingsChange =
    changes.length > 0 ||
    entry.path.startsWith('/api/settings') ||
    entry.path === '/api/whitelist' ||
    entry.path === '/api/security';

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-1.5">
          <Badge tone="neutral">{entry.method}</Badge>
          <Badge tone={entry.status >= 400 || entry.ok === false ? 'danger' : 'success'}>
            HTTP {entry.status}
          </Badge>
        </div>
        <span className="font-mono text-micro text-fg-muted">
          {formatDateTimeMs(entry.ts)}
        </span>
      </div>

      <Card className="p-3">
        <KeyValueRow label="审计 ID" value={<span className="font-mono">{entry.id}</span>} />
        <KeyValueRow label="接口路径" value={<span className="font-mono">{entry.path}</span>} />
        {entry.key && (
          <KeyValueRow label="关联对象" value={<span className="font-mono">{entry.key}</span>} />
        )}
        {entry.error && (
          <KeyValueRow
            label="错误信息"
            value={<span className="text-danger-fg">{entry.error}</span>}
          />
        )}
      </Card>

      {settingsChange && (
        <Callout
          tone="neutral"
          compact
          actions={
            <Button
              size="sm"
              variant="ghost"
              onClick={() => navigate('settings', 'history')}
            >
              查看变更历史
              <ArrowUpRight className="h-3.5 w-3.5" />
            </Button>
          }
        >
          要对比设置变更前后的值，请查看设置变更历史。
        </Callout>
      )}

      {changes.length > 0 && (
        <Card className="space-y-2 p-3">
          <div className="text-compact font-semibold text-fg">设置版本变更 ({changes.length})</div>
          {changes.map(({ key, priorRevision, revision }) => (
            <div key={key} className="flex flex-wrap justify-between gap-2 font-mono text-micro">
              <span className="break-all text-fg">{key}</span>
              <span className="text-fg-secondary">{priorRevision ?? '未设置'} → {revision}</span>
            </div>
          ))}
        </Card>
      )}

      <div className="space-y-2">
        <div className="flex items-center gap-1.5 text-compact font-semibold text-fg">
          <FileCheck2 className="h-3.5 w-3.5 text-accent-fg" />
          <span>文件校验摘要 ({entry.files.length})</span>
        </div>
        {entry.files.length === 0 ? (
          <Callout tone="neutral" compact icon={false}>
            该条操作未关联磁盘文件快照差异。
          </Callout>
        ) : (
          <div className="space-y-2">
            {entry.files.map((fileDiff) => (
              <Card key={`${fileDiff.file}:${fileDiff.backup}`} className="space-y-1 p-2.5">
                <div className="truncate font-mono text-micro font-medium text-fg">
                  {fileDiff.file}
                </div>
                <div className="grid grid-cols-[68px_1fr] gap-x-2 gap-y-0.5 font-mono text-micro text-fg-muted">
                  <span>beforeSha</span>
                  <span className="truncate" title={fileDiff.beforeSha}>
                    {shortDigest(fileDiff.beforeSha)}
                  </span>
                  <span>afterSha</span>
                  <span className="truncate" title={fileDiff.afterSha}>
                    {shortDigest(fileDiff.afterSha)}
                  </span>
                  {fileDiff.afterRegistryFreeSha && (
                    <>
                      <span>regFreeSha</span>
                      <span className="truncate" title={fileDiff.afterRegistryFreeSha}>
                        {shortDigest(fileDiff.afterRegistryFreeSha)}
                      </span>
                    </>
                  )}
                  <span>backup</span>
                  <span className="truncate" title={fileDiff.backup}>
                    {fileDiff.backup || '—'}
                  </span>
                </div>
              </Card>
            ))}
          </div>
        )}
      </div>

      {undoResult && (
        <Callout tone="success" role="status" title="撤销已执行" compact>
          <div className="space-y-0.5 text-micro text-fg-secondary">
            {changes.length > 0 && <div>已撤销 {changes.length} 项设置变更</div>}
            <div>已恢复文件：{undoResult.restored.join(', ') || '无'}</div>
            {undoResult.revoked && undoResult.revoked.length > 0 && (
              <div>已吊销会话/令牌：{undoResult.revoked.join(', ')}</div>
            )}
            {undoResult.settingsKept && undoResult.settingsKept.length > 0 && (
              <div>保留未回滚设置：{undoResult.settingsKept.join(', ')}</div>
            )}
          </div>
        </Callout>
      )}

      <div className="border-t border-hairline pt-3">
        {tokenRotation ? (
          <Callout tone="warn" compact>
            控制台令牌轮换属于不可逆凭据吊销，不能通过审计撤销恢复旧令牌。
          </Callout>
        ) : (
          <div className="flex items-center justify-between gap-2">
            <span className="text-micro text-fg-muted">
              {changes.length > 0
                ? '校验当前设置版本后恢复变更前的值'
                : entry.files.length > 0
                  ? '基于修改前备份文件恢复内容并校验哈希'
                  : '没有可撤销的设置变更或文件快照'}
            </span>
            <Button
              size="sm"
              variant="danger"
              disabled={undoing || !canUndoAuditEntry(entry)}
              onClick={() => requestUndo(entry)}
            >
              <RotateCcw className="h-3.5 w-3.5" />
              {undoing ? '撤销中…' : '撤销该变更'}
            </Button>
          </div>
        )}
      </div>
    </div>
  );
};
