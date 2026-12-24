import { useEffect, useState, useSyncExternalStore } from 'react';
import { ApiRequestError, apiRequest, sessionRevisionNow, subscribeSession } from '../api/client';
import { Button } from './Primitives';

type Evidence = { seq: number; [key: string]: unknown };
type Turn = { turnId: string; code: string; conversation: string; engine: string; state: string };
type Timeline = { turn: Turn; ledger: unknown; events: Evidence[]; nextAfter: number; live: boolean };
type Target = { turnId: string; conversation: string };

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function sequence(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

function readTimeline(body: unknown, turnId: string, conversation: string, previous: Timeline | null) {
  const after = previous?.nextAfter ?? 0;
  if (!record(body) || body.ok !== true || body.conversation !== conversation || body.after !== after ||
      !record(body.turn) || body.turn.turnId !== turnId || body.turn.conversation !== conversation ||
      typeof body.turn.code !== 'string' || typeof body.turn.engine !== 'string' || typeof body.turn.state !== 'string' ||
      !Array.isArray(body.events) || typeof body.more !== 'boolean' || typeof body.live !== 'boolean' ||
      !sequence(body.nextAfter) || body.live !== ['begun', 'attempted', 'running'].includes(body.turn.state) ||
      (body.turn.engine === 'dsh' ? !record(body.ledger) || body.events.length !== 0 : body.ledger !== null)) {
    throw new Error('Invalid timeline');
  }
  let last = after;
  const events: Evidence[] = [];
  for (const value of body.events) {
    if (!record(value) || !sequence(value.seq) || value.seq <= last) throw new Error('Invalid timeline');
    last = value.seq;
    events.push(value as Evidence);
  }
  const nextAfter = body.nextAfter;
  if (nextAfter !== last || (body.more && events.length === 0)) throw new Error('Invalid timeline');
  const view: Timeline = {
    turn: { turnId, conversation, code: body.turn.code, engine: body.turn.engine, state: body.turn.state },
    ledger: body.ledger,
    events: previous ? previous.events.concat(events) : events,
    nextAfter,
    live: body.live,
  };
  return { view, more: body.more };
}

function failure(error: unknown): string {
  if (error instanceof ApiRequestError && error.status === 400) return '读取游标无效。';
  if (error instanceof ApiRequestError && error.status === 404) return '轮次不存在。';
  if (error instanceof Error && error.message === 'Invalid timeline') return '时间线数据无效。';
  return '时间线读取失败。';
}

function tokenCount(usage: Record<string, unknown>): number | null {
  const { state, total, tokens, input, output } = usage;
  if (state === 'contradictory' || state === 'unavailable') return null;
  if (typeof total === 'number' && Number.isFinite(total)) return total;
  if (state === 'partial') return null;
  if (
    typeof input === 'number' && Number.isFinite(input) &&
    typeof output === 'number' && Number.isFinite(output)
  ) {
    return input + output;
  }
  return typeof tokens === 'number' ? tokens : null;
}

function usageSummary(usage: Record<string, unknown>): string {
  const count = tokenCount(usage);
  const amount = typeof count === 'number' && Number.isFinite(count)
    ? `${count} tokens`
    : '用量未知';

  const { cost, currency, estimated } = usage;
  const price = typeof cost === 'number' && Number.isFinite(cost) &&
    typeof currency === 'string' && currency.length > 0
    ? `${estimated ? '≈ ' : ''}${cost.toPrecision(4)} ${currency}`
    : '费用未知';

  return `${amount} · ${price}`;
}

function TimelineEvent({ event }: { event: Evidence }) {
  const { payload, kind, at } = event;
  const usage = record(payload) ? payload.usage : null;
  const date = typeof at === 'number' ? new Date(at) : null;
  const heading = <>事件 #{event.seq}</>;
  return (
    <li className="break-all">
      <div className="flex flex-wrap gap-2 text-micro text-fg-muted">
        {typeof kind === 'string' && <strong>{kind}</strong>}
        {date && Number.isFinite(date.getTime()) && (
          <time dateTime={date.toISOString()}>{date.toLocaleString('zh-CN', { hour12: false })}</time>
        )}
        {record(usage) && <span>{usageSummary(usage)}</span>}
      </div>
      {payload == null ? <span>{heading}</span> : (
        <details>
          <summary className="cursor-pointer">{heading}</summary>
          <pre className="mt-1 whitespace-pre-wrap break-all rounded border border-hairline p-2 font-mono text-micro">{JSON.stringify(event, null, 2)}</pre>
        </details>
      )}
    </li>
  );
}

function Timeline({ turnId, conversation }: Target) {
  const [session] = useState(sessionRevisionNow);
  const current = useSyncExternalStore(subscribeSession, sessionRevisionNow);
  const changed = session !== current;
  const [view, setView] = useState<Timeline | null>(null);
  const [request, setRequest] = useState<{ previous: Timeline | null }>({ previous: null });
  const [reading, setReading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (changed) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let previous = request.previous;
    const read = async () => {
      if (cancelled || sessionRevisionNow() !== session) return;
      try {
        for (;;) {
          const params = new URLSearchParams({ turnId, conversation, after: String(previous?.nextAfter ?? 0) });
          const body = await apiRequest<unknown>(`/api/inspector/turn?${params}`);
          if (cancelled || sessionRevisionNow() !== session) return;
          const page = readTimeline(body, turnId, conversation, previous);
          previous = page.view;
          setView(page.view);
          if (page.more) {
            setReading(true);
            continue;
          }
          setError(null);
          setReading(false);
          if (page.view.live) timer = setTimeout(read, 2000);
          return;
        }
      } catch (reason) {
        if (cancelled || sessionRevisionNow() !== session) return;
        setError(failure(reason));
        setReading(false);
      }
    };
    void Promise.resolve().then(read);
    return () => {
      cancelled = true;
      if (timer !== undefined) clearTimeout(timer);
    };
  }, [changed, conversation, request, session, turnId]);

  function retry() {
    if (reading) return;
    setReading(true);
    setRequest({ previous: view });
  }

  const status = reading ? (view ? '正在继续读取证据…' : '正在加载时间线…')
    : error ? (view ? '读取中断，已保留上次结果。' : '')
    : view?.live ? '实时更新中' : '已读取全部已提交证据';

  return (
    <section aria-label="轮次时间线" className="space-y-3 text-compact">
      {changed ? (
        <p role="alert">浏览器会话已变化，请返回后重新打开。</p>
      ) : (
        <>
          {view && (
            <div className="border-b border-hairline pb-2">
              <div className="break-all font-mono">{view.turn.turnId}</div>
              <div className="text-micro text-fg-muted">{view.turn.code} · {view.turn.engine} · {view.turn.state} · {view.live ? '实时' : '停止更新'}</div>
            </div>
          )}
          <p role="status" className="text-micro text-fg-muted">{status}</p>
          {error && <div role="alert">{error} <Button disabled={reading} onClick={retry}>{reading ? '正在重试…' : '重试'}</Button></div>}
          {view && (
            <>
              {view.events.length === 0 && view.ledger === null ? (
                <p className="text-micro text-fg-muted">此轮次暂无已提交证据。</p>
              ) : (
                <ol className="space-y-2">
                  {view.events.map(event => <TimelineEvent key={event.seq} event={event} />)}
                </ol>
              )}
              {view.ledger !== null && (
                <details><summary className="cursor-pointer">旧版尝试与工具</summary>
                  <pre className="mt-1 whitespace-pre-wrap break-all rounded border border-hairline p-2 font-mono text-micro">{JSON.stringify(view.ledger, null, 2)}</pre>
                </details>
              )}
            </>
          )}
        </>
      )}
    </section>
  );
}

export function RetainedTimeline(props: Target) {
  return <Timeline key={`${props.conversation}\u0000${props.turnId}`} {...props} />;
}
