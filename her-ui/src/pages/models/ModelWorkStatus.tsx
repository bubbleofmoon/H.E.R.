import type { DetailedModelsResponse, WorkCoverage } from '../../api/config';

const format = new Intl.NumberFormat('zh-CN');
const policies: Record<WorkCoverage['sharing'], string> = {
  eligible: '允许合并准备与 Digest。还需核对会话许可、原文范围、目标和剩余预算。',
  scheduledOnly: '仅由计划 Digest 发起长期提取。准备检查点时不会主动开展长期提取。',
  learningDisabled: '长期提取已关闭。',
  digestDisabled: 'Digest 已关闭。',
  digestPaused: 'Digest 调度已暂停。',
  digestBudget: 'Digest 预算不足。',
  summariesDisabled: '会话摘要已关闭。',
  preparationDisabled: '后台准备已关闭。',
  exclusive: '模型资源为独占模式，已跳过后台准备。',
  preparationBudget: '后台准备预算不足。',
  customPrompt: '自定义 Digest 指令需要单独处理。',
  unavailable: '当前合并策略不可用。',
};

const outcomes: Record<NonNullable<WorkCoverage['lastPreparation']>, string> = {
  shared: '同一次请求用于检查点和 Digest',
  separate: '单独准备检查点',
  temporary: '临时会话只准备检查点',
  learningDisabled: '当时未启用长期提取',
  digestDisabled: '当时未启用 Digest',
  scheduledOnly: '长期提取由计划任务负责',
  digestPaused: '当时已暂停 Digest',
  digestBudget: 'Digest 预算不足',
  customPrompt: '自定义指令需要分开处理',
  noOverlap: '没有可共用的原文',
  failed: '准备失败',
  cancelled: '已取消',
};

function count(value: number | null | undefined) {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0
    ? format.format(value) : '未知';
}

function seconds(milliseconds: number) {
  return Number.isSafeInteger(milliseconds) && milliseconds > 0
    ? format.format(milliseconds / 1000) + ' 秒' : '未知';
}

export function ModelWorkStatus({ models }: { models: DetailedModelsResponse | null }) {
  if (!models) return null;
  const limits = models.turnLimits;
  const work = models.workCoverage;
  const source = limits?.chatSource === 'file' ? '配置文件' : limits?.chatSource === 'default' ? '默认' : '来源未知';
  return (
    <div className="mb-3 grid gap-3 text-compact md:grid-cols-2">
      <section className="space-y-1 rounded-md border border-hairline p-3">
        <h3 className="font-semibold text-fg">当前生效的回合时限</h3>
        {limits ? (
          <>
            <p>普通聊天和管理员模式 · {seconds(limits.chatSeconds * 1000)}（{source}）</p>
            <p>模拟模式 · 硬时限 {seconds(limits.mimicHardCapMs)} · 最长 {seconds(limits.mimicCeilingMs)}</p>
          </>
        ) : <p className="text-fg-muted">未能读取回合时限。</p>}
      </section>
      <section className="space-y-1 rounded-md border border-hairline p-3">
        <h3 className="font-semibold text-fg">检查点与长期提取</h3>
        {work ? (
          <>
            <p>{policies[work.sharing] ?? policies.unavailable}</p>
            <p>最近一次准备 · {(work.lastPreparation && outcomes[work.lastPreparation]) || '暂无已核验结果'}</p>
            {work.digest ? (
              <p>已核验原文 {count(work.digest.originals)} · 回复 {count(work.digest.replies)} · 缺口 {count(work.digest.gaps)}</p>
            ) : <p className="text-fg-muted">暂无可核验的 Digest 覆盖记录。</p>}
            <p>待确认结果 {count(work.pendingPackets)}</p>
            {work.joint ? (
              <p>合并请求 {count(work.joint.submitted)} · 尚未核验 Digest 覆盖 {count(work.joint.withoutVerifiedDigest)}</p>
            ) : <p className="text-fg-muted">暂无可核对的合并请求记录。</p>}
          </>
        ) : <p className="text-fg-muted">未能读取提取记录。</p>}
      </section>
    </div>
  );
}
