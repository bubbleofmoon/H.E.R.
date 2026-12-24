import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { markSessionChanged } from '../../api/client';
import { ConfirmModal } from '../../components/Primitives';
import { ConsoleProvider } from '../../stores/consoleStore';
import { PersonaSuggestionsTab } from './PersonaSuggestionsTab';

const suggestion = {
  id: 's1', personaId: 'p1', personaName: '小汐', part: 'notes', reason: 'fixture',
  proposedText: '夜聊', evidenceMessageIds: [], createdAt: 1, mode: 'manual',
  status: 'approved', applicationId: 'app1', applicationOrigin: 'manual',
  undoState: 'eligible', appliedVersion: 9, previousActiveVersion: 3, currentVersion: 9,
};
const persona = {
  id: 'p1', name: '小汐', activeVersion: 9, editMode: 'auto',
  autoRules: { parts: ['notes'], perWeek: 3, monthlyDriftPause: true, notify: true },
  autoPaused: null, weeklyUsed: 1, monthlyDriftPercent: 4,
};
const settled = { ...suggestion, status: 'reverted', restoredVersion: 3, undoState: 'settled', currentVersion: 11 };
const receipt = {
  ok: true, id: 's1', personaId: 'p1', personaName: '小汐', activeVersion: 11,
  restoredVersion: 3, suggestion: settled,
};
function deferred() {
  let resolve!: (r: Response) => void;
  const promise = new Promise<Response>(done => { resolve = done; });
  return { promise, resolve };
}

async function mount(suggestions: object[] = [suggestion], first?: Promise<Response>) {
  window.history.replaceState(null, '', '/persona');
  const list = vi.fn(async () => Response.json({
    ok: true, autoPaused: {}, suggestions, personas: [persona, { ...persona, id: 'p2', name: '同伴' }],
  }));
  const undo = vi.fn<(body: unknown) => Promise<Response>>(async () => Response.json(receipt));
  if (first) list.mockReturnValueOnce(first);
  const recover = vi.fn<(body: unknown) => Promise<Response>>(async () =>
    Response.json({ ok: true, id: 's1', status: 'applied' }));
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    if (input === '/api/personas/suggestions') return list();
    if (input === '/api/personas/suggestions/undo') return undo(JSON.parse(String(init?.body)));
    if (input === '/api/personas/suggestions/recover') return recover(JSON.parse(String(init?.body)));
    return Response.json({
      ok: true, passwordSet: true, authenticated: true, authKind: 'browser',
      settings: [], conversations: [], pending: [], state: 'ready',
    });
  }));
  render(<ConsoleProvider><PersonaSuggestionsTab /><ConfirmModal /></ConsoleProvider>);
  await screen.findByText('夜聊');
  return { list, undo, recover };
}

function confirm(label = '撤销') {
  fireEvent.click(screen.getByRole('button', { name: label }));
  const button = screen.getByRole('button', { name: '一键撤销' });
  fireEvent.click(button);
  return button;
}

afterEach(() => { vi.unstubAllGlobals(); });

it('shows exact status filters and distinct automatic origins without guessing eligibility', async () => {
  const auto = { ...suggestion, status: 'applied', applicationOrigin: 'auto', proposedText: '自动提案',
    id: 's2', undoState: 'unavailable', undoReason: 'previous persona name is already in use' };
  await mount([suggestion, auto, { ...auto, id: 's3', proposedText: '收窄提案', applicationOrigin: 'narrowed', undoState: undefined }]);
  const filter = screen.getByLabelText('按状态筛选');
  fireEvent.change(filter, { target: { value: 'applied' } });
  expect(screen.queryByText('夜聊')).not.toBeInTheDocument();
  expect(screen.getByText('自动应用')).toBeVisible();
  expect(screen.getByText('收窄后自动应用')).toBeVisible();
  expect(screen.getByText(/名称已被占用/)).toBeVisible();
  expect(screen.getByText(/撤销资格未知/)).toBeVisible();
  expect(screen.queryByRole('button', { name: '撤销' })).not.toBeInTheDocument();
  fireEvent.change(filter, { target: { value: 'approved' } });
  expect(screen.getByText('人工批准')).toBeVisible();
  expect(screen.queryByText('自动提案')).not.toBeInTheDocument();
});

it('confirms exact versions once and separates historical restore from a later activation', async () => {
  const { list, undo } = await mount();
  const limit = screen.getByLabelText('每周自动次数上限');
  fireEvent.change(limit, { target: { value: '8' } });
  list.mockResolvedValueOnce(Response.json({ ok: true, suggestions: [settled], personas: [{ ...persona, activeVersion: 11 }] }));
  const held = deferred();
  undo.mockReturnValueOnce(held.promise);
  fireEvent.click(screen.getByRole('button', { name: '撤销' }));
  expect(screen.getByRole('dialog')).toHaveTextContent(/小汐.*p1.*v9.*v3/);
  const button = screen.getByRole('button', { name: '一键撤销' });
  fireEvent.click(button);
  fireEvent.click(button);
  await act(async () => held.resolve(Response.json(receipt)));
  expect(undo).toHaveBeenCalledTimes(1);
  expect(undo).toHaveBeenCalledWith({ id: 's1', applicationId: 'app1' });
  expect(screen.getAllByText(/恢复至 v3.*当前生效 v11/).length).toBeGreaterThan(0);
  expect(limit).toHaveValue(8);
});

it('recovers a lost reply with the same application after the Persona was deleted', async () => {
  const { list, undo } = await mount();
  undo.mockRejectedValueOnce(new TypeError('reply lost'));
  list.mockResolvedValueOnce(Response.json({
    ok: true, suggestions: [{ ...suggestion, currentVersion: 3, undoState: 'uncertain' }], personas: [persona],
  }));
  confirm();
  await screen.findByText(/回复.*未知/);
  const deleted = { ...settled, currentVersion: null };
  list.mockResolvedValueOnce(Response.json({ ok: true, suggestions: [deleted], personas: [] }));
  undo.mockResolvedValueOnce(Response.json({ ...receipt, activeVersion: null, suggestion: deleted }));
  await screen.findByRole('button', { name: '核实撤销' });
  confirm('核实撤销');
  await waitFor(() => expect(screen.getAllByText(/恢复至 v3.*当前没有生效版本/).length).toBeGreaterThan(0));
  expect(undo.mock.calls[0]).toEqual(undo.mock.calls[1]);
});

it.each([[409, /拒绝/], [503, /发布.*确认/], [200, /撤销已确认.*刷新失败.*当前版本未知/]] as const)(
  'distinguishes a competing tab, uncertain publication or a failed current read (%i)', async (status, message) => {
    const { undo, list } = await mount();
    if (status === 200) list.mockRejectedValueOnce(new Error('offline'));
    else undo.mockResolvedValueOnce(Response.json({ ok: false, error: 'fixture' }, { status }));
    confirm();
    await screen.findByText(message);
    expect(undo).toHaveBeenCalledTimes(1);
  },
);

it.each(['session', 'selection'])('drops late results after changing %s', async change => {
  const { undo, list } = await mount();
  const held = deferred();
  undo.mockReturnValueOnce(held.promise);
  confirm();
  await waitFor(() => expect(undo).toHaveBeenCalledTimes(1));
  if (change === 'session') markSessionChanged();
  else fireEvent.change(screen.getByLabelText('按人设筛选'), { target: { value: 'p2' } });
  await act(async () => held.resolve(Response.json(receipt)));
  expect(list).toHaveBeenCalledTimes(1);
  expect(screen.queryByText(/恢复至 v3/)).not.toBeInTheDocument();
});

it('uses a newer read if a different tab activates another version between Undo and refresh', async () => {
  const { list } = await mount();
  list.mockResolvedValueOnce(Response.json({
    ok: true, personas: [{ ...persona, activeVersion: 12 }], suggestions: [{ ...settled, currentVersion: 12 }],
  }));
  confirm();
  await screen.findByText(/当前生效 v12/);
  expect(screen.queryByText(/当前生效 v11/)).not.toBeInTheDocument();
});

it('recovers the exact settled application from a fresh read after losing the reply', async () => {
  const { list, undo } = await mount();
  undo.mockRejectedValueOnce(new TypeError('lost'));
  list.mockResolvedValueOnce(Response.json({ ok: true, personas: [persona], suggestions: [settled] }));
  confirm();
  await screen.findByText(/恢复至 v3.*当前生效 v11/);
  expect(screen.queryByText(/回复.*未知/)).not.toBeInTheDocument();
  expect(screen.queryByRole('button', { name: '撤销' })).not.toBeInTheDocument();
});

it('does not treat another application or a coincidental version as confirmation', async () => {
  const { list, undo } = await mount();
  undo.mockResolvedValueOnce(Response.json({ ...receipt, suggestion: { ...settled, applicationId: 'other' } }));
  list.mockResolvedValueOnce(Response.json({ ok: true, personas: [persona],
    suggestions: [{ ...suggestion, currentVersion: 3, undoState: 'unknown' }] }));
  confirm();
  await screen.findByText(/结果未知/);
  expect(screen.queryByText(/恢复至 v3/)).not.toBeInTheDocument();
});

it('ignores a delayed list if the user switches the selection before it arrives', async () => {
  const { list } = await mount();
  const held = deferred();
  list.mockReturnValueOnce(held.promise);
  fireEvent.click(screen.getByRole('button', { name: '刷新' }));
  await waitFor(() => expect(list).toHaveBeenCalledTimes(2));
  fireEvent.change(screen.getByLabelText('按人设筛选'), { target: { value: 'p2' } });
  await act(async () => held.resolve(Response.json({ ok: true, personas: [persona], suggestions: [settled] })));
  expect(screen.getByLabelText('按人设筛选')).toHaveValue('p2');
  expect(screen.queryByText(/恢复至 v3/)).not.toBeInTheDocument();
});

it('offers Undo on a verified automatic application and clears an outdated refusal after refresh', async () => {
  const { undo, list } = await mount([{ ...suggestion, status: 'applied', applicationOrigin: 'auto' }]);
  undo.mockResolvedValueOnce(Response.json({ ok: false }, { status: 409 }));
  confirm();
  await screen.findByText(/被拒绝/);
  list.mockResolvedValueOnce(Response.json({ ok: true, personas: [persona], suggestions: [settled] }));
  fireEvent.click(screen.getByRole('button', { name: '刷新' }));
  await screen.findByText(/恢复至 v3/);
  expect(screen.queryByText(/被拒绝/)).not.toBeInTheDocument();
});

it('filters revert-failed exactly and does not treat a reverted check rollback as owner Undo', async () => {
  const auto = {
    ...suggestion, id: 's2', proposedText: '自动提案', status: 'applied',
    applicationOrigin: 'auto', undoState: 'unavailable',
    undoReason: 'previous persona name is already in use',
  };
  const checkRollback = {
    ...auto, id: 's3', proposedText: '检查回退', status: 'reverted',
    resolvedBy: 'faithfulness', undoState: undefined,
  };
  const revertFailed = {
    ...auto, id: 's4', proposedText: '回退失败提案', status: 'revert-failed',
    resolvedBy: 'faithfulness', undoState: undefined,
  };
  await mount([suggestion, auto, checkRollback, revertFailed]);
  const filter = screen.getByLabelText('按状态筛选');

  fireEvent.change(filter, { target: { value: 'revert-failed' } });
  expect(screen.getByText('回退失败提案')).toBeVisible();
  expect(screen.getAllByText('校验未通过，回滚失败').length).toBeGreaterThan(0);
  expect(screen.queryByText('检查回退')).not.toBeInTheDocument();
  expect(screen.queryByText('自动提案')).not.toBeInTheDocument();
  expect(screen.queryByText(/撤销资格未知/)).not.toBeInTheDocument();

  fireEvent.change(filter, { target: { value: 'reverted' } });
  expect(screen.getByText('检查回退')).toBeVisible();
  expect(screen.queryByText('回退失败提案')).not.toBeInTheDocument();
  expect(screen.queryByText('自动提案')).not.toBeInTheDocument();
  expect(screen.queryByText(/撤销资格未知/)).not.toBeInTheDocument();
  expect(screen.queryByRole('button', { name: '撤销' })).not.toBeInTheDocument();
  expect(screen.queryByRole('button', { name: '核实撤销' })).not.toBeInTheDocument();
});

it('shows unknown versions in selector and active badge and keeps failed check rollbacks out of unknown eligibility after a failed read', async () => {
  const checkRollback = {
    ...suggestion, id: 's3', proposedText: '检查回退', status: 'reverted',
    applicationOrigin: 'auto', resolvedBy: 'faithfulness', undoState: undefined,
  };
  const { list } = await mount([suggestion, checkRollback]);

  list.mockRejectedValueOnce(new Error('offline'));
  confirm();
  await screen.findByText(/撤销已确认.*刷新失败.*当前版本未知/);

  expect(screen.getByRole('option', { name: '小汐 (版本未知)' })).toBeInTheDocument();
  expect(screen.getByRole('option', { name: '同伴 (版本未知)' })).toBeInTheDocument();
  expect(screen.getByText('版本未知')).toBeVisible();

  fireEvent.change(screen.getByLabelText('按状态筛选'), { target: { value: 'reverted' } });
  expect(screen.getByText('检查回退')).toBeVisible();
  expect(screen.queryByText(/撤销资格未知/)).not.toBeInTheDocument();
});

it('does not lose the first list when a status change would cancel the only request', async () => {
  const first = deferred();
  const ready = mount([suggestion], first.promise);
  const filter = await screen.findByLabelText('按状态筛选');
  expect(filter).toBeDisabled();
  await act(async () => first.resolve(Response.json({ ok: true, suggestions: [suggestion], personas: [persona] })));
  await ready;
  expect(filter).toBeEnabled();
});

it('does not claim a reversal when the ledger does not confirm it', async () => {
  await mount([{ ...settled, resolvedBy: 'undo', undoState: 'unknown', undoReason: '撤销记录与账本不一致' }]);
  expect(screen.getByText('撤销未核实')).toBeVisible();
  expect(screen.getByText(/撤销记录与账本不一致/)).toBeVisible();
  expect(screen.queryByText('已撤销')).not.toBeInTheDocument();
});

const interrupted = {
  ...suggestion, status: 'verifying', mode: 'auto', recoveryId: 'digest-1',
  applicationId: undefined, applicationOrigin: undefined, undoState: undefined,
};

it('recovers the exact automatic decision once and offers Undo only on a verified refresh', async () => {
  const { list, recover } = await mount([interrupted, { ...interrupted, id: 's2', recoveryId: '', proposedText: '旧建议' }]);
  const limit = screen.getByLabelText('每周自动次数上限');
  fireEvent.change(limit, { target: { value: '8' } });
  const held = deferred();
  recover.mockReturnValueOnce(held.promise);
  const after = { ...suggestion, status: 'applied', applicationOrigin: 'narrowed' };
  list.mockResolvedValueOnce(Response.json({ ok: true, suggestions: [after], personas: [persona] }));
  fireEvent.click(screen.getByRole('button', { name: '核对自动应用' }));
  expect(screen.getByRole('dialog')).toHaveTextContent(/小汐.*人工审核/);
  expect(screen.queryByRole('button', { name: '撤销' })).not.toBeInTheDocument();
  const button = screen.getByRole('button', { name: '确认核对' });
  fireEvent.click(button);
  fireEvent.click(button);
  await act(async () => held.resolve(Response.json({ ok: true, id: 's1', status: 'applied' })));
  expect(await screen.findByRole('button', { name: '撤销' })).toBeVisible();
  expect(recover).toHaveBeenCalledTimes(1);
  expect(recover).toHaveBeenCalledWith({ id: 's1', recoveryId: 'digest-1' });
  expect(screen.getByText(/已核实自动应用/)).toBeVisible();
  expect(limit).toHaveValue(8);
});

it('distinguishes a recovered failed evaluation from an owner Undo', async () => {
  const { list, recover } = await mount([interrupted]);
  recover.mockResolvedValueOnce(Response.json({ ok: true, id: 's1', status: 'reverted' }));
  const after = { ...interrupted, status: 'reverted', resolvedBy: 'faithfulness', recoveryId: undefined };
  list.mockResolvedValueOnce(Response.json({ ok: true, suggestions: [after], personas: [persona] }));
  fireEvent.click(screen.getByRole('button', { name: '核对自动应用' }));
  fireEvent.click(screen.getByRole('button', { name: '确认核对' }));
  expect(await screen.findByText(/校验未通过，候选版本未启用/)).toBeVisible();
  expect(screen.queryByRole('button', { name: '撤销' })).not.toBeInTheDocument();
});

it('withholds automatic Undo after recovery when the new list is unreadable', async () => {
  const { list } = await mount([interrupted]);
  list.mockRejectedValueOnce(new Error('offline'));
  fireEvent.click(screen.getByRole('button', { name: '核对自动应用' }));
  fireEvent.click(screen.getByRole('button', { name: '确认核对' }));
  await screen.findByText(/已核实自动应用.*刷新失败/);
  expect(screen.queryByRole('button', { name: '撤销' })).not.toBeInTheDocument();
});
