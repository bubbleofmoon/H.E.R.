import { useEffect, useId, useLayoutEffect, useRef, useState, useSyncExternalStore } from 'react';
import { ApiRequestError, apiRequest, sessionRevisionNow, subscribeSession } from '../api/client';
import { Button, containTab } from './Primitives';
import { RetainedTimeline } from './RetainedTimeline';

interface TurnRow {
  turnId: string;
  code: string;
  conversation: string;
  engine: string;
  state: string;
}

interface TurnPage {
  turns: TurnRow[];
  nextBefore: string | null;
}

type Phase = 'loading' | 'ready' | 'error' | 'invalid';

function readPage(body: unknown, conversation: string, before: string | null, previous: TurnRow[]): TurnPage {
  const page = body as Record<string, unknown>;
  if (!page || page.ok !== true || page.conversation !== conversation || page.before !== before ||
      !Array.isArray(page.turns)) throw new Error('Invalid conversation page');
  const seen = new Set(previous.map(row => row.turnId));
  for (const row of page.turns) {
    if (row?.conversation !== conversation || typeof row.turnId !== 'string' || !row.turnId ||
        typeof row.engine !== 'string' || typeof row.state !== 'string' || typeof row.code !== 'string' ||
        seen.has(row.turnId)) throw new Error('Invalid retained turn');
    seen.add(row.turnId);
  }
  const cursor = page.nextBefore;
  if (cursor !== null && (typeof cursor !== 'string' || cursor !== page.turns.at(-1)?.turnId)) {
    throw new Error('Invalid turn cursor');
  }
  return { turns: previous.concat(page.turns), nextBefore: cursor };
}

const empty: TurnPage = { turns: [], nextBefore: null };

function RetainedTurnList({ conversation, onOpenTurn }: {
  conversation: string;
  onOpenTurn: (turnId: string, button: HTMLButtonElement) => void;
}) {
  const [page, setPage] = useState<TurnPage>(empty);
  const [phase, setPhase] = useState<Phase>('loading');
  const [request, setRequest] = useState({ previous: empty });

  function load(previous: TurnPage) {
    setPhase('loading');
    setPage(previous);
    setRequest({ previous });
  }

  useEffect(() => {
    let current = true;
    const { previous } = request;
    const params = new URLSearchParams({ conversation, limit: '20' });
    if (previous.nextBefore) params.set('before', previous.nextBefore);
    apiRequest<unknown>(`/api/inspector/conversations?${params}`)
      .then(body => {
        if (!current) return;
        setPage(readPage(body, conversation, previous.nextBefore, previous.turns));
        setPhase('ready');
      })
      .catch(error => {
        if (!current) return;
        setPhase(previous.nextBefore && error instanceof ApiRequestError && error.status === 400 ? 'invalid' : 'error');
      });
    return () => { current = false; };
  }, [conversation, request]);

  return (
    <section aria-label="轮次列表" className="space-y-3 text-compact">
      {page.turns.length > 0 && (
        <ul className="space-y-2">
          {page.turns.map(turn => (
            <li key={turn.turnId} data-turn-id={turn.turnId} className="border-b border-hairline pb-2">
              <button
                type="button"
                className="block w-full break-all text-left font-mono underline underline-offset-2"
                onClick={event => onOpenTurn(turn.turnId, event.currentTarget)}
              >
                {turn.turnId}
              </button>
              <div className="text-micro text-fg-muted">{turn.code} · {turn.engine} · {turn.state}</div>
            </li>
          ))}
        </ul>
      )}
      {phase === 'loading' && <p role="status">{page.nextBefore ? '正在加载更早轮次…' : '正在加载已保留轮次…'}</p>}
      {phase === 'ready' && !page.turns.length && <p role="status">此对话暂无已保留轮次。</p>}
      {phase === 'ready' && page.nextBefore && <Button onClick={() => load(page)}>加载更早轮次</Button>}
      {phase === 'error' && <div role="alert">轮次读取失败。 <Button onClick={() => load(page)}>重试</Button></div>}
      {phase === 'invalid' && <div role="alert">游标已失效，请刷新列表。 <Button onClick={() => load(empty)}>刷新列表</Button></div>}
    </section>
  );
}

export interface TurnInspection {
  conversation: string;
  directId?: string;
  origin: HTMLElement;
}

export function InspectTurnButton({ turn, onOpen }: {
  turn: { key: string; turnId: string };
  onOpen: (target: TurnInspection) => void;
}) {
  const { key, turnId } = turn;
  if (typeof key !== 'string' || !key.trim() || typeof turnId !== 'string' || !turnId.trim()) return null;
  return (
    <Button
      size="sm"
      variant="ghost"
      aria-label={`检视轮次 ${turnId}`}
      onClick={event => onOpen({ conversation: key, directId: turnId, origin: event.currentTarget })}
    >
      检视轮次
    </Button>
  );
}

export function RetainedTurnDialog({ conversation, directId, origin, fallback, onReturn }: TurnInspection & {
  fallback: React.RefObject<HTMLElement | null>;
  onReturn: () => void;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const [session] = useState(sessionRevisionNow);
  const current = useSyncExternalStore(subscribeSession, sessionRevisionNow);
  const [selected, setTurnId] = useState<string | null>(null);
  const turnId = directId ?? selected;
  const turnButton = useRef<HTMLButtonElement | null>(null);
  const listScroll = useRef(0);
  const title = useId();

  function back() {
    if (selected !== null && session === current) setTurnId(null);
    else onReturn();
  }

  function openTimeline(nextTurnId: string, button: HTMLButtonElement) {
    const dialog = ref.current;
    if (dialog) listScroll.current = dialog.scrollTop;
    turnButton.current = button;
    setTurnId(nextTurnId);
  }

  useLayoutEffect(() => {
    const dialog = ref.current!;
    const section = fallback.current;
    dialog.showModal();
    dialog.querySelector('button')?.focus();
    return () => {
      dialog.close();
      const target = origin.isConnected ? origin : section;
      target?.focus({ preventScroll: true });
    };
  }, [origin, fallback]);

  useLayoutEffect(() => {
    const dialog = ref.current!;
    if (turnId !== null) {
      dialog.scrollTop = 0;
      dialog.querySelector('button')?.focus({ preventScroll: true });
      return;
    }
    const button = turnButton.current;
    if (!button?.isConnected) return;
    dialog.scrollTop = listScroll.current;
    button.focus({ preventScroll: true });
  }, [turnId]);

  return (
    <dialog
      ref={ref}
      aria-labelledby={title}
      className="m-auto max-h-4/5 w-full max-w-2xl overflow-y-auto overscroll-contain rounded-xl border border-strong bg-overlay p-4 text-fg shadow-overlay backdrop:bg-scrim"
      data-turn-inspection
      onClickCapture={event => {
        // A page or retry button can disappear immediately. Park focus on the persistent return action.
        if (event.target instanceof Element && event.target.closest('button')) {
          event.currentTarget.querySelector('button')?.focus({ preventScroll: true });
        }
      }}
      onCancel={event => { event.preventDefault(); back(); }}
      onKeyDown={event => {
        event.stopPropagation();
        containTab(event, event.currentTarget);
        if ((event.ctrlKey || event.metaKey) && ['s', 'k'].includes(event.key.toLowerCase())) event.preventDefault();
        if (event.key === 'Escape' && !event.nativeEvent.isComposing) {
          event.preventDefault();
          back();
        }
      }}
    >
      <div className="mb-3 flex items-center justify-between gap-2">
        <div>
          <h2 id={title} className="text-heading font-semibold">{turnId !== null ? '轮次时间线' : '已保留轮次'}</h2>
          <p className="break-all text-micro text-fg-muted">{conversation} · 只读{turnId === null && ' · 从新到旧'}</p>
        </div>
        <Button onClick={back}>{selected !== null && session === current ? '返回列表' : '返回'}</Button>
      </div>
      {session !== current
        ? <p role="alert">浏览器会话已变化，请返回后重新打开。</p>
        : (
          <>
            {directId === undefined && (
              <div hidden={turnId !== null}>
                <RetainedTurnList key={conversation} conversation={conversation} onOpenTurn={openTimeline} />
              </div>
            )}
            {turnId !== null && (
              <RetainedTimeline conversation={conversation} turnId={turnId} />
            )}
          </>
        )}
    </dialog>
  );
}
