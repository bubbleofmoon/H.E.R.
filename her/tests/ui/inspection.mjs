import assert from 'node:assert/strict';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { GROUP_KEY } from './fixture.mjs';

export async function verifyBehaviorLinks(page, openBehavior) {
  const writes = [];
  const track = request => {
    const { pathname } = new URL(request.url());
    if (/^\/api\/(settings|mode|rules|role-mode)(?:\/|$)/.test(pathname)
        && ['POST', 'PUT', 'PATCH', 'DELETE'].includes(request.method())) {
      writes.push(`${request.method()} ${pathname}`);
    }
  };
  const trials = [
    { label: '全局规则集', path: '/rules', heading: '规则集' },
    { label: '会话级覆盖', path: '/conversations', heading: '会话' },
  ];
  page.on('request', track);
  try {
    for (const { label, path, heading } of trials) {
      await openBehavior();
      const mode = page.getByRole('combobox', { name: '选择运行模式' });
      await page.waitForFunction(el => !el.disabled && el.value, await mode.elementHandle());
      const next = await mode.inputValue() === 'chatonly' ? 'mimic' : 'chatonly';
      await mode.selectOption(next);
      const toggle = page.locator('main [data-tool-key="socialV2.tools.sendVoice"]').getByRole('switch');
      const initial = await toggle.getAttribute('aria-checked');
      assert.ok(['true', 'false'].includes(initial));
      await toggle.click();
      const trigger = page.getByRole('button', { name: label, exact: true });
      const confirm = page.getByRole('dialog').filter({ hasText: '放弃并离开' });
      await trigger.press('Enter');
      await confirm.waitFor({ state: 'visible' });
      await page.keyboard.press('Escape');
      await confirm.waitFor({ state: 'hidden' });
      await page.waitForFunction(el => document.activeElement === el, await trigger.elementHandle());
      assert.equal(await mode.inputValue(), next);
      assert.equal(await toggle.getAttribute('aria-checked'), String(initial !== 'true'));
      await page.keyboard.press('Enter');
      await confirm.getByRole('button', { name: '放弃并离开' }).click();
      await page.waitForURL(url => url.pathname === path);
      await page.getByRole('heading', { name: heading, exact: true, level: 1 }).waitFor({ state: 'visible' });
    }
    assert.deepEqual(writes, []);
  } finally {
    page.off('request', track);
  }
}

async function verifyLiveTimeline(page, fixture, trigger, list) {
  const turnId = 'fixture-live-turn';
  const db = new DatabaseSync(path.join(fixture.root, 'data', 'conversations.db'));
  const cursors = [];
  const track = request => {
    const url = new URL(request.url());
    if (url.pathname === '/api/inspector/turn') {
      cursors.push(Object.fromEntries(url.searchParams));
    }
  };
  page.on('request', track);
  try {
    db.exec('PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON; BEGIN IMMEDIATE');
    const session = 'fixture-session';
    const now = Date.now();
    db.prepare(`INSERT INTO turns(id, session_id, conversation, profile, state, begun_ms)
      VALUES(?, ?, ?, 'harness', 'running', ?)`).run(turnId, session, GROUP_KEY, now);
    db.prepare(`INSERT INTO turn_ledger_turns(id, begun_order, key, backend, session_id, begun_at, state)
      SELECT ?, COALESCE(MAX(begun_order), 0) + 1, ?, 'harness', ?, ?, 'running' FROM turn_ledger_turns`)
      .run(turnId, GROUP_KEY, session, now);
    const append = db.prepare('INSERT INTO events(session_id, turn_id, kind, payload, created_ms) VALUES(?, ?, ?, ?, ?)');
    const first = append.run(session, turnId, 'turn_started', '{}', now).lastInsertRowid;
    db.exec('COMMIT');
    try {
      await trigger.press('Enter');
      const row = list.getByRole('button', { name: turnId, exact: true });
      await row.press('Enter');
      const timeline = page.getByRole('dialog', { name: '轮次时间线' });
      await timeline.getByText('实时更新中').waitFor({ state: 'visible' });
      const summary = timeline.getByText(`事件 #${first}`, { exact: true });
      await summary.press('Enter');
      const opened = await summary.elementHandle();
      await page.waitForFunction(el => el.parentElement.open && document.activeElement === el, opened);
      assert.deepEqual(cursors[0], { turnId, conversation: GROUP_KEY, after: '0' });

      db.exec('BEGIN IMMEDIATE');
      const ended = Date.now();
      const last = append.run(session, turnId, 'turn_ended', '{"state":"completed"}', ended).lastInsertRowid;
      db.prepare("UPDATE turns SET state='completed', ended_ms=? WHERE id=?").run(ended, turnId);
      db.prepare("UPDATE turn_ledger_turns SET state='completed', ended_at=? WHERE id=?").run(ended, turnId);
      db.exec('COMMIT');

      await timeline.getByText('已读取全部已提交证据').waitFor({ state: 'visible' });
      assert.deepEqual(await timeline.locator('details > summary').allTextContents(), [`事件 #${first}`, `事件 #${last}`]);
      assert.deepEqual(cursors.at(-1), { turnId, conversation: GROUP_KEY, after: String(first) });
      assert.ok(await opened.evaluate(el => el.parentElement.open && document.activeElement === el));
      await page.keyboard.press('Escape');
      await list.waitFor({ state: 'visible' });
      assert.ok(await row.evaluate(el => document.activeElement === el));
      await page.keyboard.press('Escape');
      await list.waitFor({ state: 'hidden' });
      await page.waitForFunction(el => document.activeElement === el, await trigger.elementHandle());
    } finally {
      if (db.isTransaction) db.exec('ROLLBACK');
      db.exec('BEGIN IMMEDIATE');
      db.prepare('DELETE FROM events WHERE turn_id=?').run(turnId);
      db.prepare('DELETE FROM turn_ledger_turns WHERE id=?').run(turnId);
      db.prepare('DELETE FROM turns WHERE id=?').run(turnId);
      db.exec('COMMIT');
    }
  } finally {
    page.off('request', track);
    db.close();
  }
}

async function inspectExact(page, scope, turnId) {
  const button = scope.getByRole('button', { name: `检视轮次 ${turnId}`, exact: true });
  const reads = [];
  const track = request => {
    const url = new URL(request.url());
    if (url.pathname.startsWith('/api/inspector/') || request.method() !== 'GET') {
      reads.push([request.method(), url.pathname, Object.fromEntries(url.searchParams)]);
    }
  };
  page.on('request', track);
  try {
    await button.press('Enter');
    const dialog = page.getByRole('dialog', { name: '轮次时间线' });
    await dialog.getByText(turnId, { exact: true }).first().waitFor({ state: 'visible' });
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
    await page.waitForFunction(el => document.activeElement === el, await button.elementHandle());
    assert.deepEqual(reads, [['GET', '/api/inspector/turn', { conversation: GROUP_KEY, turnId, after: '0' }]]);
  } finally {
    page.off('request', track);
  }
}

async function verifyHeldPage(page, drawer) {
  const trigger = drawer.getByRole('button', { name: '检视保留轮次' });
  await trigger.press('Enter');
  const dialog = page.getByRole('dialog', { name: '已保留轮次' });
  const more = dialog.getByRole('button', { name: '加载更早轮次' });
  await more.waitFor({ state: 'visible' });
  await dialog.getByRole('heading').click();
  await page.keyboard.press('Shift+Tab');
  assert.ok(await dialog.evaluate(node => node.contains(document.activeElement)));
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const pattern = '**/api/inspector/conversations?*';
  const hold = async route => {
    await gate;
    await route.continue();
  };
  await page.route(pattern, hold);
  try {
    await more.press('Enter');
    await dialog.getByText('正在加载更早轮次…').waitFor({ state: 'visible' });
    for (const phase of ['pending', 'complete']) {
      if (phase === 'complete') {
        release();
        await dialog.locator('[data-turn-id="fixture-paused-turn"]').waitFor({ state: 'visible' });
      }
      for (const key of ['Control+s', 'Control+k']) {
        await page.keyboard.press(key);
        assert.ok(await dialog.evaluate(node => node.contains(document.activeElement)), `${phase} ${key}`);
      }
    }
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
    assert.ok(await trigger.evaluate(el => document.activeElement === el));
  } finally {
    release();
    await page.unroute(pattern, hold);
  }
}

export async function verifyRetainedList(page, fixture, openAudit) {
  const db = new DatabaseSync(path.join(fixture.root, 'data', 'conversations.db'));
  const paused = 'fixture-paused-turn';
  const recent = 'fixture-recent-turn';
  const later = Array.from({ length: 21 }, (_, index) => `fixture-newer-${index}`);
  try {
    db.exec('PRAGMA busy_timeout=5000; BEGIN IMMEDIATE');
    const add = db.prepare(`INSERT INTO turn_ledger_turns(id, begun_order, key, backend, session_id, begun_at, state, ended_at)
      SELECT ?, COALESCE(MAX(begun_order), 0) + 1, ?, 'harness', 'fixture-session', ?, 'completed', ? FROM turn_ledger_turns`);
    const now = Date.now();
    add.run(recent, GROUP_KEY, now, now);
    db.prepare("UPDATE turn_ledger_turns SET pause_reason='send-unresolved' WHERE id=?").run(paused);
    db.exec('COMMIT');
    try {
      await verifyDrawer(page, fixture, async drawer => {
        // The clicked rows are both beyond the first retained page by the time inspection starts.
        db.exec('BEGIN IMMEDIATE');
        for (const [i, id] of later.entries()) add.run(id, GROUP_KEY, now + i + 1, now + i + 1);
        db.exec('COMMIT');
        await verifyHeldPage(page, drawer);
        await inspectExact(page, drawer, recent);
        await inspectExact(page, drawer, paused);
      });
      await openAudit();
      await page.getByRole('tab', { name: '恢复与中断记录' }).press('Enter');
      const recovery = page.getByRole('region', { name: '全局回合账本' });
      await recovery.getByText(/发送结果未知/).first().waitFor({ state: 'visible' });
      await inspectExact(page, recovery, paused);
    } finally {
      if (db.isTransaction) db.exec('ROLLBACK');
      db.exec('BEGIN IMMEDIATE');
      const remove = db.prepare('DELETE FROM turn_ledger_turns WHERE id=?');
      for (const id of [recent, ...later]) remove.run(id);
      db.prepare("UPDATE turn_ledger_turns SET pause_reason='fixture-paused' WHERE id=?").run(paused);
      db.exec('COMMIT');
    }
  } finally {
    db.close();
  }
}

async function verifyDrawer(page, fixture, inspectRows) {
  const search = page.getByLabel('搜索会话名、ID、人设、路由');
  const query = GROUP_KEY.split(':')[1];
  await search.fill(query);
  await page.locator('table tbody tr').filter({ hasText: GROUP_KEY }).first().press('Enter');
  const drawer = page.getByRole('complementary', { name: '右侧详情检视抽屉' });
  const prompt = drawer.getByLabel('首轮初始提示词');
  await prompt.waitFor({ state: 'visible' });
  await drawer.getByText('读取会话详情中…').waitFor({ state: 'hidden' });
  const draft = 'unsaved inspector draft';
  const original = await prompt.inputValue();
  await prompt.fill(draft);
  await drawer.getByRole('tab', { name: '恢复与队列' }).press('Enter');
  await drawer.getByText('Fixture paused turn', { exact: true }).waitFor({ state: 'visible' });
  const trigger = drawer.getByRole('button', { name: '检视保留轮次' });
  const dialog = page.getByRole('dialog', { name: '已保留轮次' });
  const writes = [];
  const track = request => {
    if (!['GET', 'HEAD', 'OPTIONS'].includes(request.method())) {
      writes.push(`${request.method()} ${new URL(request.url()).pathname}`);
    }
  };
  page.on('request', track);
  try {
    await trigger.focus();
    const top = await trigger.evaluate(node => node.getBoundingClientRect().top);
    const response = page.waitForResponse(res => {
      const url = new URL(res.url());
      return url.pathname === '/api/inspector/conversations'
        && url.searchParams.get('conversation') === GROUP_KEY && url.searchParams.get('limit') === '20';
    });
    await page.keyboard.press('Enter');
    const read = await response;
    assert.equal(read.status(), 200);
    const data = await read.json();
    assert.equal(data.conversation, GROUP_KEY);
    assert.ok(data.turns.every(row => row.conversation === GROUP_KEY));
    await dialog.locator('[data-turn-id="fixture-paused-turn"]').waitFor({ state: 'visible' });
    assert.deepEqual(await dialog.locator('[data-turn-id]').evaluateAll(nodes => nodes.map(node => node.dataset.turnId)),
      data.turns.map(row => row.turnId));
    for (const key of ['Tab', 'Shift+Tab', 'Control+k', 'Control+s']) {
      await page.keyboard.press(key);
      assert.ok(await dialog.evaluate(node => node.contains(document.activeElement)), key);
    }
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
    await page.waitForFunction(el => document.activeElement === el, await trigger.elementHandle());
    await verifyLiveTimeline(page, fixture, trigger, dialog);
    assert.equal(await search.inputValue(), query);
    assert.ok(Math.abs(await trigger.evaluate(node => node.getBoundingClientRect().top) - top) < 2);
    await inspectRows(drawer);
    await drawer.getByRole('tab', { name: '互动与状态' }).press('Enter');
    assert.equal(await prompt.inputValue(), draft);
    assert.deepEqual(writes, []);
  } finally {
    page.off('request', track);
  }
  await prompt.fill(original);
}
