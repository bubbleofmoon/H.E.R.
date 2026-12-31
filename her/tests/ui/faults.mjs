import assert from 'node:assert/strict';
import { readFile, writeFile, unlink } from 'node:fs/promises';
import path from 'node:path';
import { verifyRuleHistory } from './walk.mjs';
import { verifyBackupRace } from './backupTiming.mjs';
import { GROUP2_KEY, GROUP_KEY } from './fixture.mjs';
import { verifySchedule, verifyScheduleRace, verifySharedEditors } from './schedule.mjs';
import { verifyTimingRestart, verifyTimingRestore } from './timingRestore.mjs';
import { verifyPalette } from './palette.mjs';
import { verifyBehaviorLinks, verifyRetainedList } from './inspection.mjs';

const LIVE_POLL_PATHS = new Set([
  '/api/status',
  '/api/socialV2/activity',
  '/api/pending',
  '/api/settings',
  '/api/socialV2/states',
  '/api/qq/login',
  '/api/releases',
]);
export const INDEPENDENT_POLL_SCOPE = Object.freeze({
  methods: Object.freeze(['GET']),
  exactPaths: Object.freeze(['/api/qq/login', '/api/releases']),
});

function deferred() {
  let resolve;
  const promise = new Promise(res => {
    resolve = res;
  });
  return { promise, resolve };
}

export async function verifySharedStatus(page, allowHttpErrors) {
  const modeSelect = page.getByLabel('全局参与模式');
  const refresh = page.getByRole('button', { name: '立即刷新' });
  const header = page.locator('header');
  const staleBadge = header.getByText('状态已过期', { exact: true });
  const writes = [];
  const track = request => {
    if (!['GET', 'HEAD', 'OPTIONS'].includes(request.method())) writes.push(new URL(request.url()).pathname);
  };
  const waitMode = async mode => {
    await page.waitForFunction(([el, value]) => el.value === value && !el.disabled, [await modeSelect.elementHandle(), mode]);
    await header.getByText(mode, { exact: true }).waitFor({ state: 'visible' });
  };
  const pressRefresh = async () => {
    await page.waitForFunction(button => !button.disabled, await refresh.elementHandle());
    await refresh.focus();
    await page.keyboard.press('Enter');
  };
  await waitMode('mimic');
  const gate = deferred();
  let count = 0;
  const handler = async route => {
    const call = ++count;
    if (call === 1) return route.fulfill({ status: 503, json: { ok: false } });
    if (call === 3) await gate.promise;
    const mode = call === 2 ? 'chatonly' : call === 3 ? 'mimic' : 'closed-agent';
    await route.fulfill({ json: { mode, roleMode: 'silent', socialV2Paused: call === 4, activity: '' } });
  };
  page.on('request', track);
  await page.route('**/api/status', handler);
  try {
    await allowHttpErrors(page, [503], async () => {
      await pressRefresh();
      await staleBadge.waitFor({ state: 'visible' });
      assert.equal(await modeSelect.isDisabled(), true);
      assert.equal(await modeSelect.inputValue(), 'mimic');
      assert.equal(count, 1);
    }, '/api/status');
    await pressRefresh();
    await waitMode('chatonly');
    assert.equal(count, 2);
    const [older] = await Promise.all([page.waitForRequest('**/api/status'), pressRefresh()]);
    await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')));
    await waitMode('closed-agent');
    const delayed = page.waitForResponse(response => response.request() === older);
    gate.resolve();
    await delayed;
    await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
    assert.equal(await modeSelect.inputValue(), 'closed-agent');
    assert.equal(await header.getByText('已暂停', { exact: true }).isVisible(), true);
    assert.equal(count, 4);
    assert.deepEqual(writes, []);
  } finally {
    gate.resolve();
    await page.unroute('**/api/status', handler);
    page.off('request', track);
  }
  await pressRefresh();
  await waitMode('mimic');
}

function errorMessage(error) {
  const msg = error instanceof Error ? error.message : String(error);
  return msg.replace(/([?&]token=)[^\s&"'#]+/g, '$1[redacted]');
}

async function runCheck(results, page, watcher, id, label, fn) {
  if (page.__herFaultOnlyIds && !page.__herFaultOnlyIds.has(id)) return;
  await watcher.reset();
  try {
    await fn();
    const issues = await watcher.drain();
    assert.equal(issues.length, 0, issues.join('; '));
    results.push({ id, label, status: 'pass' });
  } catch (error) {
    await watcher.drain().catch(() => []);
    results.push({ id, label, status: 'fail', detail: errorMessage(error) });
  }
}

export async function verifyPendingSources(page, fixture, allowHttpErrors) {
  const dataDir = path.join(fixture.root, 'data');
  const interactions = path.join(dataDir, 'pending-owner-interaction.json');
  const reminders = path.join(dataDir, 'schedule.json');
  const schedule = await readFile(reminders);
  const original = await readFile(interactions).catch(error => {
    if (error.code === 'ENOENT') return null;
    throw error;
  });
  const restore = () => original === null ? unlink(interactions) : writeFile(interactions, original);
  const injected = 'invalid-fixture-input';
  const refresh = page.getByRole('button', { name: '立即刷新' });
  const unknown = page.getByRole('button', { name: '待处理队列总数未知' });
  const approval = page.getByText('Fixture group approval approve', { exact: false }).first();
  const waitReady = async () => {
    await page.waitForFunction(button => button && !button.disabled, await refresh.elementHandle());
  };
  const isPendingGet = response =>
    response.request().method() === 'GET' && new URL(response.url()).pathname === '/api/pending';

  let pendingGets = 0;
  const writes = [];
  const onRequest = request => {
    const pathname = new URL(request.url()).pathname;
    if (request.method() === 'GET' && pathname === '/api/pending') pendingGets++;
    if (!['GET', 'HEAD', 'OPTIONS'].includes(request.method())) writes.push(pathname);
  };

  const refreshPending = async () => {
    await waitReady();
    const before = pendingGets;
    const [response] = await Promise.all([
      page.waitForResponse(isPendingGet),
      refresh.click(),
    ]);
    assert.equal(pendingGets, before + 1, 'one GET per refresh');
    return response;
  };
  async function check(interactionOk, reminderOk, label) {
    const response = await refreshPending();
    assert.equal(response.status(), interactionOk || reminderOk ? 200 : 503);
    const body = await response.json();
    if (interactionOk || reminderOk) {
      assert.deepEqual(body.sources, { interactions: interactionOk, reminders: reminderOk });
      assert.equal(body.pending.length, reminderOk ? 2 : 0);
    } else {
      assert.equal(body.ok, false);
    }
    assert.equal(JSON.stringify(body).includes(injected), false);
    await page.getByText(label).first().waitFor({ state: 'visible' });
    await unknown.waitFor({ state: interactionOk && reminderOk ? 'hidden' : 'visible' });
    await approval.waitFor({ state: reminderOk ? 'visible' : 'hidden' });
    assert.equal(await page.getByText(injected).count(), 0);
  }

  await approval.waitFor({ state: 'visible' });
  page.on('request', onRequest);
  async function breakSources() {
    try {
      await writeFile(interactions, injected);
      await check(false, true, '管理员交互暂不可用');
      await writeFile(reminders, injected);
      await allowHttpErrors(page, [503], () => check(false, false, '待处理队列暂不可用'), '/api/pending');
    } finally {
      await restore();
    }
    await check(true, false, '提醒审批暂不可用');
  }

  try {
    try {
      await breakSources();
    } finally {
      await writeFile(reminders, schedule);
    }
    await check(true, true, '需管理员在 QQ 私聊确认/答复');
  } finally {
    page.off('request', onRequest);
  }
  assert.deepEqual(writes, []);
}

export async function verifyReplyIdentity(page) {
  const label = '输入要回复给 QQ 的自定义文本';
  const fields = page.getByLabel(label, { exact: true });
  const refresh = page.getByRole('button', { name: '立即刷新' });
  const first = { kind: 'question', key: 'private:42', sessionId: 'owner-a', requestId: 'ask-a',
    expiresAt: Date.now() + 60_000, questions: [{ id: 'q', question: '选个颜色', options: [{ label: '蓝' }] }] };
  const second = { ...first, requestId: 'ask-b' };
  let response = { ok: true, pending: [], sources: { reminders: true, interactions: true } };
  const writes = [];
  const onRequest = request => {
    if (request.method() !== 'GET') writes.push(new URL(request.url()).pathname);
  };
  const handler = route => route.fulfill({ json: response });
  const reload = async (pending, interactions = true) => {
    response = { ok: true, pending, sources: { reminders: true, interactions } };
    await Promise.all([
      page.waitForResponse(r => new URL(r.url()).pathname === '/api/pending' && r.request().method() === 'GET'),
      refresh.click(),
    ]);
  };
  const expectDrafts = async values => {
    await page.waitForFunction(({ label, values }) => {
      const fields = Array.from(document.querySelectorAll('input')).filter(el => el.getAttribute('aria-label') === label);
      return fields.length === values.length && fields.every((el, i) => el.value === values[i]);
    }, { label, values });
  };

  // Use an isolated clipboard for synthetic replies, including denied access.
  await page.evaluate(() => {
    window.fixtureCopies = [];
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: {
      writeText: async text => {
        if (window.fixtureCopies.length) throw new Error('fixture access denied');
        window.fixtureCopies.push(text);
      },
    } });
  });
  await page.route('**/api/pending', handler);
  page.on('request', onRequest);
  try {
    await reload([first, second]);
    await expectDrafts(['', '']);
    await fields.nth(0).fill('甲的答复');
    await fields.nth(1).fill('乙的答复');
    await reload([second, first]);
    await expectDrafts(['乙的答复', '甲的答复']);
    const copy = page.getByRole('button', { name: '复制回复', exact: true });
    await copy.nth(0).click();
    await page.getByText('已复制答复，请在 QQ 私聊中发送。', { exact: true }).waitFor();
    await copy.nth(1).click();
    await page.getByText('无法访问剪贴板，请手动复制答复。', { exact: true }).waitFor();
    assert.deepEqual(await page.evaluate(() => window.fixtureCopies), ['乙的答复']);
    await reload([], false);
    await expectDrafts([]);
    await page.getByText(/管理员交互暂不可用/).first().waitFor();
    await reload([first]);
    await expectDrafts(['甲的答复']);
    await reload([second]);
    await expectDrafts(['']);
    await reload([]);
    await expectDrafts([]);
    assert.deepEqual(writes, []);
  } finally {
    page.off('request', onRequest);
    await page.unroute('**/api/pending', handler);
    await page.evaluate(() => {
      delete navigator.clipboard;
      delete window.fixtureCopies;
    });
  }
}

export async function verifyModeTwoBrowsers(page, peer, fixture, allowHttpErrors, allowNetworkAborts) {
  const pageMode = page.getByLabel('选择运行模式');
  const pagePresetField = page.getByLabel('closed-agent 预设');
  const pageSave = page.getByRole('button', { name: '应用运行模式' });
  const peerMode = peer.getByLabel('全局参与模式');
  const peerSave = peer.getByRole('button', { name: '切换参与模式' });
  const settingsValue = async key => {
    const rows = (await fixture.api('/api/settings')).settings;
    return rows.find(row => row.key === key)?.value;
  };
  const actual = async () => {
    const status = await page.evaluate(async () => (await fetch('/api/status')).json());
    return { mode: status.mode, closedAgentPreset: status.closedAgentPreset ?? '' };
  };
  const postMode = async (target, label, action, status) => {
    const run = async () => {
      const response = target.waitForResponse(res =>
        res.request().method() === 'POST' && new URL(res.url()).pathname === '/api/mode');
      await action();
      const result = await response;
      assert.equal(result.status(), status);
      return result;
    };
    try {
      return status === 409 ? await allowHttpErrors(target, [409], run, '/api/mode') : await run();
    } catch (error) {
      throw new Error(`${label}: ${errorMessage(error)}`);
    }
  };

  let lostPosts = 0;
  let lostHandler;
  const lostRoute = async route => {
    if (route.request().method() !== 'POST') return route.continue();
    lostPosts += 1;
    if (lostPosts === 1) {
      await fixture.api('/api/mode', route.request().postDataJSON());
      return route.abort('failed');
    }
    return route.continue();
  };
  try {
    await page.waitForFunction(el => el && !el.disabled && el.value === 'mimic', await pageMode.elementHandle());
    await peer.waitForFunction(el => el && !el.disabled && el.value === 'mimic', await peerMode.elementHandle());

    await pageMode.selectOption('closed-agent');
    await pagePresetField.fill('alpha');
    const saved = await postMode(page, 'save Behavior mode', () => pageSave.click(), 200);
    assert.deepEqual(saved.request().postDataJSON(), {
      mode: 'closed-agent', closedAgentPreset: 'alpha',
      expected: { mode: 'mimic', closedAgentPreset: '' },
    });
    await page.locator('header').getByText('closed-agent', { exact: true }).waitFor({ state: 'visible' });
    assert.deepEqual(await actual(), { mode: 'closed-agent', closedAgentPreset: 'alpha' });

    await peerMode.selectOption('chatonly');
    const refused = await postMode(peer, 'refuse stale Overview mode', () => peerSave.click(), 409);
    assert.deepEqual(refused.request().postDataJSON(), {
      mode: 'chatonly', expected: { mode: 'mimic', closedAgentPreset: '' },
    });
    await peer.getByText(/参与模式或预设已在别处变更/).waitFor({ state: 'visible' });
    assert.equal(await peerMode.inputValue(), 'chatonly');
    assert.deepEqual(await actual(), { mode: 'closed-agent', closedAgentPreset: 'alpha' });

    await peer.reload({ waitUntil: 'domcontentloaded' });
    await peer.waitForFunction(el => el && !el.disabled && el.value === 'closed-agent', await peerMode.elementHandle());
    await peerMode.selectOption('chatonly');
    const peerSaved = await postMode(peer, 'save refreshed Overview mode', () => peerSave.click(), 200);
    assert.deepEqual(peerSaved.request().postDataJSON(), {
      mode: 'chatonly', expected: { mode: 'closed-agent', closedAgentPreset: 'alpha' },
    });
    await peer.locator('header').getByText('chatonly', { exact: true }).waitFor({ state: 'visible' });
    assert.deepEqual(await actual(), { mode: 'chatonly', closedAgentPreset: 'alpha' });

    const quiet = page.getByLabel('消息唤醒前静默时间（毫秒）');
    await quiet.waitFor({ state: 'visible' });
    await quiet.fill('3001');
    await pageMode.selectOption('closed-agent');
    await pagePresetField.fill('beta');
    const saveBar = page.locator('div.fixed.bottom-0').filter({ hasText: '未应用的运行模式变更' });
    await saveBar.waitFor({ state: 'visible' });
    await allowHttpErrors(page, [409], async () => {
      await saveBar.getByRole('button', { name: '保存', exact: true }).click();
      await page.getByText('模式或预设已在别处变更。请核对已保存的值，放弃旧草稿后重新编辑。', {
        exact: true,
      }).waitFor({ state: 'visible' });
    }, '/api/mode');
    assert.equal(await settingsValue('reply.wakeQuietMs'), 3001, 'the independent setting outcome was lost');
    assert.deepEqual(await actual(), { mode: 'chatonly', closedAgentPreset: 'alpha' });
    assert.equal(await pagePresetField.inputValue(), 'beta');

    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.waitForFunction(el => el && !el.disabled && el.value === 'chatonly', await pageMode.elementHandle());
    await pageMode.selectOption('closed-agent');
    await pagePresetField.fill('gamma');
    lostHandler = lostRoute;
    await page.route('**/api/mode', lostHandler);
    await allowNetworkAborts(page, async () => {
      const requested = page.waitForRequest(req =>
        req.method() === 'POST' && new URL(req.url()).pathname === '/api/mode');
      await pageSave.click();
      await requested;
      await page.locator('header').getByText('closed-agent', { exact: true }).waitFor({ state: 'visible' });
      await page.getByText('已重新读取并确认参与模式。', { exact: true }).waitFor({ state: 'visible' });
    });
    assert.equal(lostPosts, 1, 'a lost mode response was replayed');
    assert.deepEqual(await actual(), { mode: 'closed-agent', closedAgentPreset: 'gamma' });
    assert.equal(await settingsValue('reply.wakeQuietMs'), 3001);
  } finally {
    if (lostHandler) await page.unroute('**/api/mode', lostHandler).catch(() => {});
    try {
      const status = await actual();
      await fixture.api('/api/mode', {
        mode: 'mimic', expected: { mode: status.mode, closedAgentPreset: status.closedAgentPreset },
      });
      await fixture.api('/api/settings/set', { setting: 'reply.wakeQuietMs', value: 3000 });
    } catch {
      // Keep original failures visible; cleanup is best-effort in the disposable fixture.
    } finally {
      const origin = new URL(page.url()).origin;
      await page.goto(`${origin}/`, { waitUntil: 'domcontentloaded' }).catch(() => {});
    }
  }
}

export async function verifyRetiredModeRepair(page, fixture, canonical, openPage, pages, allowHttpErrors) {
  const modePath = path.join(fixture.root, 'data/mode.json');
  const original = await readFile(modePath).catch(error => {
    if (error.code === 'ENOENT') return null;
    throw error;
  });
  const posts = [];
  const onRequest = request => {
    if (request.method() === 'POST' && new URL(request.url()).pathname === '/api/mode') posts.push(request.url());
  };
  page.on('request', onRequest);
  try {
    await writeFile(modePath, JSON.stringify({
      mode: 'reserved', closedAgentPreset: 'keep', revision: 'retired-fixture',
    }));
    await allowHttpErrors(page, [500], async () => {
      await page.goto(`${canonical}/`, { waitUntil: 'domcontentloaded' });
      await page.locator('header').getByText('状态不可用', { exact: true }).waitFor({ state: 'visible' });
      assert.equal(await page.getByRole('button', { name: '修复参与模式' }).count(), 0);

      await page.goto(`${canonical}/behavior`, { waitUntil: 'domcontentloaded' });
      const repair = page.getByRole('button', { name: '修复参与模式' });
      await repair.waitFor({ state: 'visible' });
      assert.equal(await page.getByLabel('选择运行模式').count(), 0);
      await page.getByLabel('替代参与模式').selectOption('chatonly');
      await repair.click();
      await page.getByRole('button', { name: '取消', exact: true }).click();
      await page.getByRole('dialog').waitFor({ state: 'hidden' });
      assert.equal(posts.length, 0);
      assert.equal(JSON.parse(await readFile(modePath, 'utf8')).mode, 'reserved');

      await repair.click();
      const [response] = await Promise.all([
        page.waitForResponse(res => res.request().method() === 'POST' && new URL(res.url()).pathname === '/api/mode'),
        page.getByRole('button', { name: '确认修复', exact: true }).click(),
      ]);
      assert.equal(response.status(), 200);
      await page.locator('header').getByText('chatonly', { exact: true }).waitFor({ state: 'visible' });
      await page.waitForFunction(el => el && !el.disabled && el.value === 'chatonly', await page.getByLabel('选择运行模式').elementHandle());
    }, '/api/status');
    assert.equal(posts.length, 1);
    const repaired = JSON.parse(await readFile(modePath, 'utf8'));
    assert.equal(repaired.mode, 'chatonly');
    assert.equal(repaired.closedAgentPreset, 'keep');
  } finally {
    page.off('request', onRequest);
    if (original === null) await unlink(modePath).catch(error => { if (error.code !== 'ENOENT') throw error; });
    else await writeFile(modePath, original);
    await openPage(page, canonical, '/', pages.overview).catch(() => {});
  }
}

async function setupAuth(browser, viewport, fixture, canonical, withPage, CONSOLE_TOKEN) {
  let authState;
  await withPage(browser, viewport, fixture.origin, async (page, context) => {
    await page.goto(`${canonical}/setup`, { waitUntil: 'domcontentloaded' });
    await page.locator('#setup-console-token').fill(CONSOLE_TOKEN);
    await page.locator('#setup-password').fill('fixture-phrase-one');
    await page.locator('#setup-password-confirm').fill('fixture-phrase-one');
    await Promise.all([
      page.waitForResponse(res => new URL(res.url()).pathname === '/api/auth/first-run' && res.status() === 200),
      page.getByRole('button', { name: '完成设置并进入控制台' }).click(),
    ]);
    await page.waitForURL(url => url.pathname === '/');
    authState = await context.storageState();
  }, { theme: 'light' });
  return authState;
}

export async function runFaultSuite({
  browser,
  viewport,
  fixture,
  canonical,
  withPage,
  attachIssueWatchers,
  restrictToConsole,
  allowHttpErrors,
  allowNetworkAborts,
  openPage,
  pages,
  CONSOLE_TOKEN,
  withFreshFixture,
  only = null,
}) {
  const results = [];
  const authState = await setupAuth(browser, viewport, fixture, canonical, withPage, CONSOLE_TOKEN);

  await withPage(browser, viewport, fixture.origin, async page => {
    const watcher = attachIssueWatchers(page);
    page.__herFaultOnlyIds = only ? new Set(only) : null;
    try {
      await openPage(page, canonical, '/', pages.overview);

      await runCheck(results, page, watcher, 'compact-workbench',
        'Keep every header action reachable at 320px and preserve both control heights', async () => {
          const original = page.viewportSize();
          try {
            await page.setViewportSize({ width: 320, height: 640 });
            const header = page.locator('header');
            await header.getByRole('button', { name: '打开菜单' }).waitFor();
            const buttons = await header.locator('button:visible').evaluateAll(elements =>
              elements.map(element => {
                const { left, right, height } = element.getBoundingClientRect();
                return { left, right, height, label: element.getAttribute('aria-label') || element.textContent.trim() };
              }));
            assert.ok(buttons.some(button => button.label === '退出登录'));
            for (const button of buttons) {
              assert.ok(button.label && button.left >= 0 && button.right <= 320, JSON.stringify(button));
              assert.equal(button.height, 28, button.label);
            }
            const mode = page.getByLabel('全局参与模式', { exact: true });
            assert.equal(await mode.evaluate(element => element.getBoundingClientRect().height), 32);
            await header.getByRole('button', { name: '打开菜单' }).click();
            const menu = page.getByRole('dialog', { name: '主导航' });
            await menu.getByText('HER · 工作台').click();
            await page.keyboard.press('Shift+Tab');
            assert.ok(await menu.evaluate(el => el.contains(document.activeElement)));
            // Open without a focused trigger inside the menu.
            await menu.getByText('HER · 工作台').click();
            await page.keyboard.press('Control+k');
            const palette = page.getByRole('dialog', { name: '全局命令搜索' });
            await palette.getByText(/支持中文、拼音首字母/).click();
            await page.keyboard.press('Tab');
            assert.ok(await palette.getByRole('combobox').evaluate(el => el === document.activeElement));
            await page.keyboard.press('Escape');
            await palette.waitFor({ state: 'hidden' });
            assert.ok(await menu.evaluate(el => el.contains(document.activeElement)));
            await page.keyboard.press('Escape');
            await menu.waitFor({ state: 'hidden' });
          } finally {
            await page.setViewportSize(original);
          }
        });

      await runCheck(results, page, watcher, 'compact-table-headers',
        'Keep all six headers and every cell accessible when rows reflow', async () => {
          const original = page.viewportSize();
          try {
            await page.setViewportSize({ width: 375, height: 740 });
            for (const [spec, name] of [
              [pages.conversations, '会话列表'],
              [pages.models, '会话模型路由'],
              [pages.schedule, '即将执行与提醒'],
              [pages.security, '浏览器会话'],
            ]) {
              await openPage(page, canonical, spec.route, spec);
              const table = page.getByRole('table', { name, exact: true });
              await table.locator('tbody td[data-label]').first().waitFor({ state: 'visible' });
              const headers = table.getByRole('columnheader');
              assert.equal(await headers.count(), 6, name);
              assert.ok(await headers.evaluateAll(items => items.every(th => th.scope === 'col' && th.textContent.trim())), name);
              const rows = await table.locator('tbody tr').count();
              assert.equal(await table.getByRole('row').count(), rows + 1, name);
              assert.equal(await table.getByRole('cell').count(), rows * 6, name);
              assert.ok(await table.evaluate(el => el.scrollWidth <= el.clientWidth + 1), name);
              if (spec === pages.conversations || spec === pages.schedule) {
                await page.emulateMedia({ forcedColors: 'active' });
                const current = page.getByRole('button', { name: '全部', exact: true, pressed: true });
                assert.ok(await current.evaluate(el => getComputedStyle(el).textDecorationLine.includes('underline')), name);
                await page.emulateMedia({ forcedColors: 'none' });
              }
            }
          } finally {
            await page.emulateMedia({ forcedColors: 'none' });
            await page.setViewportSize(original);
            await openPage(page, canonical, '/', pages.overview);
          }
        });

      await runCheck(results, page, watcher, 'delayed-out-of-order',
        'Share status across the header and Overview, recover by keyboard and drop older replies',
        () => verifySharedStatus(page, allowHttpErrors));

      await runCheck(results, page, watcher, 'pending-sources',
        'Verify partial pending sources, total outage and recovery without writes',
        () => verifyPendingSources(page, fixture, allowHttpErrors));

      await runCheck(results, page, watcher, 'reply-identity',
        'Preserve verified question drafts and copy without sending or settling',
        () => verifyReplyIdentity(page));

      await runCheck(results, page, watcher, 'partial-500-malformed-json',
        'Partial HTTP 500 + malformed JSON render graceful error notices without pageerror/CSP', async () => {
          const pendingHandler = route => route.fulfill({
            status: 500,
            contentType: 'application/json',
            body: JSON.stringify({ ok: false, error: 'injected pending 500' }),
          });
          const summaryHandler = route => route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: '{bad-json',
          });
          await page.route('**/api/pending', pendingHandler);
          await page.route('**/api/tokens/summary*', summaryHandler);
          try {
            await allowHttpErrors(page, [500], async () => {
              await page.getByRole('button', { name: '立即刷新' }).click();
              await page.getByText(/部分监控数据读取失败.*待处理队列.*累计花费/).waitFor({ state: 'visible', timeout: 8000 });
              assert.equal(await page.locator('h1').filter({ hasText: '总览' }).isVisible(), true);
              assert.equal(await page.getByText('快捷运行控制').isVisible(), true);
            });
          } finally {
            await page.unroute('**/api/pending', pendingHandler);
            await page.unroute('**/api/tokens/summary*', summaryHandler);
          }
          await page.getByRole('button', { name: '立即刷新' }).click();
          await page.getByText(/部分监控数据读取失败/).waitFor({ state: 'hidden', timeout: 8000 });
        });

      await runCheck(results, page, watcher, 'disconnect-reconnect-banner',
        'Reconnect banner stays hidden after 1 poll failure, shows after 2, and clears on retry', async () => {
          let abortEnabled = true;
          let failedLiveCount = 0;
          const firstPollAborted = deferred();
          const onLiveRequestFailed = req => {
            const { pathname } = new URL(req.url());
            if (abortEnabled && LIVE_POLL_PATHS.has(pathname)) {
              failedLiveCount += 1;
              if (failedLiveCount >= LIVE_POLL_PATHS.size) {
                firstPollAborted.resolve();
              }
            }
          };
          const liveHandler = route => {
            const { pathname } = new URL(route.request().url());
            if (abortEnabled && LIVE_POLL_PATHS.has(pathname)) {
              return route.abort('failed');
            }
            return route.continue();
          };
          page.on('requestfailed', onLiveRequestFailed);
          await page.route('**/*', liveHandler);
          try {
            const refreshBtn = page.getByRole('button', { name: '立即刷新' });
            const banner = page.getByText('与本地控制台的连接暂时中断');
            await allowNetworkAborts(page, async () => {
              await refreshBtn.click();
              await firstPollAborted.promise;
              await page.waitForFunction(btn => !btn.disabled, await refreshBtn.elementHandle(), { timeout: 8000 });
              await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
              assert.equal(await banner.isVisible(), false, 'Reconnect banner appeared after only 1 failed poll');

              await refreshBtn.click();
              await banner.waitFor({ state: 'visible', timeout: 8000 });
            });
            abortEnabled = false;
            await page.getByRole('button', { name: '立即重试' }).click();
            await banner.waitFor({ state: 'hidden', timeout: 8000 });
          } finally {
            page.off('requestfailed', onLiveRequestFailed);
            await page.unroute('**/*', liveHandler);
          }
        });

      await runCheck(results, page, watcher, 'security-manual-command',
        'Long Windows permission instructions fit the panel and preserve the copyable command', async () => {
          const path = 'C:\\' + 'directory'.repeat(19) + '\\data';
          const manualCommand = `icacls "${path}" /inheritance:r\n  icacls "${path}"`;
          const handler = route => route.fulfill({
            json: {
              security: { interceptNotify: true, outboundGuard: true },
              stateDir: { hardened: true, path, manualCommand },
            },
          });
          await page.route('**/api/security', handler);
          try {
            await openPage(page, canonical, '/security', pages.security);
            const command = page.locator('pre').filter({ hasText: 'icacls' });
            await command.waitFor({ state: 'visible' });
            assert.equal(await command.innerText(), manualCommand);
            for (const element of [page.getByText(path, { exact: true }), command]) {
              const fits = await element.evaluate(el =>
                el.scrollWidth <= el.clientWidth && el.getBoundingClientRect().right <= window.innerWidth);
              assert(fits, 'The permission instructions extend outside their visible area');
            }
          } finally {
            await page.unroute('**/api/security', handler);
          }
        });

      await openPage(page, canonical, '/conversations', pages.conversations);

      await runCheck(results, page, watcher, 'keyboard-row-activation',
        'Conversation table row opens InspectorDrawer on Enter and Space without mouse click', async () => {
          const drawer = page.getByRole('complementary', { name: '右侧详情检视抽屉' });
          const row1 = page.locator('table tbody tr').filter({ hasText: GROUP_KEY }).first();
          await row1.focus();
          await page.keyboard.press('Enter');
          await drawer.waitFor({ state: 'visible', timeout: 8000 });
          assert.equal(await drawer.getByText(GROUP_KEY).first().isVisible(), true);
          await drawer.getByRole('button', { name: '关闭抽屉' }).click();
          await drawer.waitFor({ state: 'hidden', timeout: 8000 });

          const row2 = page.locator('table tbody tr').filter({ hasText: GROUP2_KEY }).first();
          await row2.focus();
          await page.keyboard.press('Space');
          await drawer.waitFor({ state: 'visible', timeout: 8000 });
          assert.equal(await drawer.getByText(GROUP2_KEY).first().isVisible(), true);
          await drawer.getByRole('button', { name: '关闭抽屉' }).click();
          await drawer.waitFor({ state: 'hidden', timeout: 8000 });
        });
      await runCheck(results, page, watcher, 'retained-list-keyboard',
        'Read retained and exact turns from drawer and Audit without a write', () =>
          verifyRetainedList(page, fixture, () => openPage(page, canonical, '/audit', pages.audit)));

      await openPage(page, canonical, '/settings', pages.settings);

      await runCheck(results, page, watcher, 'setting-label-focus',
        'Clicking a setting <label> focuses its associated input via htmlFor', async () => {
          const card = page.locator('[data-setting-key="harness.model"]').first();
          const label = card.locator('label').first();
          const htmlFor = await label.getAttribute('for');
          assert(htmlFor, 'Setting label missing htmlFor attribute');
          await label.click();
          const activeId = await page.evaluate(() => document.activeElement?.id ?? '');
          assert.equal(activeId, htmlFor);
        });

      await runCheck(results, page, watcher, 'inline-validation',
        'Invalid numeric/endpoint settings and Add Conversation ID set aria-invalid, inline alert, and disable Save', async () => {
          const saveBarBtn = page.getByRole('button', { name: '保存', exact: true });
          const quietCard = page.locator('[data-setting-key="reply.wakeQuietMs"]').first();
          const quietInput = quietCard.locator('input[type="number"]').first();
          await quietInput.fill('0');
          assert.equal(await quietInput.getAttribute('aria-invalid'), 'true');
          await quietCard.getByRole('alert').waitFor({ state: 'visible', timeout: 5000 });
          assert.equal(await saveBarBtn.isDisabled(), true);

          const epCard = page.locator('[data-setting-key="harness.apiBaseUrl"]').first();
          const epInput = epCard.locator('input[type="text"]').first();
          await epInput.fill('http://example.com/v1');
          assert.equal(await epInput.getAttribute('aria-invalid'), 'true');
          await epCard.getByRole('alert').waitFor({ state: 'visible', timeout: 5000 });
          assert.equal(await saveBarBtn.isDisabled(), true);

          await page.getByRole('button', { name: '放弃', exact: true }).click();
          await saveBarBtn.waitFor({ state: 'hidden', timeout: 5000 });

          await openPage(page, canonical, '/conversations', pages.conversations);
          await page.getByRole('button', { name: '添加会话' }).click();
          const convInput = page.getByPlaceholder('输入纯数字 ID，例如 123456');
          await convInput.fill('abc');
          assert.equal(await convInput.getAttribute('aria-invalid'), 'true');
          await convInput.locator('..').getByRole('alert').waitFor({ state: 'visible', timeout: 5000 });
          assert.equal(await page.getByRole('button', { name: '确认接入' }).isDisabled(), true);
          await page.getByRole('button', { name: '取消', exact: true }).click();
          await openPage(page, canonical, '/settings', pages.settings);
        });

      await runCheck(results, page, watcher, 'confirm-modal-hardening',
        'ConfirmModal focuses Cancel, traps Tab, locks/shows 执行中… while busy, and keeps modal open with alert on HTTP 500', async () => {
          const resetGate = deferred();
          const resetHandler = async route => {
            await resetGate.promise;
            await route.fulfill({
              status: 500,
              contentType: 'application/json',
              body: JSON.stringify({ ok: false, error: 'injected reset 500' }),
            });
          };
          await page.route('**/api/settings/reset', resetHandler);
          try {
            await allowHttpErrors(page, [500], async () => {
              const card = page.locator('[data-setting-key="reply.wakeQuietMs"]').first();
              await card.getByRole('button', { name: '恢复默认' }).click();

              const dialog = page.getByRole('dialog');
              await dialog.waitFor({ state: 'visible', timeout: 5000 });
              const cancelBtn = dialog.getByRole('button', { name: '取消' });
              const confirmBtn = dialog.getByRole('button', { name: '确认恢复' });

              assert.equal(await cancelBtn.evaluate(el => el === document.activeElement), true, 'Cancel not auto-focused');
              await page.keyboard.press('Tab');
              assert.equal(await confirmBtn.evaluate(el => el === document.activeElement), true, 'Tab did not move to Confirm');
              await page.keyboard.press('Tab');
              assert.equal(await cancelBtn.evaluate(el => el === document.activeElement), true, 'Tab did not wrap to Cancel');
              await page.keyboard.press('Shift+Tab');
              assert.equal(await confirmBtn.evaluate(el => el === document.activeElement), true, 'Shift+Tab did not wrap to Confirm');

              await confirmBtn.click();
              const busyBtn = dialog.getByRole('button', { name: '执行中…' });
              await busyBtn.waitFor({ state: 'visible', timeout: 5000 });
              assert.equal(await busyBtn.isDisabled(), true);
              assert.equal(await cancelBtn.isDisabled(), true);

              await page.keyboard.press('Escape');
              assert.equal(await dialog.isVisible(), true, 'Escape dismissed busy ConfirmModal');

              resetGate.resolve();
              const alertBox = dialog.getByRole('alert');
              await alertBox.waitFor({ state: 'visible', timeout: 8000 });
              assert.match(await alertBox.textContent() ?? '', /injected reset 500/);
              assert.equal(await dialog.isVisible(), true);
              assert.equal(await cancelBtn.isEnabled(), true);
              assert.equal(await confirmBtn.isEnabled(), true);

              await cancelBtn.click();
              await dialog.waitFor({ state: 'hidden', timeout: 5000 });
            }, '/api/settings/reset');
          } finally {
            await page.unroute('**/api/settings/reset', resetHandler);
          }
        });

      await runCheck(results, page, watcher, 'settings-translation-coverage',
        'The Chinese catalogue describes exactly the global settings served by Rust', async () => {
          await openPage(page, canonical, '/settings', pages.settings);
          const { settings } = await fixture.api('/api/settings');
          const names = JSON.parse(await readFile(
            new URL('../../../her-ui/src/catalog/settingNames.json', import.meta.url), 'utf8',
          ));
          const keys = entries => entries.map(entry => entry.key).sort();
          assert.deepEqual(keys(names.settings), keys(settings));
          assert.deepEqual(keys(names.groups), [...new Set(settings.map(item => item.group))].sort());
          const cards = page.locator('main [data-setting-key]');
          await cards.first().waitFor({ state: 'visible' });
          const labels = await cards.evaluateAll(rows => rows.map(row => [row.dataset.settingKey, row.innerText]));
          assert.equal(labels.length, settings.length);
          const displayed = new Map(labels);
          for (const { key, label } of names.settings) {
            assert(displayed.get(key)?.includes(label), `Missing Chinese title for ${key}`);
          }
          const password = page.locator('main [data-setting-key="console.administratorPassword"]');
          assert.equal(await password.locator('input, textarea, select, [role="switch"]').count(), 0);
        });

      await runCheck(results, page, watcher, 'settings-search-palette-keys',
        'All Settings and Ctrl+K return the same live setting keys', async () => {
          await openPage(page, canonical, '/settings', pages.settings);
          const { settings } = await fixture.api('/api/settings');
          const catalogue = new Set(settings.map(({ key }) => key));
          const search = page.getByPlaceholder('搜索设置键名、标签、说明或分组…');
          const palette = page.getByRole('combobox', { name: '全局命令搜索' });
          const readKeys = locator => locator.evaluateAll(nodes => nodes.map(node => node.dataset.settingKey).sort());
          const cases = [
            ['socialV2.voice.enabled', 'socialV2.voice.enabled'],
            ['socialV2.tools.sendVoice', 'socialV2.tools.sendVoice'],
            ['SOCIALV2.voice.tts.enabled', 'socialV2.voice.tts.enabled'],
            ['语音合成 SYNTHESIS yyhc', 'socialV2.voice.tts.enabled', 'socialV2.voice.tts.timeoutMs'],
            ['语音合成 SYNTHESIS 开关 yyhc', 'socialV2.voice.tts.enabled'],
            ['fsyygj', 'socialV2.tools.sendVoice'],
            ['语音发送权限', 'socialV2.voice.enabled'],
          ];
          for (const [query, ...expected] of cases) {
            for (const key of expected) assert(catalogue.has(key), `Missing setting ${key}`);
            await search.fill(query);
            await page.locator(`main [data-setting-key="${expected[0]}"]`).waitFor({ state: 'visible' });
            const rows = await readKeys(page.locator('main [data-setting-key]'));
            assert.deepEqual(rows, expected, query);
            await page.keyboard.press('Control+k');
            await palette.fill(query);
            await page.locator(`[role="option"][data-setting-key="${expected[0]}"]`).waitFor({ state: 'visible' });
            assert.deepEqual(await readKeys(page.locator('[role="option"][data-setting-key]')), rows, query);
            await page.keyboard.press('Escape');
            await palette.waitFor({ state: 'hidden' });
          }
        });

      await runCheck(results, page, watcher, 'behavior-tools-search',
        'Behavior shows actual tool counts and clears a miss by keyboard', async () => {
          await openPage(page, canonical, '/behavior', pages.behavior);
          const { settings } = await fixture.api('/api/settings');
          const expected = settings.filter(item => item.group === 'tools').map(item => item.key).sort();
          const search = page.getByPlaceholder('搜索 tools.* 键名或说明…');
          const tools = page.locator('main [data-tool-key]');
          const readKeys = () => tools.evaluateAll(nodes => nodes.map(node => node.dataset.toolKey).sort());
          const count = n => page.getByText(`显示 ${n} / ${expected.length} 项`, { exact: true });
          await count(expected.length).waitFor({ state: 'visible' });
          assert.deepEqual(await readKeys(), expected);
          for (const query of ['发送语音 fsyygj', 'socialV2.tools.sendVoice', '工具开关 sendvoice']) {
            await search.fill(query);
            await count(1).waitFor({ state: 'visible' });
            assert.deepEqual(await readKeys(), ['socialV2.tools.sendVoice']);
          }
          await search.fill('socialV2.voice.enabled');
          await count(0).waitFor({ state: 'visible' });
          await search.press('Tab');
          const clear = page.getByRole('button', { name: '清空筛选' });
          assert(await clear.evaluate(el => el === document.activeElement));
          await page.keyboard.press('Enter');
          await count(expected.length).waitFor({ state: 'visible' });
          assert.equal(await search.inputValue(), '');
          assert.deepEqual(await readKeys(), expected);
        });

      await runCheck(results, page, watcher, 'ctrl-s-precedence',
        'Ctrl+S saves dirty setting InspectorDrawer before page StickySaveBar and calls preventDefault', async () => {
          await openPage(page, canonical, '/settings', pages.settings);
          const { settings } = await fixture.api('/api/settings');
          const original = settings.find(({ key }) => key === 'reply.wakeQuietMs');
          assert(typeof original?.editRevision === 'string' && original.editRevision.length > 0,
            'Expected the settings catalogue to supply an edit revision before opening the drawer');

          const modelCard = page.locator('[data-setting-key="harness.model"]').first();
          const modelInput = modelCard.locator('input[type="text"]').first();
          await modelInput.fill('ctrl-s-page-draft');
          const stickySaveLabel = page.getByText('全局设置有 1 项未保存更改');
          await stickySaveLabel.waitFor({ state: 'visible', timeout: 5000 });

          const quietCard = page.locator('[data-setting-key="reply.wakeQuietMs"]').first();
          await quietCard.getByRole('button', { name: '详情抽屉' }).click();
          const drawer = page.getByRole('complementary', { name: '右侧详情检视抽屉' });
          await drawer.waitFor({ state: 'visible', timeout: 5000 });
          const drawerInput = drawer.locator('input[type="number"]').first();
          assert.equal(await drawerInput.inputValue(), String(original.value));
          await drawerInput.fill('3005');
          await drawer.getByText('有未保存的更改').waitFor({ state: 'visible', timeout: 5000 });

          const posted = [];
          const onRequest = req => {
            if (req.method() === 'POST' && new URL(req.url()).pathname === '/api/settings/set') {
              posted.push(req.postDataJSON());
            }
          };
          page.on('request', onRequest);
          try {
            await page.evaluate(() => {
              window.__herCtrlSPrevented = false;
              window.__herCtrlSListener = ev => {
                if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === 's') {
                  window.__herCtrlSPrevented = ev.defaultPrevented;
                }
              };
              window.addEventListener('keydown', window.__herCtrlSListener, false);
            });
            await Promise.all([
              page.waitForResponse(res => res.request().method() === 'POST'
                && new URL(res.url()).pathname === '/api/settings/set' && res.status() === 200),
              page.keyboard.press('Control+s'),
            ]);
            const prevented = await page.evaluate(() => {
              window.removeEventListener('keydown', window.__herCtrlSListener, false);
              return window.__herCtrlSPrevented;
            });
            assert.equal(prevented, true, 'Ctrl+S did not call preventDefault()');
            await drawer.getByText('与服务端同步').waitFor({ state: 'visible', timeout: 5000 });
            assert.deepEqual(posted, [{ setting: original.key, value: 3005, expectedRevision: original.editRevision }]);
            assert.equal(await stickySaveLabel.isVisible(), true, 'Page StickySaveBar should still be dirty');
            assert.equal(await modelInput.inputValue(), 'ctrl-s-page-draft');
            const { settings: savedSettings } = await fixture.api('/api/settings');
            assert.equal(savedSettings.find(({ key }) => key === original.key)?.value, 3005);
          } finally {
            page.off('request', onRequest);
          }

          await drawer.getByRole('button', { name: '关闭抽屉' }).click();
          await drawer.waitFor({ state: 'hidden', timeout: 5000 });
          await fixture.api('/api/settings/reset', { setting: 'reply.wakeQuietMs' });
        });

      await runCheck(results, page, watcher, 'toast-lifted',
        'ToastHost uses bottom-16 and sits above StickySaveBar without overlap', async () => {
          await openPage(page, canonical, '/settings', pages.settings);
          const modelCard = page.locator('[data-setting-key="harness.model"]').first();
          await modelCard.locator('input[type="text"]').first().fill('toast-page-draft');
          const saveBar = page.locator('div.fixed.bottom-0').filter({ hasText: '全局设置有 1 项未保存更改' });
          await saveBar.waitFor({ state: 'visible', timeout: 5000 });

          const quietCard = page.locator('[data-setting-key="reply.wakeQuietMs"]').first();
          await quietCard.getByRole('button', { name: '详情抽屉' }).click();
          const drawer = page.getByRole('complementary', { name: '右侧详情检视抽屉' });
          await drawer.waitFor({ state: 'visible', timeout: 5000 });
          await drawer.locator('input[type="number"]').first().fill('3007');
          const drawerSaveBtn = drawer.getByRole('button', { name: '保存', exact: true });
          await page.waitForFunction(btn => !btn.disabled, await drawerSaveBtn.elementHandle(), { timeout: 5000 });
          await Promise.all([
            page.waitForResponse(res => res.request().method() === 'POST'
              && new URL(res.url()).pathname === '/api/settings/set' && res.status() === 200),
            drawerSaveBtn.click(),
          ]);
          await drawer.getByText('与服务端同步').waitFor({ state: 'visible', timeout: 5000 });

          const toastHost = page.locator('[aria-live="polite"]').first();
          const toastCard = toastHost.getByRole('status').filter({ hasText: '已保存设置 reply.wakeQuietMs' });
          await toastCard.waitFor({ state: 'visible', timeout: 5000 });

          const cls = await toastHost.getAttribute('class') ?? '';
          assert(cls.includes('bottom-16'), `Expected bottom-16 on ToastHost, got: ${cls}`);
          const toastBox = await toastHost.boundingBox();
          const saveBarBox = await saveBar.boundingBox();
          assert(toastBox && saveBarBox, 'Missing boundingBox for ToastHost or StickySaveBar');
          assert(toastBox.y + toastBox.height <= saveBarBox.y + 1,
            `ToastHost (${toastBox.y + toastBox.height}) overlaps StickySaveBar (${saveBarBox.y})`);

          await drawer.getByRole('button', { name: '关闭抽屉' }).click();
          await drawer.waitFor({ state: 'hidden', timeout: 5000 });
          await saveBar.getByRole('button', { name: '放弃', exact: true }).click();
          await saveBar.waitFor({ state: 'hidden', timeout: 5000 });
          await fixture.api('/api/settings/reset', { setting: 'reply.wakeQuietMs' });
        });

      await runCheck(results, page, watcher, 'command-palette-scroll',
        'Ctrl+K palette exposes combobox/listbox/aria-activedescendant and scrolls active option into view', async () => {
          await page.keyboard.press('Control+k');
          const dialog = page.getByRole('dialog', { name: '全局命令搜索' });
          await dialog.waitFor({ state: 'visible', timeout: 5000 });
          const combobox = dialog.getByRole('combobox');
          const listbox = dialog.getByRole('listbox');
          await combobox.waitFor({ state: 'visible', timeout: 5000 });
          await listbox.waitFor({ state: 'visible', timeout: 5000 });

          assert.equal(await combobox.getAttribute('aria-controls'), await listbox.getAttribute('id'));
          assert(await combobox.getAttribute('aria-activedescendant'), 'Missing initial aria-activedescendant');

          for (let i = 0; i < 11; i++) {
            await page.keyboard.press('ArrowDown');
          }
          const activeId = await combobox.getAttribute('aria-activedescendant');
          assert(activeId, 'Missing aria-activedescendant after ArrowDown');
          const metrics = await listbox.evaluate((lb, id) => {
            const opt = document.getElementById(id);
            if (!opt) return null;
            const lbRect = lb.getBoundingClientRect();
            const optRect = opt.getBoundingClientRect();
            return {
              scrollTop: lb.scrollTop,
              scrollHeight: lb.scrollHeight,
              clientHeight: lb.clientHeight,
              lbTop: lbRect.top,
              lbBottom: lbRect.bottom,
              optTop: optRect.top,
              optBottom: optRect.bottom,
            };
          }, activeId);
          assert(metrics, `Active option #${activeId} not found in DOM`);
          assert(metrics.scrollHeight > metrics.clientHeight, 'Listbox did not overflow for scroll check');
          assert(metrics.scrollTop > 0, `Expected listbox scrollTop > 0, got ${metrics.scrollTop}`);
          assert(metrics.optTop >= metrics.lbTop - 1 && metrics.optBottom <= metrics.lbBottom + 1,
            `Active option (${metrics.optTop}..${metrics.optBottom}) outside listbox (${metrics.lbTop}..${metrics.lbBottom})`);

          await page.keyboard.press('Escape');
          await dialog.waitFor({ state: 'hidden', timeout: 5000 });
        });

      await runCheck(results, page, watcher, 'overlay-stacking-order',
        'Overlays follow drawer < palette < modal < toast z-index ladder and hit-test above scrims', async () => {
          await openPage(page, canonical, '/settings', pages.settings);
          const quietCard = page.locator('[data-setting-key="reply.wakeQuietMs"]').first();
          await quietCard.getByRole('button', { name: '详情抽屉' }).click();
          const drawer = page.getByRole('complementary', { name: '右侧详情检视抽屉' });
          await drawer.waitFor({ state: 'visible', timeout: 5000 });
          const zDrawer = await drawer.evaluate(el => Number(getComputedStyle(el).zIndex));
          assert.equal(zDrawer, 30, `Expected InspectorDrawer z-index 30, got ${zDrawer}`);

          const drawerBox = await drawer.boundingBox();
          assert(drawerBox, 'Missing boundingBox for InspectorDrawer');
          const resetButtons = page.locator('main [data-setting-key]').getByRole('button', { name: '恢复默认' });
          const resetCount = await resetButtons.count();
          let pickedReset = null;
          for (let i = 0; i < resetCount; i += 1) {
            const candidate = resetButtons.nth(i);
            const box = await candidate.boundingBox();
            if (box && box.width > 0 && box.height > 0 && box.x + box.width < drawerBox.x - 4) {
              pickedReset = candidate;
              break;
            }
          }
          assert(pickedReset, 'No visible 恢复默认 button found outside InspectorDrawer');
          await pickedReset.scrollIntoViewIfNeeded();

          await drawer.locator('input[type="number"]').first().fill('3009');
          const drawerSaveBtn = drawer.getByRole('button', { name: '保存', exact: true });
          await page.waitForFunction(btn => !btn.disabled, await drawerSaveBtn.elementHandle(), { timeout: 5000 });
          await Promise.all([
            page.waitForResponse(res => res.request().method() === 'POST'
              && new URL(res.url()).pathname === '/api/settings/set' && res.status() === 200),
            drawerSaveBtn.click(),
          ]);
          await drawer.getByText('与服务端同步').waitFor({ state: 'visible', timeout: 5000 });

          const toastHost = page.locator('[aria-live="polite"]').first();
          const toastCard = toastHost.getByRole('status').filter({ hasText: '已保存设置 reply.wakeQuietMs' });
          await toastCard.waitFor({ state: 'visible', timeout: 5000 });
          const footer = await drawer.locator('footer').boundingBox();
          const notification = await toastHost.boundingBox();
          assert(footer && notification && notification.y + notification.height <= footer.y,
            'The success notification must leave the inspector footer clickable');
          const zToast = await toastHost.evaluate(el => Number(getComputedStyle(el).zIndex));
          assert.equal(zToast, 70, `Expected ToastHost z-index 70, got ${zToast}`);

          await pickedReset.click();

          const modalDialog = page.locator('[role="dialog"]:not([aria-label="全局命令搜索"])').first();
          await modalDialog.waitFor({ state: 'visible', timeout: 5000 });
          const zModal = await modalDialog.evaluate(el => Number(getComputedStyle(el).zIndex));
          assert.equal(zModal, 60, `Expected ConfirmModal z-index 60, got ${zModal}`);

          await toastCard.waitFor({ state: 'visible', timeout: 5000 });
          const toastBox = await toastCard.boundingBox();
          assert(toastBox, 'Missing boundingBox for ToastCard');
          const toastHit = await page.evaluate(({ x, y }) => {
            const hit = document.elementFromPoint(x, y);
            const hostEl = document.querySelector('[aria-live="polite"]');
            const modalEl = document.querySelector('[role="dialog"]:not([aria-label="全局命令搜索"])');
            const drawerEl = document.querySelector('aside[aria-label="右侧详情检视抽屉"]');
            return {
              inToast: Boolean(hit && hostEl && hostEl.contains(hit)),
              inModal: Boolean(hit && modalEl && modalEl.contains(hit)),
              inDrawer: Boolean(hit && drawerEl && drawerEl.contains(hit)),
            };
          }, { x: toastBox.x + toastBox.width / 2, y: toastBox.y + toastBox.height / 2 });
          assert.equal(toastHit.inToast, true, 'elementFromPoint at ToastCard center did not hit ToastHost');
          assert.equal(toastHit.inModal, false, 'elementFromPoint at ToastCard center hit ConfirmModal');
          assert.equal(toastHit.inDrawer, false, 'elementFromPoint at ToastCard center hit InspectorDrawer');

          await page.keyboard.press('Control+k');
          const paletteDialog = page.getByRole('dialog', { name: '全局命令搜索' });
          await paletteDialog.waitFor({ state: 'visible', timeout: 5000 });
          const zPalette = await paletteDialog.evaluate(el => Number(getComputedStyle(el).zIndex));
          assert.equal(zPalette, 50, `Expected CommandPalette z-index 50, got ${zPalette}`);
          await page.keyboard.press('Tab');
          assert.ok(await modalDialog.evaluate(el => el.contains(document.activeElement)),
            'Opening the palette behind a confirmation must keep Tab in the confirmation');
          assert(
            zToast > zModal && zModal > zPalette && zPalette > zDrawer,
            `Expected zToast (${zToast}) > zModal (${zModal}) > zPalette (${zPalette}) > zDrawer (${zDrawer})`,
          );

          const modalPanel = modalDialog.locator('div.relative').first();
          const modalPanelBox = await modalPanel.boundingBox();
          assert(modalPanelBox, 'Missing boundingBox for ConfirmModal panel');
          const modalHit = await page.evaluate(({ x, y }) => {
            const hit = document.elementFromPoint(x, y);
            const modalEl = document.querySelector('[role="dialog"]:not([aria-label="全局命令搜索"])');
            const paletteEl = document.querySelector('[role="dialog"][aria-label="全局命令搜索"]');
            const drawerEl = document.querySelector('aside[aria-label="右侧详情检视抽屉"]');
            return {
              inModal: Boolean(hit && modalEl && modalEl.contains(hit)),
              inPalette: Boolean(hit && paletteEl && paletteEl.contains(hit)),
              inDrawer: Boolean(hit && drawerEl && drawerEl.contains(hit)),
            };
          }, { x: modalPanelBox.x + modalPanelBox.width / 2, y: modalPanelBox.y + modalPanelBox.height / 2 });
          assert.equal(modalHit.inModal, true, 'elementFromPoint at ConfirmModal center did not hit modal');
          assert.equal(modalHit.inPalette, false, 'elementFromPoint at ConfirmModal center hit CommandPalette');
          assert.equal(modalHit.inDrawer, false, 'elementFromPoint at ConfirmModal center hit drawer');

          const overlayDrawerBox = await drawer.boundingBox();
          assert(overlayDrawerBox, 'Missing boundingBox for InspectorDrawer');
          const drawerHit = await page.evaluate(({ x, y }) => {
            const hit = document.elementFromPoint(x, y);
            const modalEl = document.querySelector('[role="dialog"]:not([aria-label="全局命令搜索"])');
            const drawerEl = document.querySelector('aside[aria-label="右侧详情检视抽屉"]');
            return {
              inModal: Boolean(hit && modalEl && modalEl.contains(hit)),
              inDrawer: Boolean(hit && drawerEl && drawerEl.contains(hit)),
            };
          }, { x: overlayDrawerBox.x + overlayDrawerBox.width / 2, y: overlayDrawerBox.y + overlayDrawerBox.height / 2 });
          assert.equal(drawerHit.inModal, true, 'elementFromPoint inside InspectorDrawer was not intercepted by ConfirmModal backdrop/dialog');
          assert.equal(drawerHit.inDrawer, false, 'elementFromPoint inside InspectorDrawer hit drawer instead of ConfirmModal');

          await modalDialog.getByRole('button', { name: '取消' }).click();
          await modalDialog.waitFor({ state: 'hidden', timeout: 5000 });
          await page.waitForFunction(() => document.activeElement?.getAttribute('role') === 'combobox');
          await page.keyboard.press('Escape');
          await paletteDialog.waitFor({ state: 'hidden', timeout: 5000 });
          await drawer.getByRole('button', { name: '关闭抽屉' }).click();
          await drawer.waitFor({ state: 'hidden', timeout: 5000 });
          await fixture.api('/api/settings/reset', { setting: 'reply.wakeQuietMs' });
        });

      await runCheck(results, page, watcher, 'input-focus-visible',
        'Keyboard Tab activates :focus-visible ring on input, select, textarea and distinguishes invalid focus color', async () => {
          await openPage(page, canonical, '/settings', pages.settings);
          const readFocusState = () => page.evaluate(() => {
            const el = document.activeElement;
            if (!el) return null;
            const style = getComputedStyle(el);
            return {
              tagName: el.tagName,
              type: el.getAttribute('type'),
              ariaInvalid: el.getAttribute('aria-invalid'),
              focusVisible: el.matches(':focus-visible'),
              outlineStyle: style.outlineStyle,
              outlineWidth: parseFloat(style.outlineWidth || '0'),
              outlineColor: style.outlineColor,
              boxShadow: style.boxShadow,
            };
          });

          const assertVisibleFocus = (state, label) => {
            assert(state, `Missing activeElement for ${label}`);
            assert.equal(state.focusVisible, true, `Expected :focus-visible on ${label}`);
            const hasOutline = state.outlineStyle !== 'none' && state.outlineWidth >= 2;
            assert(
              hasOutline,
              `Expected visible :focus-visible outline on ${label}, got outline=${state.outlineStyle} ${state.outlineWidth}px`,
            );
          };

          // 1. Text input via Tab from preceding 恢复默认 button
          const modelCard = page.locator('[data-setting-key="harness.model"]').first();
          const modelResetBtn = modelCard.getByRole('button', { name: '恢复默认' });
          await modelResetBtn.scrollIntoViewIfNeeded();
          await modelResetBtn.focus();
          await page.keyboard.press('Tab');
          const textFocus = await readFocusState();
          assert.equal(textFocus?.tagName, 'INPUT', 'Tab did not land on harness.model text input');
          assertVisibleFocus(textFocus, 'text input');

          // 2. Select control via Tab from preceding 恢复默认 button
          const selectCard = page.locator('main [data-setting-key]').filter({ has: page.locator('select') }).first();
          const selectResetBtn = selectCard.getByRole('button', { name: '恢复默认' });
          await selectResetBtn.scrollIntoViewIfNeeded();
          await selectResetBtn.focus();
          await page.keyboard.press('Tab');
          const selectFocus = await readFocusState();
          assert.equal(selectFocus?.tagName, 'SELECT', 'Tab did not land on SettingField select');
          assertVisibleFocus(selectFocus, 'select');

          // 3. Textarea via Tab from preceding 恢复默认 button
          const routesCard = page.locator('[data-setting-key="harness.routes"]').first();
          const routesResetBtn = routesCard.getByRole('button', { name: '恢复默认' });
          await routesResetBtn.scrollIntoViewIfNeeded();
          await routesResetBtn.focus();
          await page.keyboard.press('Tab');
          const textareaFocus = await readFocusState();
          assert.equal(textareaFocus?.tagName, 'TEXTAREA', 'Tab did not land on harness.routes textarea');
          assertVisibleFocus(textareaFocus, 'textarea');

          // 4. Number input valid vs invalid (aria-invalid="true") focus color comparison
          const quietCard = page.locator('[data-setting-key="reply.wakeQuietMs"]').first();
          const quietResetBtn = quietCard.getByRole('button', { name: '恢复默认' });
          const quietInput = quietCard.locator('input[type="number"]').first();
          await quietResetBtn.scrollIntoViewIfNeeded();
          await quietResetBtn.focus();
          await page.keyboard.press('Tab');
          const validNumFocus = await readFocusState();
          assert.equal(validNumFocus?.tagName, 'INPUT', 'Tab did not land on reply.wakeQuietMs number input');
          assertVisibleFocus(validNumFocus, 'valid number input');

          await quietInput.fill('0');
          assert.equal(await quietInput.getAttribute('aria-invalid'), 'true');
          await quietResetBtn.focus();
          await page.keyboard.press('Tab');
          const invalidNumFocus = await readFocusState();
          assert.equal(invalidNumFocus?.tagName, 'INPUT', 'Tab did not land on invalid number input');
          assert.equal(invalidNumFocus?.ariaInvalid, 'true');
          assertVisibleFocus(invalidNumFocus, 'invalid number input');
          assert.notEqual(
            invalidNumFocus.outlineColor,
            validNumFocus.outlineColor,
            `Expected invalid outlineColor (${invalidNumFocus.outlineColor}) to differ from valid (${validNumFocus.outlineColor})`,
          );

          const saveBar = page.locator('div.fixed.bottom-0').filter({ hasText: '全局设置有 1 项未保存更改' });
          await saveBar.getByRole('button', { name: '放弃', exact: true }).click();
          await saveBar.waitFor({ state: 'hidden', timeout: 5000 });
        });

      await runCheck(results, page, watcher, 'behavior-rule-links',
        'Navigate from Behavior with one keyboard discard decision', () =>
          verifyBehaviorLinks(page, () => openPage(page, canonical, '/behavior', pages.behavior)));

      await runCheck(results, page, watcher, 'schedule-keyboard',
        'Atomic schedule, midnight boundary, history and keyboard retry', async () => {
          await openPage(page, canonical, '/schedule', pages.schedule);
          await allowHttpErrors(page, [409], () => verifySchedule(page, fixture.api), '/api/settings/schedule');
        });

      await runCheck(results, page, watcher, 'palette-setting-keyboard',
        'Keyboard traversal, composition and expiry in the settings palette', async () => {
          await openPage(page, canonical, '/settings', pages.settings);
          await verifyPalette(page, fixture, allowHttpErrors);
        });

      await runCheck(results, page, watcher, 'rules-post-commit-read',
        'Rule history read failure keeps the committed switch and retry only reads', async () => {
          await openPage(page, canonical, '/rules', pages.rules);
          await verifyRuleHistory(page);
        });

      await runCheck(results, page, watcher, 'mode-two-browsers',
        'Refuse, recover and preserve mode outcomes across two sessions and independent setting saves', async () => {
          await withPage(browser, viewport, fixture.origin, async peer => {
            const peerWatcher = attachIssueWatchers(peer);
            try {
              await openPage(page, canonical, '/behavior', pages.behavior);
              await openPage(peer, canonical, '/', pages.overview);
              await verifyModeTwoBrowsers(page, peer, fixture, allowHttpErrors, allowNetworkAborts);
              const issues = await peerWatcher.drain();
              assert.equal(issues.length, 0, issues.join('; '));
            } finally {
              peerWatcher.detach();
            }
          }, { storageState: authState });
        });

      await runCheck(results, page, watcher, 'retired-mode-repair',
        'Show repair only in Behavior and require deliberate confirmation against persisted state',
        () => verifyRetiredModeRepair(page, fixture, canonical, openPage, pages, allowHttpErrors));

      await runCheck(results, page, watcher, 'mid-edit-401-expiry',
        'HTTP 401 during settings save redirects to /login?next=... with expiry notice and 0 pageerror', async () => {
          await openPage(page, canonical, '/settings', pages.settings);
          await page.locator('[data-setting-key="harness.model"] input[type="text"]').first().fill('mid-edit-401-draft');
          const saveBtn = page.getByRole('button', { name: '保存', exact: true });
          await saveBtn.waitFor({ state: 'visible', timeout: 5000 });

          const unauthHandler = route => route.fulfill({
            status: 401,
            contentType: 'application/json',
            body: JSON.stringify({ ok: false, error: 'unauthorized' }),
          });
          const held = deferred();
          const pendingStatus = async route => {
            await held.promise;
            await route.fulfill({ json: { mode: 'closed-agent', socialV2Paused: true } });
          };
          await page.route('**/api/status', pendingStatus);
          await page.route('**/api/settings/set', unauthHandler);
          try {
            await allowHttpErrors(page, [401], async () => {
              const [older] = await Promise.all([
                page.waitForRequest('**/api/status'),
                page.evaluate(() => document.dispatchEvent(new Event('visibilitychange'))),
              ]);
              await saveBtn.click();
              await page.waitForURL(url => url.pathname === '/login', { timeout: 8000 });
              const current = new URL(page.url());
              assert.equal(current.searchParams.get('next'), '/settings');
              await page.getByText('会话已过期，请重新登录').waitFor({ state: 'visible', timeout: 8000 });
              const delayed = page.waitForResponse(response => response.request() === older);
              held.resolve();
              await delayed;
              await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
              assert.equal(new URL(page.url()).pathname, '/login');
              assert.equal(await page.getByText('closed-agent', { exact: true }).count(), 0);
            }, '/api/settings/set');
          } finally {
            held.resolve();
            await page.unroute('**/api/status', pendingStatus);
            await page.unroute('**/api/settings/set', unauthHandler);
          }
        });
    } finally {
      page.__herFaultOnlyIds = null;
      watcher.detach();
    }
  }, { theme: 'light', storageState: authState });

  // os-theme-init: fresh context with dark OS colorScheme and NO localStorage.herTheme preset.
  const darkContext = await browser.newContext({
    viewport,
    colorScheme: 'dark',
    timezoneId: 'UTC',
    serviceWorkers: 'block',
    storageState: { cookies: authState.cookies, origins: [] },
  });
  try {
    await restrictToConsole(darkContext, fixture.origin);
    await darkContext.addInitScript(() => {
      if (!window.__herCspHooked) {
        window.__herCspHooked = true;
        window.__herCspViolations = [];
        document.addEventListener('securitypolicyviolation', ev => {
          window.__herCspViolations.push(`${ev.violatedDirective}:${ev.blockedURI}`);
        });
      }
    });
    const darkPage = await darkContext.newPage();
    darkPage.setDefaultTimeout(8000);
    darkPage.setDefaultNavigationTimeout(8000);
    darkPage.__herFaultOnlyIds = only ? new Set(only) : null;
    const watcher = attachIssueWatchers(darkPage);
    try {
      await runCheck(results, darkPage, watcher, 'os-theme-init',
        'Fresh dark OS colorScheme context with unset localStorage.herTheme initializes html.dark', async () => {
          const nav = await darkPage.goto(`${canonical}/`, { waitUntil: 'domcontentloaded' });
          assert.equal(nav?.status(), 200);
          await darkPage.locator('h1').filter({ hasText: '总览' }).waitFor({ state: 'visible', timeout: 8000 });
          const storedTheme = await darkPage.evaluate(() => window.localStorage.getItem('herTheme'));
          assert.equal(storedTheme, null, `Expected unset localStorage.herTheme, got ${storedTheme}`);
          const hasDark = await darkPage.evaluate(() => document.documentElement.classList.contains('dark'));
          assert.equal(hasDark, true, 'Expected documentElement.classList.contains("dark") === true');
        });
      await runCheck(results, darkPage, watcher, 'timing-reset-undo',
        'Restore one default and refuse stale or colliding undo before a verified retry', async () => {
          await allowHttpErrors(darkPage, [409], () => verifyTimingRestore(
            darkPage, fixture.api, () => openPage(darkPage, canonical, '/settings', pages.settings),
          ), '/api/settings/undo');
        });
      await runCheck(results, darkPage, watcher, 'timing-restart',
        'Preserve timing revisions, history and backup policy across a real fixture restart', async () => {
          await darkPage.goto('about:blank');
          await verifyTimingRestart(fixture);
        });
    } finally {
      watcher.detach();
    }
  } finally {
    await darkContext.close();
  }

  const runIsolated = async (id, label, pageRoute, peerRoute, execute) => {
    if (only && !new Set(only).has(id)) return;
    try {
      if (!withFreshFixture) throw new Error('fresh fixture factory is unavailable');
      await withFreshFixture(async (fresh) => {
        const freshUrl = new URL(fresh.origin);
        freshUrl.hostname = 'her.localhost';
        const freshCanonical = freshUrl.origin;
        const freshAuth = await setupAuth(
          browser, viewport, fresh, freshCanonical, withPage, CONSOLE_TOKEN,
        );
        const withObservedPage = (fn) => withPage(browser, viewport, fresh.origin, async target => {
          const targetWatcher = attachIssueWatchers(target);
          try {
            await allowHttpErrors(target, [503], async () => {
              await fn(target);
              const issues = await targetWatcher.drain();
              assert.equal(issues.length, 0, issues.join('; '));
            }, INDEPENDENT_POLL_SCOPE);
          } finally {
            targetWatcher.detach();
          }
        }, { theme: 'light', storageState: freshAuth });

        await withObservedPage(async page => {
          await openPage(page, freshCanonical, pageRoute.route, pageRoute);
          await withObservedPage(async peer => {
            await openPage(peer, freshCanonical, peerRoute.route, peerRoute);
            await execute(page, peer, fresh, freshCanonical);
          });
        });
      });
      results.push({ id, label, status: 'pass' });
    } catch (error) {
      results.push({ id, label, status: 'fail', detail: errorMessage(error) });
    }
  };

  const scheduleTarget = { methods: ['POST'], exactPaths: ['/api/settings/schedule'] };
  const backupTarget = { methods: ['POST'], exactPaths: ['/api/backups/settings'] };

  await runIsolated('schedule-two-browsers',
    'Review competing Schedule, Settings, Memory and drawer drafts in two browsers',
    pages.schedule,
    pages.schedule,
    async (page, peer, fresh, freshCanonical) => {
      await allowHttpErrors(page, [409], () => allowHttpErrors(peer, [409],
        () => verifyScheduleRace(page, peer, fresh.api), scheduleTarget), scheduleTarget);
      await Promise.all([
        openPage(page, freshCanonical, '/settings', pages.settings),
        openPage(peer, freshCanonical, '/memory', pages.memory),
      ]);
      await allowHttpErrors(page, [409], () => allowHttpErrors(peer, [409],
        () => verifySharedEditors(page, peer, fresh.api), scheduleTarget), scheduleTarget);
    });

  await runIsolated('backup-schedule-conflicts',
    'Backups and Schedule refuse stale changes in both directions',
    pages.system,
    pages.schedule,
    async (page, peer, fresh) => {
      await allowHttpErrors(page, [409], () => allowHttpErrors(peer, [409],
        () => verifyBackupRace(page, peer, fresh.api), scheduleTarget), backupTarget);
    });

  return results;
}
