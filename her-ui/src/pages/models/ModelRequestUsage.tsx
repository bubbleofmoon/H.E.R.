import type { ModelRequestEvidence } from '../../api/config';
import { Card, CardHeader } from '../../components/Primitives';

const number = new Intl.NumberFormat('zh-CN');

function amount(value: number | null | undefined) {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : null;
}

function shown(value: number | null | undefined) {
  const known = amount(value);
  return known === null ? '未知' : number.format(known);
}

function cost(value: number | null | undefined, symbol: string) {
  const known = amount(value);
  return known === null ? '费用未知' : '估算费用 ' + symbol + known.toFixed(4);
}

export function ModelRequestUsage({ evidence, symbol }: { evidence?: ModelRequestEvidence; symbol: string }) {
  const knownInput = amount(evidence?.knownInput);
  const cached = amount(evidence?.knownCachedInput);
  const reuse = knownInput && cached !== null && cached <= knownInput
    ? (cached / knownInput * 100).toFixed(1) + '%'
    : '未知';

  return (
    <Card className="space-y-2 p-4">
      <CardHeader title="模型请求与用量" />
      {evidence?.scope === 'retained' && (
        <p className="text-compact text-fg-secondary">仅统计账本中保留的请求。用量按已知数据汇总，Token 估算费用不含检索服务费。</p>
      )}
      {evidence ? (
        <dl className="grid gap-x-6 gap-y-2 text-compact sm:grid-cols-2">
          <div>
            <dt className="text-fg-muted">已测请求的输入复用率</dt>
            <dd className="font-medium tabular-nums text-fg">{reuse}</dd>
            <dd>已知缓存输入 {shown(cached)} / 对应输入 {shown(knownInput)}</dd>
            <dd>冷启动 {shown(evidence.coldStarts)} · 协议切换 {shown(evidence.protocolChanges)} · 前缀变更 {shown(evidence.modifiedPrefixes)}</dd>
          </div>
          <div>
            <dt className="text-fg-muted">用量（Token）</dt>
            <dd>请求 {shown(evidence.count)} · 输入 {shown(evidence.input)} · 输出 {shown(evidence.output)}（含推理 {shown(evidence.includedReasoning)}）</dd>
            <dd>
              缓存数据缺失 {shown(evidence.missingCache)} · 用量未知 {shown(evidence.unknownUsage)}
              {evidence.contradictoryUsage !== undefined && <>（其中数据冲突 {shown(evidence.contradictoryUsage)}）</>}
            </dd>
            <dd>{amount(evidence.estimatedCost) === null ? '估算费用未知' : cost(evidence.estimatedCost, symbol)}</dd>
          </div>
          {evidence.hostedSearch && (
            <div>
              <dt className="text-fg-muted">Native 检索</dt>
              <dd>已观察 {shown(evidence.hostedSearch.observed)} · 可能收费 {shown(evidence.hostedSearch.possibleCharge)}</dd>
            </div>
          )}
          {evidence.unadoptedPreparation && (
            <div>
              <dt className="text-fg-muted">后台检查点</dt>
              <dd>未采用准备 {shown(evidence.unadoptedPreparation.count)} · {cost(evidence.unadoptedPreparation.estimatedCost, symbol)}</dd>
            </div>
          )}
        </dl>
      ) : <p className="text-compact text-fg-secondary">当前账本没有可核对的请求用量和复用明细。</p>}
    </Card>
  );
}
