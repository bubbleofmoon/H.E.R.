import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import { request as httpRequest } from 'node:http';
import path from 'node:path';
import { GROUP2_KEY, GROUP_KEY } from './fixture.mjs';
import { normalizeHttpAllowanceRule } from './httpAllowance.mjs';
import { OWNER, TOKENS } from '../fixtures/rust-world.mjs';

export const unavailablePages = {};

export const pages = {
  overview: { route: '/', marker: 'h1', heading: '总览', ready: ['/api/status', '/api/pending'] },
  conversations: {
    route: '/conversations', marker: 'table tbody tr', heading: '会话', ready: ['/api/socialV2/states'],
  },
  persona: { route: '/persona', marker: 'h1', heading: '人设与提示词', ready: ['/api/personas'] },
  memory: { route: '/memory', marker: 'h1', heading: '记忆与知识', ready: [] },
  rules: { route: '/rules', marker: 'h1', heading: '规则集', ready: ['/api/rules'] },
  behavior: { route: '/behavior', marker: 'h1', heading: '参与模式与参数', ready: ['/api/status'] },
  models: { route: '/models', marker: 'h1', heading: '模型与用量', ready: ['/api/settings/models'] },
  settings: { route: '/settings', marker: 'h1', heading: '全部设置与变更历史', ready: ['/api/settings'] },
  schedule: { route: '/schedule', aliases: ['/tasks'], marker: 'h1', heading: '日程与任务', ready: ['/api/schedule'] },
  system: { route: '/system', marker: 'h1', heading: '运维与备份', ready: ['/api/schedule/tasks', '/api/health'] },
  audit: { route: '/audit', marker: 'h1', heading: '审计与恢复', ready: ['/api/audit/recent'] },
  auth: { route: '/login', marker: 'h1', heading: 'HER 控制台登录', ready: ['/api/auth/status'] },
  security: { route: '/security', marker: 'h1', heading: '权限与安全', ready: ['/api/whitelist', '/api/security'] },
};

export async function usable(control, enabled = false) {
  await control.waitFor({ state: 'visible', timeout: 8000 });
  if (enabled) await control.click({ trial: true });
}

function responseMatches(response, method, route) {
  const url = new URL(response.url());
  return response.request().method() === method
    && (typeof route === 'string' ? url.pathname === route : route.test(url.pathname + url.search));
}

export async function observe(page, method, route, action, status = 200, ok = status < 400, checkRequest) {
  const statuses = Array.isArray(status) ? status : [status];
  const [response] = await Promise.all([
    // Approval runs the full local faithfulness suite. Match its client budget
    // without changing the normal action, Undo or other response timeouts.
    page.waitForResponse(res => responseMatches(res, method, route),
      method === 'POST' && route === '/api/personas/suggestions/approve' ? { timeout: 15_000 } : undefined)
      .catch(error => { throw Error(`Waiting for ${method} ${route}: ${error.message}`); }),
    action(),
  ]);
  if (checkRequest) checkRequest(response.request());
  const body = await response.json();
  assert(body && typeof body === 'object' && !Array.isArray(body),
    `${method} ${route}: expected JSON object response`);
  assert(statuses.includes(response.status()),
    `${method} ${route}: expected HTTP ${statuses.join('|')}, got ${response.status()} ${JSON.stringify(body)}`);
  if (ok !== null && (ok === false || Object.hasOwn(body, 'ok'))) {
    assert.equal(body.ok, ok, `${method} ${route}: ${JSON.stringify(body)}`);
  }
  return body;
}

function click(page, control, method, route, status = 200, ok = (Array.isArray(status) ? status[0] : status) < 400, checkRequest) {
  return observe(page, method, route, async () => {
    await usable(control, true);
    await control.click();
  }, status, ok, checkRequest);
}

export async function verifyRuleHistory(page) {
  const sw = page.getByRole('switch', { name: '被冒犯时可回怼拒绝' });
  await usable(sw, true);
  const before = await sw.getAttribute('aria-checked');
  assert.ok(['true', 'false'].includes(before));
  const posts = [];
  const track = request => {
    if (request.method() === 'POST') posts.push(new URL(request.url()).pathname);
  };
  const failRead = route => route.fulfill({ status: 503, json: { ok: false, error: 'controlled read failure' } });
  page.on('request', track);
  await page.route('**/api/rules', failRead, { times: 1 });
  try {
    const saved = await allowHttpErrors(page, [503], async () => {
      const reply = await click(page, sw, 'POST', '/api/rules/toggle');
      await page.getByText(/规则变更历史暂不可用/).waitFor({ state: 'visible' });
      return reply;
    }, '/api/rules');
    assert.equal(saved.changed, true);
    assert.equal(saved.enabled, before === 'false');
    assert.equal(await sw.getAttribute('aria-checked'), String(saved.enabled));
    const retry = page.getByRole('alert').getByRole('button', { name: '重试' });
    const read = await click(page, retry, 'GET', '/api/rules');
    assert.equal(read.historyAvailable, true);
    assert.deepEqual(posts, ['/api/rules/toggle']);
    const entry = read.recentAudit[0];
    assert.deepEqual(entry, saved.rule.lastAudit);
    assert.equal(entry.setting, saved.id);
    assert.equal(entry.scope, 'global');
    assert.equal(entry.actor, 'administrator');
    assert.equal(entry.source, 'console');
    assert.equal(entry.new, saved.enabled);
    const row = page.locator('ol[aria-label="最近规则变更"] li').first();
    await row.getByText(`#${entry.entry}`, { exact: true }).waitFor({ state: 'visible' });
    const old = entry.old === null ? (entry.oldStoredNone ? '空值' : '未设置') : entry.old ? '开启' : '关闭';
    const text = await row.innerText();
    assert.ok(text.includes('administrator · console'));
    assert.ok(text.includes(`${old} → ${entry.new ? '开启' : '关闭'}`));
    const restored = await click(page, sw, 'POST', '/api/rules/toggle');
    assert.equal(restored.enabled, before === 'true');
    assert.equal(restored.rule.lastAudit.old, saved.enabled);
    await row.getByText(`#${restored.rule.lastAudit.entry}`, { exact: true }).waitFor({ state: 'visible' });
    assert.deepEqual(posts, ['/api/rules/toggle', '/api/rules/toggle']);
  } finally {
    page.off('request', track);
    await page.unroute('**/api/rules', failRead);
  }
}

async function confirmDialog(page, buttonLabel = /确认|批准|删除|清空|吊销|撤销|执行|重置|放弃|切换|开始导入|立即运行|立即备份|保存白名单/) {
  const dialog = page.locator('[role="dialog"]');
  await dialog.waitFor({ state: 'visible', timeout: 5000 });
  await dialog.getByRole('button', { name: buttonLabel }).last().click();
}

function clickConfirm(page, control, method, route, status = 200, labelRegex, checkRequest) {
  return observe(page, method, route, async () => {
    await usable(control, true);
    await control.click();
    await confirmDialog(page, labelRegex);
  }, status, (Array.isArray(status) ? status[0] : status) < 400, checkRequest);
}

async function switchTab(page, label) {
  const tab = page.getByRole('tab', { name: label });
  await usable(tab, true);
  await tab.click();
}

export async function allowHttpErrors(page, expectedStatuses, fn, scope = null) {
  const rule = normalizeHttpAllowanceRule(expectedStatuses, scope);
  const rules = Array.isArray(page.__herAllowedHttpErrors) ? page.__herAllowedHttpErrors : [];
  rules.push(rule);
  page.__herAllowedHttpErrors = rules;
  try {
    return await fn();
  } finally {
    const index = rules.indexOf(rule);
    if (index >= 0) rules.splice(index, 1);
    if (rules.length === 0) page.__herAllowedHttpErrors = null;
  }
}

export async function allowNetworkAborts(page, fn) {
  page.__herAllowNetworkAborts = true;
  try {
    return await fn();
  } finally {
    page.__herAllowNetworkAborts = false;
  }
}

export async function openPage(page, origin, route, spec, token) {
  if (page.url() !== 'about:blank') await page.goto('about:blank');
  const url = new URL(route, origin);
  if (token) url.searchParams.set('token', token);
  const reads = (spec.ready ?? []).map(r => page.waitForResponse(res => responseMatches(res, 'GET', r))
    .then(res => {
      assert.equal(res.status(), 200, `GET ${r} returned HTTP ${res.status()}`);
      return res;
    }));
  const [navigation] = await Promise.all([
    page.goto(url.toString(), { waitUntil: 'domcontentloaded' }),
    ...reads,
  ]);
  assert.equal(navigation?.status(), 200, `GET ${route}: console document`);
  if (token && url.hostname === '127.0.0.1') {
    await page.waitForFunction(() => !new URLSearchParams(window.location.search).has('token'), null, { timeout: 8000 });
    assert(await page.evaluate(value => sessionStorage.getItem('consoleToken') === value
      || localStorage.getItem('consoleToken') === value, token),
    'Desktop origin did not persist bearer token');
  }
  await page.waitForFunction(expected => window.location.pathname === expected, url.pathname, { timeout: 8000 });
  if (spec.heading) {
    await page.locator('h1').filter({ hasText: spec.heading }).first().waitFor({ state: 'visible', timeout: 10_000 });
  } else {
    await page.locator(spec.marker).first().waitFor({ state: 'visible', timeout: 10_000 });
  }
  await page.waitForLoadState('networkidle').catch(() => {});
}

async function selectSlangBatch(page) {
  const entry = page.getByRole('checkbox', { name: '选择黑话 reject-fixture', exact: true });
  await usable(entry);
  await page.getByRole('button', { name: '全选 / 取消 (0/1)', exact: true }).click();
  assert(await entry.isChecked(), 'The batch must contain the restored fixture entry');
}

const tomorrow = () => {
  const d = new Date(Date.now() + 24 * 60 * 60 * 1000);
  const pad = n => String(n).padStart(2, '0');
  return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}T${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}`;
};

const convRow = page => page.locator('table tbody tr').filter({ hasText: GROUP_KEY }).first();
const inspectorDrawer = page => page.getByRole('complementary', { name: '右侧详情检视抽屉' });
const personaCore = page => inspectorDrawer(page).getByLabel(/^人设核心 /);
const suggestionRow = (page, id) => page.getByRole('listitem').filter({ has: page.getByText(id, { exact: true }) });
const settingCard = (page, key) => page.locator('main div.rounded-md, main div.rounded-lg')
  .filter({ has: page.locator('code, .font-mono', { hasText: key }) }).first();

async function observeSpend(page, action) {
  const [series, summary, provider, attribution, recent] = await Promise.all([
    observe(page, 'GET', '/api/tokens/series', async () => {}),
    observe(page, 'GET', '/api/tokens/summary', async () => {}),
    observe(page, 'GET', '/api/tokens/by-provider', async () => {}),
    observe(page, 'GET', '/api/usage/attribution', async () => {}),
    observe(page, 'GET', '/api/tokens/recent', async () => {}),
    action(),
  ]);
  return { series, summary, provider, attribution, recent };
}

const spendSummaryRow = page => page.getByRole('table')
  .filter({ has: page.getByRole('columnheader', { name: '回合 / 步数', exact: true }) })
  .getByRole('row').filter({ hasText: GROUP_KEY });

const conversationSettingsPath = '/api/settings/conversations';
const conversationRoute = { key: 'conversation.route', label: '单会话模型路由', usesRevision: true };
const visualInput = { key: 'conversation.automaticVisualInput', label: '自动附带图片和视频', usesRevision: true };
const conversationOverrides = [
  [conversationRoute, 'second'],
  [visualInput, false],
  [{ key: 'conversation.search', label: '单会话检索限制', usesRevision: true }, 'off'],
  [{ key: 'conversation.temporary', label: '单会话临时模式', usesRevision: true }, true],
  [{ key: 'conversation.voiceTranscription', label: '单会话语音转文字' }, true],
  [{ key: 'conversation.voiceTts', label: '单会话语音合成' }, true],
  [{ key: 'conversation.forwardLongReplies', label: '单会话长回复合并转发' }, 'on'],
];

function checkedConversationSettings(view) {
  assert.equal(view.ok, true);
  assert.equal(view.storeError ?? null, null);
  const row = view.conversations.find(entry => entry.conversation === GROUP_KEY);
  assert.equal(row?.admitted, true, 'Expected the fixture conversation in the checked settings');
  return { settings: row.settings, revisions: view.editRevisions[GROUP_KEY] };
}

async function waitForConversationSettings(drawer) {
  // Voice and forwarding fields can look clean while the reload is still pending.
  await usable(drawer.getByLabel(conversationRoute.label).and(drawer.locator('select:enabled')));
  await drawer.getByText('有未保存的更改').waitFor({ state: 'hidden', timeout: 5000 });
}

async function openConversationSettings(page, opener) {
  const drawer = inspectorDrawer(page);
  if (await drawer.isVisible()) {
    await drawer.getByRole('button', { name: '关闭抽屉' }).click();
    await drawer.waitFor({ state: 'hidden' });
  }
  const view = await click(page, opener, 'GET', conversationSettingsPath);
  await switchTab(drawer, '单会话设置');
  await waitForConversationSettings(drawer);
  return checkedConversationSettings(view);
}

async function writeConversationOverride(page, { key, label, usesRevision }, value, before) {
  const drawer = inspectorDrawer(page);
  const select = drawer.getByLabel(label);
  const choice = value === null ? '' : String(value);
  const reset = value === null;
  const route = `/api/settings/conversation/${reset ? 'reset' : 'set'}`;
  const revision = before.revisions[key];
  assert(typeof revision === 'string' && revision, `Missing checked edit revision for ${key}`);
  assert.equal(await select.inputValue(), String(before.settings[key].stored ?? ''), key);
  if (key === visualInput.key) {
    await drawer.getByLabel('单会话临时模式').press('Tab');
    assert(await select.evaluate(el => el === document.activeElement), 'Tab reaches automatic visual input');
    await page.keyboard.press(reset ? 'Home' : 'End');
    assert.equal(await select.inputValue(), choice);
  } else {
    await select.selectOption({ value: choice });
  }
  await usable(drawer.getByText('有未保存的更改', { exact: true }));

  const save = drawer.getByRole('button', { name: '保存', exact: true });
  await usable(save, true);
  let posted = false;
  const reload = page.waitForResponse(response => {
    if (responseMatches(response, 'POST', route)) posted = true;
    return posted && responseMatches(response, 'GET', conversationSettingsPath);
  });
  const preflight = usesRevision
    ? page.waitForResponse(response => !posted && responseMatches(response, 'GET', conversationSettingsPath))
    : undefined;
  const [saved, reloaded, checked] = await Promise.all([
    observe(page, 'POST', route, () => save.click(), 200, true, req => {
      assert.deepEqual(req.postDataJSON(), {
        conversation: GROUP_KEY,
        setting: key,
        ...(reset ? {} : { value }),
        ...(usesRevision ? { expectedRevision: revision } : {}),
      });
    }),
    reload,
    preflight,
  ]);
  if (checked) {
    assert.equal(checked.status(), 200, `GET before saving ${key}`);
    const latest = checkedConversationSettings(await checked.json());
    assert.deepEqual(latest.settings[key], before.settings[key]);
    assert.equal(latest.revisions[key], revision);
  }
  assert.equal(saved.ok, true);
  assert.equal(saved.conversation, GROUP_KEY);
  assert.equal(saved.setting, key);
  assert.equal(saved.value, value);
  assert.equal(saved.changed, true);
  assert.equal(reloaded.status(), 200, `GET after saving ${key}`);
  const after = checkedConversationSettings(await reloaded.json());
  assert(typeof after.revisions[key] === 'string' && after.revisions[key], `Missing edit revision after saving ${key}`);
  assert.notEqual(after.revisions[key], revision);
  assert.equal(after.settings[key].stored, value);
  const routeStoredNone = reset && key === conversationRoute.key;
  assert.equal(after.settings[key].storedNone, routeStoredNone);
  if (!reset || routeStoredNone) assert.equal(after.settings[key].value, value);

  await waitForConversationSettings(drawer);
  assert.equal(await select.inputValue(), choice, `Settled value for ${key}`);
  if (key === conversationRoute.key) {
    const source = reset ? /当前生效来源：本会话已设为空/ : `当前生效来源：本会话指定（${value}）。`;
    await usable(drawer.getByText(source));
  } else if (key === 'conversation.search') {
    await usable(drawer.getByText(reset ? /当前限制：.*（继承全局）/ : /当前限制：.*（本会话指定）/));
  } else if (key === visualInput.key) {
    assert.equal(after.settings[key].value, reset);
    await usable(drawer.getByText(reset ? /已保存为开启（默认）/ : /已保存为关闭（本会话指定）/));
  } else if (key === 'conversation.temporary') {
    await usable(drawer.getByText(reset ? /当前(?:开启|关闭)（继承全局）/ : /当前开启（本会话指定）/));
  }
  return after;
}

export const walks = {
  overview: {
    refresh: async ({ page }) => {
      const status = await click(page, page.getByRole('button', { name: '立即刷新' }), 'GET', '/api/status');
      assert.equal(typeof status.mode, 'string', `Expected mode in /api/status: ${JSON.stringify(status)}`);
    },
    activity: async ({ page }) => {
      await usable(page.getByText('近期活动日志（最新 100 条）').first());
      await usable(page.getByText(/暂无活动记录|\d+\s*行/).first());
    },
    dark: async ({ page }) => {
      const wasDark = await page.evaluate(() => document.documentElement.classList.contains('dark'));
      const firstToggle = page.getByRole('button', { name: wasDark ? '切换到浅色模式' : '切换到深色模式' });
      await usable(firstToggle, true);
      await firstToggle.click();
      await page.waitForFunction(expected => document.documentElement.classList.contains('dark') === expected, !wasDark);
      const restoreToggle = page.getByRole('button', { name: wasDark ? '切换到深色模式' : '切换到浅色模式' });
      await usable(restoreToggle, true);
      await restoreToggle.click();
      await page.waitForFunction(expected => document.documentElement.classList.contains('dark') === expected, wasDark);
    },
    pending: async ({ page }) => {
      await usable(page.getByText('待处理审批与提问').first());
      await usable(page.getByText('需管理员在 QQ 私聊确认/答复').first());
      await usable(page.getByText('Fixture group approval approve').first());
    },
    'quota-backoff': async ({ page }) => {
      await usable(page.getByText(/配额正常|配额退避中/).first());
    },
  },

  conversations: {
    list: async ({ page }) => {
      const sessions = await click(page, page.getByRole('button', { name: '刷新', exact: true }).first(), 'GET', '/api/sessions');
      assert(Array.isArray(sessions.sessions) && sessions.sessions.some(s => s.key === GROUP_KEY),
        `Expected ${GROUP_KEY} in /api/sessions: ${JSON.stringify(sessions)}`);
      const row = convRow(page);
      await usable(row);
      await usable(row.getByText('已建立会话'));
    },
    'wake-states-all': async ({ page }) => {
      const states = await click(page, page.getByRole('button', { name: '刷新', exact: true }).first(), 'GET', '/api/socialV2/states');
      assert(Array.isArray(states.conversations) && states.conversations.some(c => c.key === GROUP_KEY),
        `Expected ${GROUP_KEY} in /api/socialV2/states: ${JSON.stringify(states)}`);
      const row = convRow(page);
      await usable(row);
      await usable(row.getByText(/diving|潜水/));
    },
    scope: async ({ page }) => {
      const extraId = String(OWNER + 1);
      const extraKey = `private:${extraId}`;
      await page.getByRole('button', { name: '添加会话', exact: true }).click();
      await page.getByLabel('会话类型').selectOption('private');
      await page.getByPlaceholder('输入纯数字 ID，例如 123456').fill(extraId);
      await clickConfirm(page, page.getByRole('button', { name: '确认接入' }), 'POST', '/api/conversations/scope', 200, /确认接入/);
      const row = page.locator('table tbody tr').filter({ hasText: extraKey }).first();
      await usable(row);
      // Admission opens the inspector. Finish its scoped reads before revoking access.
      const drawer = inspectorDrawer(page);
      await switchTab(drawer, '单会话设置');
      await waitForConversationSettings(drawer);
      await usable(drawer.getByText(/已保存为开启（默认）/));
      const removed = await clickConfirm(page, drawer.getByRole('button', { name: '移出会话' }),
        'POST', '/api/conversations/scope', 200, /^确认移出$/);
      assert.equal(removed.conversation, extraKey);
      await drawer.waitFor({ state: 'hidden', timeout: 5000 });
    },
    'wake-state': async ({ page }) => {
      const row = convRow(page);
      await usable(row, true);
      const stateRes = await click(
        page,
        row,
        'GET',
        new RegExp(`^/api/socialV2/state\\?key=${encodeURIComponent(GROUP_KEY)}$`),
      );
      assert.equal(stateRes.ok, true);
      const drawer = inspectorDrawer(page);
      await usable(drawer);
      await usable(drawer.getByRole('button', { name: '立即唤醒' }), true);
    },
    'wake-now': async ({ page }) => {
      const drawer = inspectorDrawer(page);
      await click(page, drawer.getByRole('button', { name: '立即唤醒' }), 'POST', '/api/socialV2/wake');
    },
    'initial-load': async ({ page }) => {
      const drawer = inspectorDrawer(page);
      const input = drawer.getByPlaceholder('为该会话下一次新建立时注入一次性引导说明…');
      await usable(input);
      await page.waitForFunction(
        el => el.value === 'Seeded fixture prompt',
        await input.elementHandle(),
        { timeout: 8000 },
      );
      assert.equal(await input.inputValue(), 'Seeded fixture prompt');
    },
    'initial-save': async ({ page }) => {
      const drawer = inspectorDrawer(page);
      await drawer.getByPlaceholder('为该会话下一次新建立时注入一次性引导说明…').fill('Fixture initial prompt');
      await click(page, drawer.getByRole('button', { name: '保存' }), 'POST', '/api/socialV2/initial-prompt');
    },
    'initial-delete': async ({ page }) => {
      const drawer = inspectorDrawer(page);
      await drawer.getByRole('button', { name: '清空草稿' }).click();
      await click(page, drawer.getByRole('button', { name: '保存' }), 'POST', '/api/socialV2/initial-prompt');
    },
    'session-reset': async ({ page }) => {
      // Reset GROUP2_KEY rather than GROUP_KEY so GROUP_KEY keeps its seeded wakeWordLog and paused turn.
      await page.locator('table tbody tr').filter({ hasText: GROUP2_KEY }).first().click();
      const drawer = inspectorDrawer(page);
      await usable(drawer);
      await switchTab(drawer, '恢复与队列');
      await clickConfirm(page, drawer.getByRole('button', { name: '重置当前会话' }),
        'POST', '/api/session/reset', 200, /确认|重置/,
        req => assert.equal(req.postDataJSON().key, GROUP2_KEY));
      await convRow(page).click();
      await usable(drawer);
    },
    'settings-list': async ({ page }) => {
      const view = await openConversationSettings(page, convRow(page));
      const drawer = inspectorDrawer(page);
      for (const [{ key, label }] of conversationOverrides) {
        const select = drawer.getByLabel(label);
        await usable(select);
        assert.equal(await select.inputValue(), '', key);
        assert.equal(view.settings[key].stored, null, key);
        assert.equal(view.settings[key].storedNone, false, key);
      }
      await drawer.getByLabel(conversationRoute.label).locator('option[value="second"]')
        .waitFor({ state: 'attached', timeout: 8000 });
      await usable(drawer.getByText(/当前生效来源：全局/));
    },
    'automatic-visual-input': async ({ page }) => {
      const view = await openConversationSettings(page, convRow(page));
      const drawer = inspectorDrawer(page);
      assert.equal(view.settings[visualInput.key].value, true);
      await usable(drawer.getByText(/已保存为开启（默认）.*首选路由不支持/));
      await usable(drawer.getByText(/完整原文件.*原声.*位置.*元数据.*模型只理解画面/));
      await writeConversationOverride(page, visualInput, false, view);
      const reopened = await openConversationSettings(page, convRow(page));
      assert.equal(reopened.settings[visualInput.key].stored, false);
      await writeConversationOverride(page, visualInput, null, reopened);
    },
    'settings-set': async ({ page }) => {
      let view = await openConversationSettings(page, convRow(page));
      for (const [setting, value] of conversationOverrides) {
        view = await writeConversationOverride(page, setting, value, view);
      }
    },
    'settings-reset': async ({ page }) => {
      let view = await openConversationSettings(page, convRow(page));
      for (const [setting, value] of conversationOverrides) {
        assert.equal(view.settings[setting.key].stored, value, setting.key);
        view = await writeConversationOverride(page, setting, null, view);
      }
    },
  },

  persona: {
    list: async ({ page }) => {
      const res = await click(page, page.getByRole('button', { name: '刷新', exact: true }).first(), 'GET', '/api/personas');
      assert(Array.isArray(res.personas), `Expected personas array in /api/personas: ${JSON.stringify(res)}`);
      await usable(page.getByRole('button', { name: '新建人设', exact: true }));
      await usable(page.getByText('暂无人设').first());
    },
    create: async ({ page, state }) => {
      await page.getByRole('button', { name: '新建人设', exact: true }).click();
      await page.getByPlaceholder('人设名称（单行，≤ 40 字符）*').fill('Fixture persona');
      await page.getByPlaceholder('人设核心 (core, ≤ 20000 字符) *').fill('Fixture persona (also known as Fixture persona v2): a synthetic persona for V3 UI walk with enough descriptive context so the compact form is strictly shorter.');
      await page.getByPlaceholder('精简人设 (compact, ≤ 20000 字符，可选)').fill('Fixture persona / Fixture persona v2.');
      const created = await click(page, page.getByRole('button', { name: '创建人设' }), 'POST', '/api/personas/create');
      state.persona = created.id;
      const drawer = inspectorDrawer(page);
      await usable(drawer);
      await drawer.getByRole('button', { name: '关闭抽屉' }).click();
      await drawer.waitFor({ state: 'hidden', timeout: 5000 });
    },
    'edit-load': async ({ page }) => {
      const row = page.getByRole('cell', { name: 'Fixture persona', exact: true });
      await usable(row, true);
      await observe(page, 'GET', '/api/personas/item', () => row.click());
      // The creation drawer may still have a read in flight when the row reopens.
      await usable(personaCore(page), true);
    },
    'save-version': async ({ page }) => {
      const drawer = inspectorDrawer(page);
      await personaCore(page).fill('Fixture persona (also known as Fixture persona v2): updated core persona for V3 UI walk with enough descriptive context so the compact form is strictly shorter.');
      await click(page, drawer.getByRole('button', { name: '保存为新版本' }), 'POST', '/api/personas/update');
    },
    versions: async ({ page }) => {
      const drawer = inspectorDrawer(page);
      await switchTab(drawer, '版本历史');
      await usable(drawer.getByRole('button', { name: /批准|切换/ }).first());
    },
    approve: async ({ page }) => {
      const drawer = inspectorDrawer(page);
      const approveBtn = drawer.getByRole('button', { name: /批准并激活/ }).first();
      await clickConfirm(page, approveBtn, 'POST', '/api/personas/approve', 200, /批准/);
    },
    rename: async ({ page }) => {
      const drawer = inspectorDrawer(page);
      await switchTab(drawer, '属性与设定');
      await drawer.getByLabel('人设名称（单行，≤ 40 字符）').fill('Fixture persona v2');
      await click(page, drawer.getByRole('button', { name: '保存为新版本' }), 'POST', '/api/personas/update');
    },
    'assign-default': async ({ page }) => {
      const drawer = inspectorDrawer(page);
      await click(page, drawer.getByRole('button', { name: '设为全局默认' }), 'POST', '/api/personas/assign');
    },
    'assign-clear': async ({ page }) => {
      const drawer = inspectorDrawer(page);
      await click(page, drawer.getByRole('button', { name: '取消全局默认' }), 'POST', '/api/personas/assign');
    },
    duplicate: async ({ page, state }) => {
      const drawer = inspectorDrawer(page);
      await drawer.getByRole('button', { name: '复制人设' }).click();
      await drawer.getByPlaceholder('输入新人设名称…').fill('Fixture copy');
      const dup = await click(page, drawer.getByRole('button', { name: '确定复制' }),
        'POST', '/api/personas/duplicate', 200, true,
        req => assert.equal(req.postDataJSON().name, 'Fixture copy'));
      state.copy = dup.id;
      await drawer.getByRole('button', { name: '确定复制' }).waitFor({ state: 'hidden', timeout: 5000 });
      await drawer.getByRole('button', { name: '关闭抽屉' }).click();
      await drawer.waitFor({ state: 'hidden', timeout: 5000 });
    },
    delete: async ({ page }) => {
      const copyRow = page.getByRole('cell', { name: 'Fixture copy', exact: true });
      await usable(copyRow, true);
      await observe(page, 'GET', '/api/personas/item', () => copyRow.click());
      const drawer = inspectorDrawer(page);
      await clickConfirm(page, drawer.getByRole('button', { name: '删除', exact: true }),
        'POST', '/api/personas/delete', 200, /确认删除/);
      await page.locator('[role="dialog"]').waitFor({ state: 'hidden', timeout: 5000 });
      await drawer.waitFor({ state: 'hidden', timeout: 5000 });
    },
    'assign-override': async ({ page, state }) => {
      await page.locator('button[title="打开/关闭右侧详情抽屉"]').click();
      const drawer = inspectorDrawer(page);
      await usable(drawer);
      await switchTab(drawer, '单会话设置');
      const select = drawer.getByLabel('单会话人设覆盖');
      await select.selectOption(state.persona);
      await click(page, drawer.getByRole('button', { name: '保存', exact: true }), 'POST', '/api/personas/assign');
      await drawer.getByText('有未保存的更改').waitFor({ state: 'hidden', timeout: 5000 });
      await select.selectOption('');
      await click(page, drawer.getByRole('button', { name: '保存', exact: true }), 'POST', '/api/personas/assign');
      await drawer.getByText('有未保存的更改').waitFor({ state: 'hidden', timeout: 5000 });
      await drawer.getByRole('button', { name: '关闭抽屉' }).click();
      await drawer.waitFor({ state: 'hidden', timeout: 5000 });
    },
    'wake-load': async ({ page }) => {
      await page.getByLabel('选择查看唤醒词的会话').selectOption(GROUP_KEY);
      await click(page, page.getByRole('button', { name: '刷新唤醒词记录' }).or(
        page.locator('section').filter({ hasText: '唤醒词' }).getByRole('button', { name: '刷新' }),
      ).first(), 'GET', '/api/personas/wake-words');
    },
    'wake-undo': async ({ page }) => {
      const undoBtn = page.locator('section').filter({ hasText: '唤醒词' }).getByRole('button', { name: '撤销' }).first();
      await clickConfirm(page, undoBtn, 'POST', '/api/personas/wake-words/undo', 200, /撤销|确认/);
    },
    'suggestions-load': async ({ page, state }) => {
      await observe(page, 'GET', '/api/personas/suggestions', () => switchTab(page, '自改建议'));
      const personaFilter = page.getByLabel('按人设筛选');
      await usable(personaFilter);
      if (state.persona) {
        await personaFilter.selectOption(state.persona);
      }
      await usable(page.getByText('Fixture suggestion note.').first());
    },
    'suggestions-rules': async ({ page }) => {
      await page.getByLabel('每周自动次数上限').fill('4');
      await click(page, page.getByRole('button', { name: '恢复自动' }), 'POST', '/api/personas/auto-rules');
      await usable(page.getByText('运行正常', { exact: true }));
      await usable(page.getByText(/^本周自动：\d+ \/ 4$/));
    },
    'suggestions-approve': async ({ page }) => {
      const item = suggestionRow(page, 'ps1');
      const btn = item.getByRole('button', { name: '批准', exact: true });
      await clickConfirm(page, btn, 'POST', '/api/personas/suggestions/approve', 200, /批准并应用/);
      await usable(item.getByText('已应用', { exact: true }));
    },
    'suggestions-undo': async ({ page }) => {
      const item = suggestionRow(page, 'ps1');
      const btn = item.getByRole('button', { name: '撤销', exact: true });
      await clickConfirm(page, btn, 'POST', '/api/personas/suggestions/undo', 200, /一键撤销/);
      await usable(item.getByText('已撤销', { exact: true }));
    },
    'suggestions-reject': async ({ page }) => {
      const item = suggestionRow(page, 'ps2');
      const btn = item.getByRole('button', { name: '拒绝', exact: true });
      await clickConfirm(page, btn, 'POST', '/api/personas/suggestions/reject', 200, /确认拒绝/);
      await usable(item.getByText('已拒绝', { exact: true }));
    },
    'effective-prompt': async ({ page }) => {
      await switchTab(page, '仿真提示词');
      await page.getByLabel('选择提示词预览会话').selectOption(GROUP_KEY);
      await click(page, page.getByRole('button', { name: '加载预览' }), 'GET', '/api/socialV2/prompt');
    },
  },

  memory: {
    // Console callers without conversation x-agent-token are refused (403) on write/search/preview/index/forget.
    write: async ({ page }) => {
      await page.getByLabel('选择记忆库目标会话').selectOption(GROUP_KEY);
      await page.getByRole('button', { name: '写入记忆' }).click();
      await page.getByPlaceholder(/写入记忆正文/).fill('Fixture memory entry alpha');
      await allowHttpErrors(page, [403], () =>
        click(page, page.getByRole('button', { name: '提交写入' }), 'POST', '/api/memory/write', 403, false), '/api/memory/write');
    },
    search: async ({ page }) => {
      await page.getByPlaceholder(/输入关键词检索/).fill('Fixture memory');
      await allowHttpErrors(page, [403], () =>
        click(page, page.getByRole('button', { name: '搜索' }).first(), 'POST', '/api/memory/search', 403, false), '/api/memory/search');
    },
    preview: ({ page }) => allowHttpErrors(page, [403], () =>
      click(page, page.getByRole('button', { name: '召回预览' }), 'POST', '/api/memory/preview', 403, false), '/api/memory/preview'),
    index: ({ page }) => allowHttpErrors(page, [403], () =>
      click(page, page.getByRole('button', { name: '索引词' }), 'POST', '/api/memory/index', 403, false), '/api/memory/index'),
    forget: async ({ page }) => {
      await page.getByLabel('永久遗忘记忆 ID').fill('1');
      const forget = page.getByRole('button', { name: '永久遗忘', exact: true });
      await allowHttpErrors(page, [403], () =>
        clickConfirm(page, forget, 'POST', '/api/memory/forget', 403, /永久遗忘/), '/api/memory/forget');
      await usable(forget, true);
    },
    archive: async ({ page }) => {
      await page.getByLabel('按 ID 归档的记忆编号').fill('1');
      const arch = await click(page, page.getByRole('button', { name: '归档', exact: true }).first(), 'POST', '/api/memory/archive');
      assert.equal(arch.changed, true, 'Expected seeded memory #1 to archive');
      assert.equal(arch.archived, true);
      const unarch = await click(page, page.getByRole('button', { name: '取消归档', exact: true }).first(), 'POST', '/api/memory/archive');
      assert.equal(unarch.changed, true, 'Expected seeded memory #1 to unarchive');
      assert.equal(unarch.archived, false);
    },
    'migration-status': async ({ page }) => {
      const status = await click(page, page.getByRole('button', { name: '刷新迁移状态' }), 'GET', '/api/memory/migration');
      assert.equal(status.ok, true);
      assert.equal(status.dbExists, true);
      await usable(page.getByText('来源标注回填').first());
      await usable(page.getByText('向量索引构建').first());
      await usable(page.getByText('初始印象卡生成').first());
    },
    'migration-run': async ({ page }) => {
      const maxStepsInput = page.getByLabel('单次最大步数（可选）');
      await maxStepsInput.fill('10');
      const run = await click(
        page,
        page.getByRole('button', { name: '执行记忆迁移' }),
        'POST',
        '/api/memory/migration/run',
        200,
        true,
        req => assert.equal(req.postDataJSON().maxSteps, 10),
      );
      assert.equal(run.ok, true);
      assert.equal(run.status?.complete, true);
      await usable(page.getByText('已完成').first());
      await maxStepsInput.fill('');
    },
    'slang-tabs': async ({ page }) => {
      await switchTab(page, '黑话词库');
      await switchTab(page, '已确认');
      await switchTab(page, '已拒绝');
      await switchTab(page, '候选词');
    },
    'slang-list': ({ page }) => click(page, page.locator('button', { hasText: '刷新' }).first(), 'GET', '/api/slang'),
    'slang-add': async ({ page }) => {
      await page.getByRole('button', { name: '新增黑话', exact: true }).click();
      await page.getByLabel('新增黑话初始状态').selectOption('candidate');
      await page.getByPlaceholder('词条 (≤ 50 字) *').fill('yyds-fixture');
      await page.getByPlaceholder('含义 (≤ 300 字，已确认必填)').fill('Fixture slang definition');
      await click(page, page.getByRole('button', { name: '保存词条' }), 'POST', '/api/slang');
    },
    'slang-edit': async ({ page }) => {
      const card = page.locator('div.rounded-md').filter({ hasText: 'yyds-fixture' }).first();
      await card.getByRole('button', { name: '编辑', exact: true }).click();
      await page.getByPlaceholder('用法 (≤ 300 字)').fill('Fixture usage note');
      await click(page, page.getByRole('button', { name: '保存修改' }), 'PATCH', /^\/api\/slang\/[^/]+$/);
    },
    'slang-confirm': async ({ page }) => {
      const card = page.locator('div.rounded-md').filter({ hasText: 'yyds-fixture' }).first();
      await click(page, card.getByRole('button', { name: '确认' }), 'POST', /^\/api\/slang\/[^/]+\/confirm$/);
    },
    'slang-reject': async ({ page }) => {
      await switchTab(page, '候选词');
      await page.getByRole('button', { name: '新增黑话', exact: true }).click();
      await page.getByLabel('新增黑话初始状态').selectOption('candidate');
      await page.getByPlaceholder('词条 (≤ 50 字) *').fill('reject-fixture');
      await page.getByPlaceholder('含义 (≤ 300 字，已确认必填)').fill('Reject candidate');
      await click(page, page.getByRole('button', { name: '保存词条' }), 'POST', '/api/slang');
      const card = page.locator('div.rounded-md').filter({ hasText: 'reject-fixture' }).first();
      await click(page, card.getByRole('button', { name: '拒绝' }), 'POST', /^\/api\/slang\/[^/]+\/reject$/);
    },
    'slang-restore': async ({ page }) => {
      await switchTab(page, '已拒绝');
      const card = page.locator('div.rounded-md').filter({ hasText: 'reject-fixture' }).first();
      await click(page, card.getByRole('button', { name: /恢复为候选/ }).first(), 'PATCH', /^\/api\/slang\/[^/]+$/);
    },
    'slang-batch-research': async ({ page }) => {
      await switchTab(page, '候选词');
      await selectSlangBatch(page);
      // slang.enabled is false in fixture, so research cleanly returns 400.
      await allowHttpErrors(page, [400], () =>
        click(page, page.getByRole('button', { name: /研究已选|研究全部候选/ }).first(),
          'POST', '/api/slang/research', 400, false), '/api/slang/research');
    },
    'slang-batch-reject': async ({ page }) => {
      await switchTab(page, '候选词');
      await selectSlangBatch(page);
      await click(page, page.getByRole('button', { name: '批量拒绝' }), 'POST', '/api/slang/batch-reject');
    },
    'slang-batch-confirm': async ({ page }) => {
      await switchTab(page, '已拒绝');
      const card = page.locator('div.rounded-md').filter({ hasText: 'reject-fixture' }).first();
      await click(page, card.getByRole('button', { name: /恢复为候选/ }).first(), 'PATCH', /^\/api\/slang\/[^/]+$/);
      await switchTab(page, '候选词');
      await selectSlangBatch(page);
      await click(page, page.getByRole('button', { name: '批量确认' }), 'POST', '/api/slang/batch-confirm');
    },
    'slang-delete': async ({ page }) => {
      await switchTab(page, '已确认');
      await clickConfirm(page, page.getByRole('button', { name: '删除黑话 yyds-fixture' }),
        'DELETE', /^\/api\/slang\/[^/]+$/, 200, /删除|确认/);
    },
    'slang-batch-delete': async ({ page }) => {
      await switchTab(page, '已确认');
      await selectSlangBatch(page);
      await clickConfirm(page, page.getByRole('button', { name: '批量删除' }), 'POST', '/api/slang/batch-delete', 200, /删除|确认/);
    },
    'slang-extract': async ({ page }) => {
      await page.getByLabel('选择黑话提取目标会话').selectOption(GROUP_KEY);
      await allowHttpErrors(page, [400], () =>
        click(page, page.getByRole('button', { name: '立即提取黑话' }), 'POST', '/api/slang/extract', 400, false), '/api/slang/extract');
    },
    'slang-config': async ({ page }) => {
      await page.getByPlaceholder('2, 4, 8').fill('2, 4');
      await click(page, page.getByRole('button', { name: '保存', exact: true }).last(), 'POST', '/api/slang/config');
    },
    'stickers-list': async ({ page }) => {
      await switchTab(page, '表情包与语音');
      await usable(page.getByText('测试贴纸').first());
    },
    'stickers-sync': ({ page }) => click(page, page.getByRole('button', { name: '同步 QQ 表情包' }), 'POST', '/api/stickers/sync'),
    'stickers-note': async ({ page }) => {
      await page.getByRole('button', { name: '编辑备注' }).first().click();
      await page.getByPlaceholder('本地备注 (localNote, ≤ 200)').fill('Updated local sticker note');
      await click(page, page.getByRole('button', { name: '保存本地备注' }), 'POST', '/api/stickers/note');
    },
    'stickers-remark': async ({ page }) => {
      await page.getByRole('button', { name: '编辑备注' }).first().click();
      await page.getByLabel('QQ 远端表情备注').fill('Updated remote remark');
      await click(page, page.getByRole('button', { name: '更新 QQ 备注' }), 'POST', '/api/stickers/remark');
      await page.getByRole('button', { name: '关闭', exact: true }).click();
    },
    'stickers-preview': async ({ page }) => {
      await page.getByLabel('选择表情包预览鉴权会话').selectOption(GROUP_KEY);
      await allowHttpErrors(page, [500], () =>
        click(page, page.getByRole('button', { name: '预览图像' }).first(), 'GET', '/api/socialV2/sticker-image', 500, false), '/api/socialV2/sticker-image');
    },
    'stickers-collect': async ({ page }) => {
      await page.getByRole('button', { name: '收藏消息表情' }).click();
      await page.getByLabel('选择收藏表情来源会话').selectOption(GROUP_KEY);
      await page.getByPlaceholder('messageId（二选一）').fill('7003');
      // Message 7003 is absent from seeded recentMessages, so collect-sticker rejects cleanly (500).
      await allowHttpErrors(page, [500], () =>
        click(page, page.getByRole('button', { name: '收藏', exact: true }), 'POST', '/api/socialV2/collect-sticker', 500, false), '/api/socialV2/collect-sticker');
      await page.getByRole('button', { name: '收藏消息表情' }).click();
    },
    'stickers-send-policy': async ({ page }) => {
      await usable(page.getByText(/AI 主动发表情仅在二代仿真回合中通过会话令牌执行/).first());
    },
    'voice-list': async ({ page }) => {
      await click(page, page.getByRole('button', { name: '刷新并探测' }), 'GET', '/api/voice/list');
      await usable(page.getByText('fixture.wav').first());
    },
    'voice-send': async ({ page }) => {
      await page.getByLabel('选择语音发送目标会话').selectOption(GROUP_KEY);
      await page.getByLabel('语音文件名或路径').fill('fixture.wav');
      const dryRun = await allowHttpErrors(page, [400], () =>
        click(page, page.getByRole('button', { name: '仅预检 (dryRun)' }), 'POST', '/api/voice/send', [200, 400], null,
          req => assert.equal(req.postDataJSON().dryRun, true)), '/api/voice/send');
      if (!dryRun.ok) {
        assert.match(String(dryRun.error ?? ''), /ffprobe/i, `Unexpected voice dryRun error: ${JSON.stringify(dryRun)}`);
      }
      const liveSend = await allowHttpErrors(page, [400], () =>
        click(page, page.getByRole('button', { name: '测试发送' }), 'POST', '/api/voice/send', [200, 400], null,
          req => assert.equal(req.postDataJSON().dryRun, false)), '/api/voice/send');
      if (!liveSend.ok) {
        assert.match(String(liveSend.error ?? ''), /ffprobe/i, `Unexpected voice send error: ${JSON.stringify(liveSend)}`);
      }
    },
    'people-cards-list': async ({ page }) => {
      await switchTab(page, '人物印象卡');
      await click(page, page.getByRole('button', { name: '刷新人物卡' }), 'GET', '/api/memory/people');
      await usable(page.getByText('Fixture seeded impression card').first());
    },
    'people-cards-detail': async ({ page }) => {
      await click(page, page.getByRole('button', { name: /5001/ }).first(), 'GET', '/api/memory/person');
      await usable(page.getByText('Fixture seeded quote').first());
    },
    'people-cards-approve': async ({ page }) => {
      const submitApproval = async (person, approve, buttonLabel, expectedTexts) => {
        await click(
          page,
          page.getByRole('button', { name: buttonLabel }),
          'POST',
          '/api/memory/person/approve',
          200,
          true,
          req => {
            const body = req.postDataJSON();
            assert.equal(body.person, person);
            assert.equal(body.scope, GROUP_KEY);
            assert.equal(body.approve, approve);
          },
        );
        await page.getByText('等待管理员确认').waitFor({ state: 'hidden', timeout: 8000 });
        for (const text of expectedTexts) {
          await usable(page.getByText(text).first());
        }
      };

      await usable(page.getByText('Fixture pending impression update').first());
      await submitApproval('5001', true, '通过待审版本', ['当前生效印象 · v2', 'Fixture pending impression update']);

      await click(page, page.getByRole('button', { name: /5002/ }).first(), 'GET', '/api/memory/person');
      await usable(page.getByText('Fixture rejected impression update').first());
      await submitApproval('5002', false, '拒绝待审版本', ['Fixture seeded card two']);

      await click(page, page.getByRole('button', { name: /5001/ }).first(), 'GET', '/api/memory/person');
      await usable(page.getByText('当前生效印象 · v2').first());
    },
    'people-cards-correct': async ({ page }) => {
      await page.getByRole('button', { name: '纠正此行' }).first().click();
      await page.locator('#card-correct-new').fill('Fixture owner fact correction');
      await click(
        page,
        page.getByRole('button', { name: '提交管理员事实' }),
        'POST',
        '/api/memory/person/correct',
        200,
        true,
        req => {
          const body = req.postDataJSON();
          assert.equal(body.person, '5001');
          assert.equal(body.scope, GROUP_KEY);
          assert.equal(body.newLine, 'Fixture owner fact correction');
        },
      );
      await usable(page.getByText('Fixture owner fact correction').first());
      await usable(page.getByText('管理员事实').first());
    },
    'people-cards-affinity': async ({ page }) => {
      await page.locator('#card-affinity-score').fill('75');
      await click(
        page,
        page.getByRole('button', { name: '设置亲密度' }),
        'POST',
        '/api/memory/person/affinity',
        200,
        true,
        req => {
          const body = req.postDataJSON();
          assert.equal(body.person, '5001');
          assert.equal(body.scope, GROUP_KEY);
          assert.equal(body.action, 'set');
          assert.equal(body.score, 75);
        },
      );
      await usable(page.getByText('75/100 · 亲近').first());
      await click(
        page,
        page.getByRole('button', { name: '锁定亲密度' }),
        'POST',
        '/api/memory/person/affinity',
        200,
        true,
        req => {
          const body = req.postDataJSON();
          assert.equal(body.action, 'pin');
          assert.equal(body.pinned, true);
        },
      );
      await usable(page.getByText('已锁定').first());
      await click(
        page,
        page.getByRole('button', { name: '重置为 50' }),
        'POST',
        '/api/memory/person/affinity',
        200,
        true,
        req => {
          const body = req.postDataJSON();
          assert.equal(body.action, 'reset');
        },
      );
      await usable(page.getByText('50/100 · 普通').first());
    },
  },

  behavior: {
    mode: async ({ page }) => {
      const select = page.getByLabel('选择运行模式');
      for (const mode of ['chatonly', 'mimic']) {
        const expected = { mode: mode === 'chatonly' ? 'mimic' : 'chatonly', closedAgentPreset: '' };
        await select.selectOption(mode);
        await observe(page, 'POST', '/api/mode',
          () => mode === 'chatonly'
            ? page.keyboard.press('Control+s')
            : page.getByRole('button', { name: '应用运行模式' }).click(),
          200, true, req => assert.deepEqual(req.postDataJSON(), { mode, expected }));
        await page.locator('header').getByText(mode, { exact: true }).waitFor({ state: 'visible' });
        await page.getByRole('button', { name: '放弃', exact: true }).waitFor({ state: 'hidden' });
        assert.equal(await select.inputValue(), mode);
      }
    },
    silent: async ({ page }) => {
      await click(page, page.getByRole('button', { name: /silent · 静默观察/ }), 'POST', '/api/role-mode');
      await click(page, page.getByRole('button', { name: /active · 主动发言/ }), 'POST', '/api/role-mode');
    },
    'v2-pause': ({ page }) => click(page, page.getByRole('switch', { name: '暂停社交调度' }),
      'POST', '/api/socialV2/activity', 200, true, req => assert.equal(req.postDataJSON().paused, true)),
    'v2-resume': ({ page }) => click(page, page.getByRole('switch', { name: '暂停社交调度' }),
      'POST', '/api/socialV2/activity', 200, true, req => assert.equal(req.postDataJSON().paused, false)),
    'v2-config': async ({ page }) => {
      const card = settingCard(page, 'reply.wakeQuietMs');
      const input = card.locator('input[type="number"]').first();
      // The caption changes while the setting and its refreshed baseline are still pending.
      const saveBtn = page.getByRole('button', { name: /^保存(?:中…)?$/ });
      for (const value of ['3001', '3000']) {
        await input.fill(value);
        await click(page, saveBtn, 'POST', '/api/settings/set');
        await saveBtn.waitFor({ state: 'hidden' });
        // A newer dashboard refresh can supersede the post-save read.
        await page.waitForFunction(([el, saved]) => el.value === saved, [await input.elementHandle(), value]);
      }
    },
    feedback: async ({ page }) => {
      await switchTab(page, '诊断日志');
      await click(page, page.getByRole('button', { name: '刷新' }).first(), 'GET', '/api/socialV2/feedback');
      await usable(page.getByText('Fixture feedback item').first());
    },
    'feedback-clear': ({ page }) => clickConfirm(page, page.getByRole('button', { name: '清空', exact: true }).first(),
      'POST', '/api/socialV2/feedback-clear', 200, /清空|确认/),
    'tool-log': async ({ page }) => {
      await click(page, page.getByRole('button', { name: '刷新' }).nth(1), 'GET', '/api/socialV2/tool-log');
      await usable(page.getByText('fixture_tool').first());
    },
    'tool-log-clear': ({ page }) => clickConfirm(page, page.getByRole('button', { name: '清空', exact: true }).nth(1),
      'POST', '/api/socialV2/tool-log/clear', 200, /清空|确认/),
    'send-outbox': async ({ page }) => {
      await page.getByLabel('选择会话查看发送队列').selectOption(GROUP_KEY);
      await click(page, page.getByRole('button', { name: '查询批次' }), 'GET', '/api/socialV2/send-outbox');
    },
    'v2-reset': async ({ page }) => {
      // Run last so reset cannot clear GROUP_KEY before send-outbox reads its dropdown option.
      await switchTab(page, '模式与参数');
      await clickConfirm(page, page.getByRole('button', { name: '重置 socialV2 状态' }),
        'POST', '/api/socialV2/reset', 200, /重置|确认/);
    },
  },

  models: {
    view: async ({ page }) => {
      await usable(page.getByText('first').first());
      await usable(page.getByText('second').first());
    },
    set: async ({ page }) => {
      const inspect = convRow(page).getByRole('button', { name: '检视' });
      const view = await openConversationSettings(page, inspect);
      await writeConversationOverride(page, conversationRoute, 'first', view);
    },
    reset: async ({ page }) => {
      const drawer = inspectorDrawer(page);
      const inspect = convRow(page).getByRole('button', { name: '检视' });
      const view = await openConversationSettings(page, inspect);
      assert.equal(view.settings[conversationRoute.key].stored, 'first');
      await writeConversationOverride(page, conversationRoute, null, view);
      await drawer.getByRole('button', { name: '关闭抽屉' }).click();
      await drawer.waitFor({ state: 'hidden', timeout: 5000 });
    },
    'provider-order': async ({ page }) => {
      const key = 'webSearch.providerOrder';
      const card = page.locator(`[data-setting-key="${key}"]`);
      const list = card.getByRole('list', { name: /优先级列表/ });
      await usable(list);
      const itemsText = () => list.getByRole('listitem').locator('.font-mono.text-compact').allTextContents();
      assert.deepEqual(await itemsText(), ['deepseek', 'bing']);
      await card.getByRole('button', { name: 'tavily', exact: true }).click();
      assert.deepEqual(await itemsText(), ['deepseek', 'bing', 'tavily']);
      await card.getByRole('button', { name: '上移 tavily' }).click();
      await card.getByRole('button', { name: '上移 tavily' }).click();
      assert.deepEqual(await itemsText(), ['tavily', 'deepseek', 'bing']);
      await card.getByRole('button', { name: '下移 tavily' }).click();
      assert.deepEqual(await itemsText(), ['deepseek', 'tavily', 'bing']);
      await card.getByRole('button', { name: '上移 tavily' }).click();
      assert.deepEqual(await itemsText(), ['tavily', 'deepseek', 'bing']);
      await card.getByRole('button', { name: '移除 deepseek' }).click();
      const savedOrder = ['tavily', 'bing'];
      assert.deepEqual(await itemsText(), savedOrder);
      await usable(card.getByRole('button', { name: 'deepseek', exact: true }));
      const observeOrder = order => page.waitForResponse(async response => {
        if (!responseMatches(response, 'GET', '/api/settings') || !response.ok()) return false;
        const { settings } = await response.json();
        return settings.some(item => item.key === key && JSON.stringify(item.value) === JSON.stringify(order));
      });
      let initialRevision;
      await Promise.all([
        observeOrder(savedOrder),
        click(page, page.getByRole('button', { name: '保存', exact: true }),
          'POST', '/api/settings/set', 200, true, req => {
            const body = req.postDataJSON();
            assert.equal(body.setting, key);
            assert.deepEqual(body.value, savedOrder);
            assert.equal(typeof body.expectedRevision, 'string');
            initialRevision = body.expectedRevision;
          }),
      ]);
      await page.getByRole('button', { name: '放弃', exact: true }).waitFor({ state: 'hidden', timeout: 5000 });
      await list.getByRole('listitem').first().getByText('tavily', { exact: true })
        .waitFor({ state: 'visible', timeout: 5000 });
      assert.deepEqual(await itemsText(), savedOrder);
      await Promise.all([
        observeOrder(['deepseek', 'bing']),
        clickConfirm(page, card.getByRole('button', { name: '恢复默认', exact: true }),
          'POST', '/api/settings/reset', 200, /^确认恢复$/, req => {
            const body = req.postDataJSON();
            assert.equal(body.setting, key);
            assert.equal(typeof body.expectedRevision, 'string');
            assert.notEqual(body.expectedRevision, initialRevision);
          }),
      ]);
      await page.getByRole('dialog').waitFor({ state: 'hidden', timeout: 5000 });
      await list.getByRole('listitem').first().getByText('deepseek', { exact: true })
        .waitFor({ state: 'visible', timeout: 5000 });
      assert.deepEqual(await itemsText(), ['deepseek', 'bing']);
    },
    'spend-series': async ({ page, state }) => {
      const refresh = page.getByRole('button', { name: '刷新数据', exact: true });
      await observeSpend(page, () => switchTab(page, '用量与花费'));
      await usable(refresh, true);
      // Isolate the manual batch from the 15-second background refresh.
      await page.getByRole('switch', { name: '15 秒自动刷新' }).click();
      state.spendData = await observeSpend(page, () => refresh.click());
      await usable(refresh, true);
      await usable(page.getByRole('img', { name: '花费时间序列柱状图' }));
    },
    'spend-summary': async ({ page, state }) => {
      assert.equal(state.spendData?.summary?.ok, true);
      await usable(page.getByText('按会话花费排行与回合钻取').first());
      await usable(spendSummaryRow(page));
    },
    'spend-provider': async ({ page, state }) => {
      assert.equal(state.spendData?.provider?.ok, true);
      await usable(page.getByText('按模型提供商分布').first());
      await usable(page.getByText('fixture').first());
    },
    'usage-attribution': async ({ page, state }) => {
      assert.equal(state.spendData?.attribution?.ok, true);
      await usable(page.getByText(/用量归因对照/).first());
    },
    'spend-turns': async ({ page }) => {
      const turns = await click(page, spendSummaryRow(page).getByRole('cell').first(),
        'GET', '/api/tokens/turns', 200, true,
        req => assert.equal(new URL(req.url()).searchParams.get('key'), GROUP_KEY));
      assert(turns.turns.some(turn => turn.model === 'fixture' && turn.provider === 'fixture'));
      await usable(page.getByRole('cell', { name: 'fixture (fixture)', exact: true }));
    },
    'spend-recent': async ({ page, state }) => {
      assert.equal(state.spendData?.recent?.ok, true);
      await usable(page.getByText('最近用量流水（Usage fact）').first());
      const recentRow = page.locator('table').filter({ hasText: 'Tokens（命中/未命中/输出）' })
        .locator('tbody tr').filter({ hasText: GROUP_KEY }).first();
      await usable(recentRow);
    },
    'spend-prices': async ({ page, state }) => {
      assert(state.spendData?.summary?.priceTable);
      await usable(page.getByText(/当前计费价目表/).first());
    },
    'spend-reset': async ({ page }) => {
      await clickConfirm(page, page.getByRole('button', { name: '重置用量账本', exact: true }),
        'POST', '/api/tokens/reset', 200, /^确认清空账本$/);
      await page.getByRole('dialog').waitFor({ state: 'hidden' });
      await usable(page.getByText('暂无会话花费记录', { exact: true }));
      await usable(page.getByText('暂无最近调用流水', { exact: true }));
    },
  },

  settings: {
    list: async ({ page }) => {
      await usable(page.getByPlaceholder('搜索设置键名、标签、说明或分组…'));
    },
    set: async ({ page }) => {
      await page.getByPlaceholder('搜索设置键名、标签、说明或分组…').fill('harness.model');
      const card = settingCard(page, 'harness.model');
      await card.locator('input').first().fill('fixture-alt');
      await click(page, page.getByRole('button', { name: '保存', exact: true }), 'POST', '/api/settings/set');
      await page.locator('div.fixed.bottom-0').filter({ hasText: '放弃' }).waitFor({ state: 'hidden', timeout: 5000 });
    },
    reset: async ({ page }) => {
      const card = settingCard(page, 'harness.model');
      await clickConfirm(page, card.getByRole('button', { name: /恢复默认|重置/ }).first(),
        'POST', '/api/settings/reset', 200, /确认恢复/);
      await page.locator('[role="dialog"]').waitFor({ state: 'hidden', timeout: 5000 });
    },
    'security-confirm': async ({ page }) => {
      await page.getByPlaceholder('搜索设置键名、标签、说明或分组…').fill('ownerQQ');
      const card = settingCard(page, 'ownerQQ');
      await card.locator('input').first().fill(String(OWNER + 1));
      await clickConfirm(page, page.getByRole('button', { name: '保存', exact: true }),
        'POST', '/api/settings/set', 200, /确认/);
      await page.locator('[role="dialog"]').waitFor({ state: 'hidden', timeout: 5000 });
      await card.locator('input').first().fill(String(OWNER));
      await clickConfirm(page, page.getByRole('button', { name: '保存', exact: true }),
        'POST', '/api/settings/set', 200, /确认/);
      await page.locator('[role="dialog"]').waitFor({ state: 'hidden', timeout: 5000 });
    },
    'key-pool': async ({ page }) => {
      await page.getByPlaceholder('搜索设置键名、标签、说明或分组…').fill('webSearch.apiKeys');
      const dsCard = settingCard(page, 'webSearch.apiKeys.deepseek');
      await usable(dsCard);
      await usable(dsCard.getByText('未设置').first());
      const card = settingCard(page, 'webSearch.apiKeys.tavily');
      await usable(card);
      await usable(card.getByText('未设置').first());
      await card.getByRole('button', { name: '替换密钥池' }).click();
      const key1 = card.getByRole('textbox', { name: /第 1 个密钥/ });
      assert.equal(await key1.getAttribute('type'), 'password');
      await key1.fill('(hidden)');
      await usable(card.getByRole('alert'));
      assert.equal(await page.getByRole('button', { name: '保存', exact: true }).isDisabled(), true);
      await key1.fill('tvly-ui-walk-key-1111');
      await card.getByRole('button', { name: '添加密钥' }).click();
      const key2 = card.getByRole('textbox', { name: /第 2 个密钥/ });
      assert.equal(await key2.getAttribute('type'), 'password');
      await key2.fill('tvly-ui-walk-key-2222');
      await card.getByRole('button', { name: '上移第 2 个密钥' }).click();
      assert.equal(await key1.inputValue(), 'tvly-ui-walk-key-2222');
      assert.equal(await key2.inputValue(), 'tvly-ui-walk-key-1111');
      await card.getByRole('button', { name: '添加密钥' }).click();
      await card.getByRole('button', { name: '删除第 3 个密钥' }).click();
      assert.equal(await card.locator('input[type="password"]').count(), 2);
      const saved = await click(
        page,
        page.getByRole('button', { name: '保存', exact: true }),
        'POST',
        '/api/settings/set',
        200,
        true,
        req => {
          const body = req.postDataJSON();
          assert.equal(body.setting, 'webSearch.apiKeys.tavily');
          assert.deepEqual(body.value, ['tvly-ui-walk-key-2222', 'tvly-ui-walk-key-1111']);
        },
      );
      assert.equal(saved.isSet, true);
      assert(!JSON.stringify(saved).includes('tvly-ui-walk-key-'), 'API response must not echo key pool secrets');
      await page.locator('div.fixed.bottom-0').filter({ hasText: '放弃' }).waitFor({ state: 'hidden', timeout: 5000 });
      await usable(card.getByText('已设置（2 个密钥）').first());
      assert.equal(await card.locator('input[type="password"]').count(), 0);
      assert(!(await card.innerText()).includes('tvly-ui-walk-key-'), 'DOM must not expose plaintext keys');
      const resetRes = await clickConfirm(
        page,
        card.getByRole('button', { name: /恢复默认|重置/ }).first(),
        'POST',
        '/api/settings/reset',
        200,
        /确认恢复/,
        req => assert.equal(req.postDataJSON().setting, 'webSearch.apiKeys.tavily'),
      );
      assert.equal(resetRes.isSet, false);
      await page.locator('[role="dialog"]').waitFor({ state: 'hidden', timeout: 5000 });
      await usable(card.getByText('未设置').first());
    },
  },

  schedule: {
    upcoming: async ({ page }) => {
      await usable(page.getByRole('button', { name: '新建提醒', exact: true }));
      await usable(page.getByText('system:backup').first());
    },
    'reminder-new': async ({ page, state }) => {
      await page.getByRole('button', { name: '新建提醒', exact: true }).click();
      await page.getByPlaceholder('group:<群号> 或 private:<QQ号>').fill(GROUP_KEY);
      await page.locator('input[type="datetime-local"]').first().fill(tomorrow());
      await page.getByPlaceholder('输入到期时投递给 HER 的提醒事项…').fill('Fixture V3 reminder');
      const created = await click(page, page.getByRole('button', { name: '确认创建' }), 'POST', '/api/schedule');
      state.reminderId = created.item.id;
    },
    'reminder-pause': async ({ page }) => {
      const card = page.locator('div.rounded-md, tr').filter({ hasText: 'Fixture V3 reminder' }).first();
      await click(page, card.getByRole('button', { name: '暂停', exact: true }), 'POST', /^\/api\/schedule\/item:[^/]+\/pause$/);
      await click(page, card.getByRole('button', { name: '恢复', exact: true }), 'POST', /^\/api\/schedule\/item:[^/]+\/resume$/);
    },
    'reminder-edit': async ({ page }) => {
      const card = page.locator('div.rounded-md, tr').filter({ hasText: 'Fixture V3 reminder' }).first();
      await card.getByRole('button', { name: '编辑', exact: true }).click();
      await page.getByLabel(/提醒文本/).fill('Updated V3 reminder');
      await click(page, page.getByRole('button', { name: '保存修改' }), 'POST', /^\/api\/schedule\/item:[^/]+\/edit$/);
    },
    'reminder-cancel': async ({ page }) => {
      const card = page.locator('div.rounded-md, tr').filter({ hasText: 'Updated V3 reminder' }).first();
      await clickConfirm(page, card.getByRole('button', { name: /取消|撤回/ }).first(),
        'POST', /^\/api\/schedule\/item:[^/]+\/cancel$/, 200, /确认|取消/);
    },
    'reminder-history': async ({ page, state }) => {
      const hist = await click(
        page,
        page.getByRole('button', { name: '刷新', exact: true }).first(),
        'GET',
        /^\/api\/schedule\/history/,
      );
      assert.equal(hist.ok, true);
      const entry = (hist.history ?? []).find(item => item.id === state.reminderId);
      assert(entry, `Missing cancelled reminder ${state.reminderId} in schedule history`);
      assert.match(String(entry.summary ?? ''), /已取消/);
      await usable(page.getByText(/近期提醒历史/).first());
      await usable(page.getByText('已取消').first());
    },
    'reminder-approval-approve': async ({ page }) => {
      const text = 'Fixture group approval approve';
      const pendingId = 'approval:appr-fixture-approve';
      const row = page.locator('table tbody tr').filter({ hasText: text }).first();
      const approved = await click(
        page,
        row.getByRole('button', { name: '批准', exact: true }),
        'POST',
        `/api/schedule/${pendingId}/approve`,
      );
      assert.equal(approved.id, pendingId);
      assert.equal(typeof approved.item?.id, 'string');
      assert.match(approved.item.id, /^rem-.+/);
      assert.equal(approved.item.text, text);
      await page.locator('table tbody tr').filter({ hasText: pendingId }).waitFor({ state: 'hidden', timeout: 8000 });
      const createdId = `item:${approved.item.id}`;
      const refreshed = await click(
        page,
        page.getByRole('button', { name: '刷新', exact: true }).first(),
        'GET',
        '/api/schedule',
      );
      assert.equal(refreshed.ok, true);
      assert(Array.isArray(refreshed.entries));
      assert(!refreshed.entries.some(entry => entry.id === pendingId),
        `Pending approval ${pendingId} remained in /api/schedule after approval`);
      const createdEntry = refreshed.entries.find(entry => entry.id === createdId);
      assert(createdEntry, `Missing approved reminder ${createdId} in /api/schedule`);
      assert.equal(createdEntry.kind, 'reminder');
      assert.equal(createdEntry.action, text);
      await usable(
        page.locator('table tbody tr')
          .filter({ has: page.getByText(createdId, { exact: true }) })
          .filter({ has: page.getByText(text, { exact: true }) }),
      );
    },
    'reminder-approval-deny': async ({ page }) => {
      const row = page.locator('table tbody tr').filter({ hasText: 'Fixture group approval deny' }).first();
      await clickConfirm(
        page,
        row.getByRole('button', { name: '拒绝', exact: true }),
        'POST',
        '/api/schedule/approval:appr-fixture-deny/deny',
        200,
        /确认执行/,
      );
      await page.locator('table tbody tr').filter({ hasText: 'Fixture group approval deny' }).waitFor({ state: 'hidden', timeout: 8000 });
    },
    'job-run': async ({ page, state }) => {
      const row = page.locator('table tbody tr').filter({ hasText: 'system:backup' }).first();
      const started = await clickConfirm(page, row.getByRole('button', { name: '立即运行' }),
        'POST', '/api/schedule/system:backup/run', 202, /确认执行/);
      assert(started.runId, `Expected runId from backup trigger: ${JSON.stringify(started)}`);
      state.schedRunId = started.runId;
      await switchTab(page, '任务运行历史');
    },
    'run-history': async ({ page, state }) => {
      await usable(page.getByText(state.schedRunId).first());
    },
    'run-log': async ({ page, state }) => {
      const collapse = page.getByRole('button', { name: '收起日志' }).or(page.getByRole('button', { name: '关闭' })).first();
      if (await collapse.isVisible().catch(() => false)) await collapse.click();
      const row = page.locator('table tbody tr').filter({ hasText: state.schedRunId }).first();
      await click(page, row.getByRole('button', { name: '查看日志' }), 'GET', `/api/schedule/runs/${state.schedRunId}/log`);
    },
    windows: async ({ page }) => {
      await usable(page.getByText(/旧版 Windows 计划任务处置对照/).first());
      await usable(page.getByText(/暂无旧版计划任务清单|QQBot-/).first());
    },
  },

  system: {
    lifecycle: async ({ page }) => {
      await allowHttpErrors(page, [503], async () => {
        await clickConfirm(page, page.getByRole('button', { name: '进入维护模式' }), 'POST', '/api/schedule/lifecycle', 503, /确认/);
        await clickConfirm(page, page.getByRole('button', { name: '请求停止服务' }), 'POST', '/api/schedule/lifecycle', 503, /确认/);
      }, '/api/schedule/lifecycle');
      await clickConfirm(page, page.getByRole('button', { name: '恢复正常运行' }), 'POST', '/api/schedule/lifecycle', 200, /确认切换/);
    },
    'qq-login': async ({ page }) => {
      await click(page, page.getByRole('button', { name: '刷新', exact: true }).first(), 'GET', '/api/qq/login');
      await usable(page.getByText(/已登录|等待登录|状态未知/).first());
    },
    'test-send': async ({ page }) => {
      await page.getByPlaceholder('输入白名单内的群号或 QQ 号…').fill('420042');
      await page.getByPlaceholder('测试文本…').fill('fixture-test-msg');
      await allowHttpErrors(page, [503], () =>
        click(page, page.getByRole('button', { name: '发送测试' }), 'POST', '/api/test-send', 503, false), '/api/test-send');
    },
    restart: ({ page }) => allowHttpErrors(page, [503], () =>
      clickConfirm(page, page.getByRole('button', { name: '重启控制台进程' }), 'POST', '/api/restart', 503, /重启|确认/), '/api/restart'),
    'workspace-reset': ({ page }) => allowHttpErrors(page, [503], () =>
      clickConfirm(page, page.getByRole('button', { name: '重置 QQ 聊天工作区' }),
        'POST', '/api/workspace/reset', 503, /重置|确认/), '/api/workspace/reset'),
    'backup-settings': async ({ page }) => {
      await switchTab(page, '备份与还原');
      await page.locator('input[type="number"]').first().fill('5');
      await click(page, page.getByRole('button', { name: '保存备份设置' }), 'POST', '/api/backups/settings');
    },
    'backup-run': async ({ page, api, state }) => {
      const before = await api('/api/backups');
      const beforeCount = Array.isArray(before.backups) ? before.backups.length : 0;
      const started = await clickConfirm(page, page.getByRole('button', { name: '立即备份' }),
        'POST', '/api/schedule/system:backup/run', 202, /立即备份/);
      state.backupRunId = started.runId;
      const previewBtn = page.getByRole('button', { name: '预览还原' }).first();
      const refreshBtn = page.getByRole('button', { name: '刷新', exact: true }).first();
      const deadline = Date.now() + 20_000;
      while (Date.now() < deadline) {
        const [res] = await Promise.all([
          page.waitForResponse(
            r => responseMatches(r, 'GET', '/api/backups'),
            { timeout: 2000 },
          ).catch(() => null),
          refreshBtn.click().catch(() => {}),
        ]);
        const data = res ? await res.json().catch(() => null) : null;
        if (Array.isArray(data?.backups) && data.backups.length > beforeCount
          && await previewBtn.isVisible().catch(() => false)) {
          break;
        }
      }
      await usable(previewBtn);
    },
    'backup-list': async ({ page }) => {
      const res = await click(page, page.getByRole('button', { name: '刷新', exact: true }).first(), 'GET', '/api/backups');
      assert.equal(res.ok, true);
      assert(Array.isArray(res.backups) && res.backups.length > 0, `Expected non-empty backups list: ${JSON.stringify(res)}`);
      await usable(page.getByText(res.backups[0].name).first());
      await usable(page.getByRole('button', { name: '预览还原' }).first());
    },
    'backup-preview': async ({ page, state }) => {
      const row = page.locator('table tbody tr').filter({ has: page.getByRole('button', { name: '预览还原' }) }).first();
      await click(
        page,
        row.getByRole('button', { name: '预览还原' }),
        'POST',
        '/api/backups/restore/preview',
        200,
        true,
        req => {
          state.archiveName = req.postDataJSON().archive;
        },
      );
      assert(state.archiveName, 'Expected archive name in restore preview request');
    },
    'backup-restore': async ({ page, backupDir, state }) => {
      const archive = path.join(backupDir, state.archiveName);
      const parked = `${archive}.parked`;
      await fs.rename(archive, parked);
      try {
        await allowHttpErrors(page, [503], () =>
          clickConfirm(page, page.getByRole('button', { name: '确认执行还原' }),
            'POST', '/api/backups/restore', 503, /确认执行还原/), '/api/backups/restore');
      } finally {
        await fs.rename(parked, archive).catch(error => { if (error.code !== 'ENOENT') throw error; });
      }
    },
    'release-status': async ({ page }) => {
      await switchTab(page, '更新与依赖');
      await usable(page.getByText('v99.0.0').first());
    },
    'release-approve': ({ page }) => allowHttpErrors(page, [409], () =>
      clickConfirm(page, page.getByRole('button', { name: '批准更新' }),
        'POST', '/api/releases/approve', 409, /批准|确认/), '/api/releases/approve'),
    'release-policy': async ({ page }) => {
      await page.locator('section').filter({ hasText: '更新策略' }).locator('select').first().selectOption('auto');
      await click(page, page.getByRole('button', { name: '保存更新策略' }), 'POST', '/api/releases/settings');
    },
    dependencies: async ({ page }) => {
      await usable(page.getByText('2.4.1').first());
    },
    'dependencies-check': ({ page }) => click(page, page.getByRole('button', { name: '检查依赖更新' }), 'POST', '/api/dependencies/check'),
    'dependencies-approve': ({ page }) => clickConfirm(page, page.getByRole('button', { name: '批准升级' }).first(),
      'POST', '/api/dependencies/approve', 200, /批准升级/),
  },

  audit: {
    recent: async ({ page }) => {
      await usable(page.locator('table tbody tr').first());
    },
    older: async ({ page, api }) => {
      for (let i = 0; i < 55; i++) {
        await api('/api/socialV2/config', { initialPromptMaxChars: 4000 + i });
      }
      await click(page, page.getByRole('button', { name: '刷新视图' }), 'GET', '/api/audit/recent');
      await usable(page.locator('table tbody tr').first());
      await click(page, page.getByRole('button', { name: /加载更多历史记录/ }), 'GET', /^\/api\/audit\/recent\?limit=100$/);
    },
    undo: async ({ page, api }) => {
      const drawer = inspectorDrawer(page);
      const undo = drawer.getByRole('button', { name: '撤销该变更' });
      const closeAfterUndo = async () => {
        await usable(drawer.getByText('撤销已执行'));
        await drawer.getByRole('button', { name: '关闭抽屉' }).click();
        await drawer.waitFor({ state: 'hidden', timeout: 5000 });
      };

      const fileRow = page.locator('table tbody tr').filter({ hasText: '/api/socialV2/config' }).first();
      await fileRow.getByRole('button', { name: '检视 / 撤销' }).click();
      const fileUndo = await clickConfirm(page, undo, 'POST', '/api/audit/undo', 200, /确认撤销/);
      assert.deepEqual(fileUndo.restored, ['config/config.json']);
      await closeAfterUndo();

      const key = 'security.interceptNotify';
      const currentValue = async () => (await api('/api/settings')).settings.find(s => s.key === key).value;
      const before = await currentValue();
      assert.equal(typeof before, 'boolean');
      await api('/api/security', { interceptNotify: !before, confirm: true });
      assert.equal(await currentValue(), !before);
      const recent = await click(page, page.getByRole('button', { name: '刷新视图' }), 'GET', '/api/audit/recent');
      const entry = recent.entries.find(e => e.path === '/api/security' && e.method === 'POST');
      assert.equal(entry.version, 2);
      assert.deepEqual(entry.files, []);
      assert.deepEqual(entry.settingsChanges.map(change => change.key), [key]);

      await page.getByPlaceholder('搜索路径、ID、对象或报错…').fill(entry.id);
      await page.getByRole('button', { name: '可撤销', exact: true }).click();
      await page.getByRole('button', { name: '检视 / 撤销' }).click();
      await usable(drawer.getByText(key, { exact: true }));
      await allowHttpErrors(page, [409], () => clickConfirm(page, undo, 'POST', '/api/audit/undo', 409,
        /确认撤销/, request => assert.deepEqual(request.postDataJSON(), { id: entry.id })), '/api/audit/undo');
      assert.equal(await currentValue(), !before);
      const policyUndo = await observe(page, 'POST', '/api/audit/undo', () => confirmDialog(page, /强制确认撤销/),
        200, true, request => assert.deepEqual(request.postDataJSON(), { id: entry.id, confirm: true }));
      assert.deepEqual(policyUndo.restored, []);
      await closeAfterUndo();
      assert.equal(await currentValue(), before);
    },
    'turns-stuck': async ({ page }) => {
      await switchTab(page, '恢复与中断记录');
      await usable(page.getByText('fixture-paused-turn').first());
    },
    'turns-resolve': ({ page }) => clickConfirm(page, page.getByRole('button', { name: '重试回合' }).first(),
      'POST', '/api/turns/resolve', 200, /重试|确认/),
    'inbound-gaps': async ({ page }) => {
      await usable(page.getByText('Fixture gap').first());
    },
    'inbound-retry': ({ page }) => clickConfirm(page, page.getByRole('button', { name: '重试缺口' }).first(),
      'POST', '/api/inbound/gaps/retry', 200, /确认重试缺口/),
    'recovery-record': async ({ page }) => {
      const rec = await click(
        page,
        page.getByRole('button', { name: '刷新视图' }).first(),
        'GET',
        /^\/api\/recovery-record/,
      );
      assert.equal(rec.ok, true);
      await usable(page.getByText(/依赖与恢复运行记录/).first());
      await usable(page.getByText('Fixture recovery entry').first());
    },
  },

  auth: {
    setup: async ({ page, state }) => {
      const initialPhrase = 'fixture-phrase-one';
      const canonical = state.canonicalOrigin;
      await page.goto(`${canonical}/setup`, { waitUntil: 'domcontentloaded' });
      await page.locator('#setup-console-token').fill(state.token);
      await page.locator('#setup-password').fill(initialPhrase);
      await page.locator('#setup-password-confirm').fill(initialPhrase);
      // The overview and shell can render before these authenticated reads
      // settle. Observe their successful responses before the next walk logs out.
      await Promise.all([
        observe(page, 'GET', '/api/tokens/series', async () => {}),
        observe(page, 'GET', '/api/socialV2/states', async () => {}),
        observe(page, 'GET', '/api/qq/login', async () => {}),
        click(page, page.getByRole('button', { name: '完成设置并进入控制台' }), 'POST', '/api/auth/first-run'),
      ]);
      await page.waitForURL(url => url.pathname === '/');
      // Setup navigates before the shell and overview have finished their authenticated reads.
      await usable(page.locator('header').getByText(/^(运行中|已暂停)$/));
      await usable(page.getByText(/^上次更新 \d{2}:\d{2}:\d{2}$/));
      state.authPhrase = initialPhrase;
    },
    login: async ({ page, state }) => {
      if (new URL(page.url()).pathname !== '/login') {
        const signOutBtn = page.getByRole('button', { name: '退出登录' });
        if (await signOutBtn.isVisible().catch(() => false)) {
          await allowHttpErrors(page, [401], async () => {
            await click(page, signOutBtn, 'POST', '/api/auth/logout');
            await page.waitForURL(url => url.pathname === '/login');
          }, '/api/');
        } else {
          await page.goto(`${state.canonicalOrigin}/login`, { waitUntil: 'domcontentloaded' });
        }
      }
      await page.getByPlaceholder('输入管理员密码…').fill(state.authPhrase);
      await click(page, page.getByRole('button', { name: '登录' }).first(), 'POST', '/api/auth/login');
      await page.waitForURL(url => url.pathname === '/');
    },
  },

  security: {
    'browser-sessions': async ({ page, state }) => {
      const canonical = new URL(state.canonicalOrigin);
      const body = JSON.stringify({ password: state.authPhrase });
      await new Promise((resolve, reject) => {
        const req = httpRequest({
          host: '127.0.0.1',
          port: Number(canonical.port),
          path: '/api/auth/login',
          method: 'POST',
          headers: {
            host: canonical.host,
            origin: state.canonicalOrigin,
            'content-type': 'application/json',
            'content-length': Buffer.byteLength(body),
          },
        }, res => {
          const chunks = [];
          res.on('data', chunk => chunks.push(chunk));
          res.on('end', () => {
            if (res.statusCode === 200) resolve();
            else reject(new Error(`Secondary browser login HTTP ${res.statusCode}: ${Buffer.concat(chunks).toString('utf8')}`));
          });
        });
        req.setTimeout(5000, () => req.destroy(new Error('Secondary browser login timeout')));
        req.on('error', reject);
        req.write(body);
        req.end();
      });
      await page.goto(`${state.canonicalOrigin}/security`, { waitUntil: 'domcontentloaded' });
      await page.locator('h1').filter({ hasText: '权限与安全' }).waitFor({ state: 'visible' });
      await usable(page.getByText('当前会话').first());
      const res = await clickConfirm(page, page.getByRole('button', { name: '注销其他会话' }),
        'POST', '/api/auth/sessions/revoke', 200, /确认吊销/,
        req => assert.equal(req.postDataJSON().others, true));
      assert.equal(res.revoked, 1);
    },
    'password-change': async ({ page, state }) => {
      const nextPhrase = 'fixture-phrase-two';
      await page.getByPlaceholder('输入当前管理员密码').fill(state.authPhrase);
      await page.getByPlaceholder('输入新密码', { exact: true }).fill(nextPhrase);
      await page.getByPlaceholder('再次输入新密码', { exact: true }).fill(nextPhrase);
      await click(page, page.getByRole('button', { name: '更新密码' }), 'POST', '/api/auth/change-password');
      state.authPhrase = nextPhrase;
    },
    'local-password': async ({ page }) => {
      const sw = page.getByRole('switch', { name: '本机回环仍需密码登录' });
      await clickConfirm(page, sw, 'POST', '/api/security', 200, /确认修改/);
      await page.locator('[role="dialog"]').waitFor({ state: 'hidden', timeout: 5000 });
      await clickConfirm(page, sw, 'POST', '/api/security', 200, /确认修改/);
      await page.locator('[role="dialog"]').waitFor({ state: 'hidden', timeout: 5000 });
    },
    'allow-list': async ({ page }) => {
      await page.getByPlaceholder('每行一个 QQ 号').fill(`${OWNER}\n90002`);
      await clickConfirm(page, page.getByRole('button', { name: '保存白名单' }), 'POST', '/api/settings/set', 200, /保存白名单/);
    },
    'deny-list': async ({ page }) => {
      await page.getByPlaceholder('每行一个拦截 QQ 号').fill('90001');
      await clickConfirm(page, page.getByRole('button', { name: '保存白名单' }), 'POST', '/api/settings/set', 200, /保存白名单/);
    },
    owner: async ({ page }) => {
      await page.getByPlaceholder('留空表示取消绑定主人 QQ').fill(String(OWNER + 1));
      await clickConfirm(page, page.getByRole('button', { name: '保存白名单' }), 'POST', '/api/settings/set', 200, /保存白名单/);
    },
    'security-notify': async ({ page }) => {
      await clickConfirm(page, page.getByRole('switch', { name: '出站拦截后通知主人' }), 'POST', '/api/security', 200, /确认修改/);
    },
    'security-harden': ({ page }) => click(page, page.getByRole('button', { name: '重新加固目录' }), 'POST', '/api/security'),
    'authorize-read': async ({ page }) => {
      await page.getByPlaceholder('例如 private:10001 或 group:10001').fill(GROUP_KEY);
      await page.getByPlaceholder('输入待验证的会话令牌').fill(TOKENS[GROUP_KEY]);
      await click(page, page.getByRole('button', { name: '验证读取权限' }), 'POST', '/api/authorize/read');
    },
    'memory-access': async ({ page }) => {
      await page.getByPlaceholder('readerId (如 private:10001)').fill(GROUP_KEY);
      await page.getByPlaceholder('目标 readId').fill(GROUP_KEY);
      await click(page, page.getByRole('button', { name: '添加 ACL 授权' }), 'POST', '/api/memory/acl');
      await clickConfirm(page, page.getByRole('button', { name: '撤销', exact: true }).first(), 'POST', '/api/memory/acl', 200, /撤销|确认/);
    },
    'token-rotate': async ({ page }) => {
      await page.getByPlaceholder('可选：手动指定新控制台令牌（留空则自动生成）').fill('fixture-rotated-console-token-01');
      await clickConfirm(page, page.getByRole('button', { name: '轮换控制台令牌' }), 'POST', '/api/console/token', 200, /轮换|确认/);
    },
  },
  rules: {
    'redline-toggle': async ({ page }) => {
      const sw = page.getByRole('switch', { name: '禁止外发泄露' });
      await clickConfirm(page, sw, 'POST', '/api/rules/toggle', 200, /确认关闭红线/);
      await click(page, sw, 'POST', '/api/rules/toggle');
    },
    'triggered-toggle': async ({ page }) => {
      for (const name of [
        '坦诚非真人身份（按轮触发）',
        '危机信号认真回应（按轮触发）',
        '危机信号私聊通知管理员',
      ]) {
        const sw = page.getByRole('switch', { name });
        await click(page, sw, 'POST', '/api/rules/toggle');
        await click(page, sw, 'POST', '/api/rules/toggle');
      }
    },
    'boundary-toggle': async ({ page }) => {
      const sw = page.getByRole('switch', { name: '被冒犯时可回怼拒绝' });
      await click(page, sw, 'POST', '/api/rules/toggle');
      await click(page, sw, 'POST', '/api/rules/toggle');
    },
  },
};
