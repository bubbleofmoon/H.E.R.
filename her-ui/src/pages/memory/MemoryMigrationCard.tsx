import React, { useCallback, useEffect, useId, useRef, useState, useSyncExternalStore } from 'react';
import { HardDriveDownload, Play, RefreshCw } from 'lucide-react';
import {
  MemoryMigrationStatusResponse,
  MigrationPhaseState,
  MigrationStatus,
  fetchMemoryMigration,
  isMemoryMigrationRunning,
  runMemoryMigration,
  subscribeMemoryMigrationRunning,
} from '../../api/memoryCards';
import { SkeletonLines } from '../../components/ConsoleWidgets';
import {
  Badge,
  BadgeTone,
  Button,
  Callout,
  Card,
  CardHeader,
  TextInput,
} from '../../components/Primitives';
import { useConsole } from '../../stores/consoleStore';
import { formatDateTimeMs, formatErrorMessage } from '../../utils/format';

const PHASE_DEFS: {
  field: keyof Pick<MigrationStatus, 'provenance' | 'embeddings' | 'initialCards'>;
  label: string;
}[] = [
  { field: 'provenance', label: '来源标注回填' },
  { field: 'embeddings', label: '向量索引构建' },
  { field: 'initialCards', label: '初始印象卡生成' },
];

function overallBadge(
  data: MemoryMigrationStatusResponse | null,
): { label: string; tone: BadgeTone } {
  if (!data) {
    return { label: '加载中', tone: 'neutral' };
  }
  if (!data.dbExists) {
    return { label: '未创建记忆库', tone: 'neutral' };
  }
  if (data.status.complete) {
    return { label: '已完成', tone: 'success' };
  }
  const phases = [
    data.status.provenance,
    data.status.embeddings,
    data.status.initialCards,
  ];
  if (phases.some((p) => p.status === 'in_progress')) {
    return { label: '迁移中', tone: 'accent' };
  }
  return { label: '待迁移', tone: 'warn' };
}

function phaseBadge(status: MigrationPhaseState['status']): { label: string; tone: BadgeTone } {
  switch (status) {
    case 'pending':
      return { label: '待执行', tone: 'neutral' };
    case 'in_progress':
      return { label: '进行中', tone: 'accent' };
    case 'completed':
      return { label: '已完成', tone: 'success' };
    case 'skipped_unavailable':
      return { label: '模型不可用已跳过', tone: 'warn' };
    default:
      return { label: status || '未知', tone: 'neutral' };
  }
}

export const MemoryMigrationCard: React.FC = () => {
  const { pushToast } = useConsole();
  const maxStepsId = useId();

  const [data, setData] = useState<MemoryMigrationStatusResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const running = useSyncExternalStore(
    subscribeMemoryMigrationRunning,
    isMemoryMigrationRunning,
    () => false,
  );
  const [error, setError] = useState<string | null>(null);
  const [maxStepsInput, setMaxStepsInput] = useState('');

  const mountedRef = useRef(true);
  const genRef = useRef(0);
  const prevRunningRef = useRef(running);
  const ownedRunRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadStatus = useCallback(async () => {
    const gen = ++genRef.current;
    setLoading(true);
    setError(null);
    try {
      const res = await fetchMemoryMigration();
      if (!mountedRef.current || gen !== genRef.current) return;
      setData(res);
    } catch (err) {
      if (!mountedRef.current || gen !== genRef.current) return;
      setError(formatErrorMessage(err, '读取记忆迁移状态失败'));
    } finally {
      if (mountedRef.current && gen === genRef.current) {
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadStatus();
      }
    });
    return () => {
      cancelled = true;
    };
  }, [loadStatus]);

  useEffect(() => {
    const wasRunning = prevRunningRef.current;
    prevRunningRef.current = running;
    if (wasRunning && !running && !ownedRunRef.current) {
      void loadStatus();
    }
  }, [running, loadStatus]);

  const handleRun = async () => {
    if (loading || running || !data?.dbExists) return;
    const trimmed = maxStepsInput.trim();
    let parsedMaxSteps: number | undefined;
    if (trimmed !== '') {
      const num = Number(trimmed);
      if (!/^\d+$/.test(trimmed) || !Number.isSafeInteger(num) || num <= 0) {
        pushToast('单次最大步数必须为正整数', 'warn');
        return;
      }
      parsedMaxSteps = num;
    }

    const gen = ++genRef.current;
    ownedRunRef.current = true;
    try {
      const res = await runMemoryMigration(parsedMaxSteps);
      if (!mountedRef.current || gen !== genRef.current) return;
      setData((prev) => ({
        ok: true,
        dbExists: prev?.dbExists ?? true,
        status: res.status,
      }));
      setError(null);
      pushToast(
        res.status.complete ? '记忆迁移已完成' : '已执行记忆迁移批次',
        'success',
      );
    } catch (err) {
      if (!mountedRef.current || gen !== genRef.current) return;
      pushToast(formatErrorMessage(err, '执行记忆迁移失败'), 'danger');
    } finally {
      ownedRunRef.current = false;
    }
  };

  const overall = overallBadge(data);

  return (
    <Card>
      <CardHeader
        title={
          <span className="flex items-center gap-2">
            <HardDriveDownload className="h-4 w-4 text-accent-fg" aria-hidden={true} />
            <span>旧版记忆迁移</span>
            <Badge tone={overall.tone}>{overall.label}</Badge>
          </span>
        }
        subtitle="分阶段回填溯源标注、向量索引与初始印象卡；幂等可断点续跑。"
        actions={
          <Button
            size="sm"
            variant="secondary"
            disabled={loading || running}
            onClick={() => void loadStatus()}
          >
            <RefreshCw
              className={`h-3.5 w-3.5 ${loading ? 'animate-spin' : ''}`}
              aria-hidden={true}
            />
            刷新迁移状态
          </Button>
        }
      />
      <div className="space-y-3 p-4 text-compact">
        {error && (
          <Callout tone="danger" role="alert" compact>
            {error}
          </Callout>
        )}

        {loading && !data ? (
          <SkeletonLines lines={3} />
        ) : (
          data && (
            <>
              <div className="space-y-2">
                {PHASE_DEFS.map(({ field, label }) => {
                  const phase: MigrationPhaseState = data.status[field];
                  const badge = phaseBadge(phase.status);
                  return (
                    <div
                      key={field}
                      className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-hairline px-3 py-2"
                    >
                      <div className="flex items-center gap-2">
                        <span className="font-medium text-fg">{label}</span>
                        <Badge tone={badge.tone}>{badge.label}</Badge>
                      </div>
                      <div className="flex flex-wrap items-center gap-3 text-micro tabular-nums text-fg-muted">
                        <span>进度 ID #{phase.lastId}</span>
                        <span>
                          {phase.updatedAt > 0 ? formatDateTimeMs(phase.updatedAt) : '—'}
                        </span>
                      </div>
                    </div>
                  );
                })}
              </div>

              {data.status.backupPath && (
                <div className="rounded-md border border-hairline bg-subtle/40 px-3 py-2 text-micro text-fg-secondary">
                  <span className="font-medium">迁移前备份：</span>
                  <span className="font-mono break-all text-fg">
                    {data.status.backupPath}
                  </span>
                </div>
              )}

              <div className="flex flex-wrap items-end justify-between gap-2 border-t border-hairline pt-3">
                <div className="min-w-[180px] flex-1 space-y-1">
                  <label
                    htmlFor={maxStepsId}
                    className="block text-micro text-fg-secondary"
                  >
                    单次最大步数（可选）
                  </label>
                  <TextInput
                    id={maxStepsId}
                    type="text"
                    inputMode="numeric"
                    controlSize="sm"
                    value={maxStepsInput}
                    onChange={(e) => setMaxStepsInput(e.target.value)}
                    placeholder="留空执行至完成"
                    className="tabular-nums"
                  />
                </div>
                <Button
                  size="sm"
                  variant="primary"
                  disabled={loading || running || !data.dbExists}
                  onClick={() => void handleRun()}
                >
                  <Play className="h-3.5 w-3.5" aria-hidden={true} />
                  {running ? '迁移执行中…' : '执行记忆迁移'}
                </Button>
              </div>
            </>
          )
        )}
      </div>
    </Card>
  );
};
