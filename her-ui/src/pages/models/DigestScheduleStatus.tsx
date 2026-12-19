import { useEffect, useState } from 'react';
import { fetchTasks, type TasksListResponse } from '../../api/system';
import { Callout } from '../../components/Primitives';

function describeTask(result: TasksListResponse, id: string, label: string): string {
  const task = result.tasks.find((item) => item.id === id);
  if (!task) return label + '状态不可用';
  if (task.running) return label + '运行中';
  if (!task.enabled) return label + '已暂停';
  if (!result.desired || result.desired.state === 'unknown') return label + '调度状态不可用';
  return label + (result.desired.wants.jobs ? '等待调度' : '受运行状态暂停');
}

export function DigestScheduleStatus({ revision }: { revision: number }) {
  const [data, setData] = useState<{ revision: number; result: TasksListResponse | null }>();
  useEffect(() => {
    let current = true;
    void fetchTasks().then((result) => {
      if (current) setData({ revision, result: result.ok && Array.isArray(result.tasks) ? result : null });
    }, () => {
      if (current) setData({ revision, result: null });
    });
    return () => { current = false; };
  }, [revision]);

  const result = data?.revision === revision ? data.result : null;
  return (
    <Callout compact className="mb-3" title="计划 Digest">
      {result ? (
        <ul className="flex flex-wrap gap-x-4">
          <li>{describeTask(result, 'memory-digest', '每日 Digest ')}</li>
          <li>{describeTask(result, 'memory-digest-check', 'Digest 检查 ')}</li>
        </ul>
      ) : data?.revision === revision ? '计划状态不可用。' : '正在读取计划状态。'}
    </Callout>
  );
}
