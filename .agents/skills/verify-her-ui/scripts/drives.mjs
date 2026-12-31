import fs from 'node:fs';
import path from 'node:path';
import { isDeepStrictEqual as equal } from 'node:util';
import { attachIssueWatchers } from '../../../../her/tests/ui/issueWatchers.mjs';
import { normalizeHttpAllowanceRule } from '../../../../her/tests/ui/httpAllowance.mjs';
import { api, canonical, consoleOrigin, conversation, doctor, group } from './runtime.mjs';
import { blocked, check, env, plain, reason, write } from './safety.mjs';

const journeys = new Map([
  ['overview-and-auth', 'Guest refused, browser session issued, refreshed mode matches backend'],
  ['conversations-and-settings', 'Admitted group and local password switch match checked settings'],
  ['persona-and-rules', 'Library controls and three rule categories match live reads'],
  ['models-schedule-and-system', 'Model, schedule and runtime panels mount and four redirects resolve'],
  ['faults-and-unavailable', 'Guest denied, SPA fallback and exact unavailable responses verified'],
]);
const manual = new Set(['memory', 'behavior', 'security', 'audit', 'webview2-desktop-shell',
  'faults-and-concurrency', 'overview', 'authentication', 'conversations', 'settings', 'rules',
  'persona', 'models', 'schedule', 'system', 'webview2', 'inspection', 'palette']);
const headings = {
  '/': '总览', '/setup': '首次设置管理员密码', '/login': 'HER 控制台登录',
  '/conversations': '会话', '/settings': '全部设置与变更历史', '/persona': '人设与提示词',
  '/rules': '规则集', '/models': '模型与用量', '/schedule': '日程与任务', '/system': '运维与备份',
};
const tabs = {
  '/settings': ['设置索引', '变更历史'], '/persona': ['人设库', '自改建议', '仿真提示词'],
  '/models': ['模型路由', '用量与花费'], '/schedule': ['即将执行与提醒', '任务运行历史'],
  '/system': ['运行控制', '备份与还原', '更新与依赖'],
};
const button = (scope, name) => scope.getByRole('button', { name, exact: true });
const visible = locator => locator.waitFor({ state: 'visible' });

async function observe(page, method, route, status, action) {
  const [response] = await Promise.all([
    page.waitForResponse(r => new URL(r.url()).pathname === route && r.request().method() === method),
    action(),
  ]);
  check(response.status() === status, method + ' ' + route + ' returned ' + response.status());
  const body = await response.json();
  check(body && (status >= 400 ? body.ok === false : body.ok !== false), 'Unexpected result on ' + route);
  return body;
}

async function restrict(context, s, issues) {
  const origins = new Set([consoleOrigin(s), canonical(s)]);
  const allowed = url => {
    const target = new URL(url);
    return target.protocol === 'http:' && !target.username && !target.password && origins.has(target.origin);
  };
  await context.route('**/*', async route => {
    const req = route.request();
    if (!allowed(req.url())) {
      issues.push('external request');
      return route.abort();
    }
    return route.continue();
  });
  await context.routeWebSocket('**/*', socket => {
    issues.push('websocket');
    return socket.close();
  });
  context.on('page', page => {
    page.on('framenavigated', frame => {
      if (frame.url() !== 'about:blank' && !allowed(frame.url())) issues.push('external navigation');
    });
    page.on('popup', () => issues.push('popup'));
  });
}

async function walk(s, page, proof, before, record, capture) {
  const origin = canonical(s);
  const checkPage = async (route, heading = headings[route]) => {
    await page.waitForURL(url => url.origin === origin && url.pathname === route);
    await visible(page.getByRole('heading', { name: heading, level: 1, exact: true }));
    const labels = tabs[route] ?? [];
    for (const name of labels) await visible(page.getByRole('tab', { name, exact: true }));
    if (labels.length) await visible(page.getByRole('tab', { name: labels[0], selected: true, exact: true }));
    record({ route, h1: heading, tabs: labels });
  };
  const navigate = async (route, read, heading) => {
    proof.step = 'Load ' + route;
    await observe(page, 'GET', read, 200, async () => {
      const doc = await page.goto(origin + route, { waitUntil: 'domcontentloaded' });
      check(doc?.status() === 200, 'Document failed on ' + route);
    });
    await checkPage(route, heading);
  };

  proof.step = 'Verify guest refusal and browser gate';
  await api(s, '/api/status', false, 401);
  const auth = await observe(page, 'GET', '/api/auth/status', 200, () => page.goto(origin + '/'));
  check(auth.authenticated === false && auth.passwordSet === before.passwordSet, 'Expected a fresh guest');
  const setup = !auth.passwordSet;
  await checkPage(setup ? '/setup' : '/login');
  record({ guestStatus: 401, gate: setup ? 'setup' : 'login' });
  await capture('before');
  proof.step = 'Submit browser form and verify cookie';
  if (setup) {
    await page.locator('#setup-console-token').fill(s.consoleToken);
    await page.locator('#setup-password-confirm').fill(s.password);
  }
  await page.locator(setup ? '#setup-password' : '#login-password').fill(s.password);
  const endpoint = setup ? '/api/auth/first-run' : '/api/auth/login';
  await observe(page, 'POST', endpoint, 200,
    () => button(page, setup ? '完成设置并进入控制台' : '登录控制台').click());
  await checkPage('/');
  const cookies = await page.context().cookies(origin);
  check(cookies.some(c => c.name.startsWith('her_browser_' + s.port + '_') &&
    c.httpOnly && c.sameSite === 'Strict' && c.path === '/'), 'Expected a strict browser session');
  const verified = await page.evaluate(async () => {
    const data = await (await fetch('/api/auth/status')).json();
    return data.authenticated && data.authKind === 'browser';
  });
  check(verified, 'Browser grant absent');
  record({ method: 'POST', endpoint, status: 200, browserGrant: true });
  proof.step = 'Read saved mode';
  await visible(page.getByText('已保存的参与模式 ' + before.mode, { exact: true }));
  const mode = page.getByLabel('全局参与模式', { exact: true });
  check(await mode.inputValue() === before.mode, 'Displayed mode differs from status');
  await capture('overview');
  const observed = { guestStatus: 401, gate: setup ? 'setup' : 'login', mode: before.mode };
  switch (proof.feature) {
    case 'overview-and-auth': {
      proof.step = 'Refresh status';
      // Clear already-scheduled background polling intervals and wait for a newly issued request.
      const cleared = await page.evaluate(() => window.__herPausePolls());
      check(cleared >= 0, 'Failed to suspend polling intervals');
      const [request] = await Promise.all([
        page.waitForRequest(r => new URL(r.url()).pathname === '/api/status' && r.method() === 'GET'),
        button(page, '立即刷新').click(),
      ]);
      const response = await request.response();
      check(response?.status() === 200, 'GET /api/status returned ' + response?.status());
      const fresh = await response.json();
      check(fresh && fresh.ok !== false && fresh.mode === before.mode && await mode.inputValue() === fresh.mode, 'Refresh mismatch');
      observed.refreshed = true;
      record({ action: '立即刷新', mode: fresh.mode, pausedIntervals: cleared });
      break;
    }
    case 'conversations-and-settings': {
      await navigate('/conversations', '/api/socialV2/states');
      const convSearch = page.getByLabel('搜索会话名、ID、人设、路由');
      await convSearch.fill('no-such-conversation-verify');
      await visible(page.getByText('没有匹配的会话', { exact: true }));
      await convSearch.fill(conversation);
      const row = page.getByRole('row').filter({ hasText: conversation });
      await visible(row.getByText('已允许', { exact: true }));
      const states = await api(s, '/api/socialV2/states');
      check(states.conversations.some(c => c.key === conversation), 'Missing synthetic conversation');
      observed.admittedGroup = group;
      await capture('conversations');
      await navigate('/settings', '/api/settings');
      const key = 'security.requirePasswordLocally';
      const settingSearch = page.getByPlaceholder('搜索设置键名、标签、说明或分组…');
      await settingSearch.fill('no.such.setting.verify');
      await visible(page.getByText('没有匹配的设置项', { exact: true }));
      check(await page.locator('[data-setting-key]').count() === 0, 'Settings cards remained on non-match filter');
      await settingSearch.fill(key);
      const card = page.locator('[data-setting-key="' + key + '"]');
      await visible(card.getByRole('switch', { checked: before.requirePasswordLocally }));
      await visible(card.getByText('开启', { exact: true }).first());
      observed.setting = { key, value: true };
      record({ filterGroup: group, checkedSetting: key, emptyFilterChecked: true });
      await capture('settings');
      break;
    }
    case 'persona-and-rules': {
      await navigate('/persona', '/api/personas');
      await visible(button(page, '新建人设'));
      observed.personas = (await api(s, '/api/personas')).personas.length;
      if (!observed.personas) await visible(page.getByText('暂无人设').first());
      await capture('persona');
      await navigate('/rules', '/api/rules');
      const { rules } = await api(s, '/api/rules');
      for (const category of ['redLine', 'triggered', 'boundary']) {
        const rule = rules.find(r => r.category === category);
        check(rule && typeof rule.enabled === 'boolean', 'Missing rule category');
        await visible(page.getByRole('switch', { name: rule.label, exact: true, checked: rule.enabled }));
      }
      observed.rules = rules.length;
      await capture('rules');
      break;
    }
    case 'models-schedule-and-system': {
      await navigate('/models', '/api/settings/models');
      await visible(page.getByText('#1 · primary', { exact: true }));
      check((await api(s, '/api/settings/models')).routes[0]?.id === 'primary', 'Model route mismatch');
      observed.primary = true;
      await capture('models');
      await navigate('/schedule', '/api/schedule');
      await visible(page.getByLabel('搜索日程 ID、会话或动作'));
      const scheduleEntries = (await api(s, '/api/schedule')).entries;
      check(scheduleEntries.length > 0, 'Expected scheduled entries in fixture');
      for (const entry of scheduleEntries) {
        await visible(page.getByText(entry.id, { exact: true }).first());
      }
      observed.entries = scheduleEntries.length;
      await capture('schedule');
      await navigate('/system', '/api/schedule/tasks');
      await visible(button(page, '重启控制台进程'));
      const desiredState = (await api(s, '/api/schedule/tasks')).desired.state;
      check(desiredState === 'running', 'Runtime state mismatch');
      await visible(page.getByText('目标状态：' + desiredState, { exact: true }));
      observed.running = true;
      await capture('system');
      observed.redirects = {};
      for (const [from, to] of [['/personas', '/persona'], ['/tasks', '/schedule'],
        ['/settings/conversations', '/conversations'], ['/settings/models', '/models']]) {
        proof.step = 'Redirect ' + from;
        const doc = await page.goto(origin + from, { waitUntil: 'domcontentloaded' });
        const previous = await doc?.request().redirectedFrom()?.response();
        check(doc?.status() === 200 && previous?.status() === 302 &&
          previous.headers().location === to, 'Wrong legacy redirect');
        await checkPage(to);
        observed.redirects[from] = to;
        record({ from, status: 302, to });
      }
      break;
    }
    case 'faults-and-unavailable': {
      const unavailableError = 'this operation is not available in the selected runtime yet';
      await navigate('/unknown-ui-page', '/api/status', '总览');
      const unknownBody = await api(s, '/api/unknown-ui-probe', true, 503);
      check(unknownBody.error === unavailableError, 'Unexpected 503 error on /api/unknown-ui-probe');
      await api(s, '/assets/absent-probe.js', false, 404);
      observed.missingAsset = 404;
      observed.unknownApi = 503;
      await capture('fallback');
      await navigate('/system', '/api/schedule/tasks');
      const unavailable = async (url, action, notice) => {
        proof.step = 'Expected unavailable ' + url;
        page.__herAllowedHttpErrors = [normalizeHttpAllowanceRule([503], { methods: ['POST'], exactPaths: [url] })];
        try {
          const body = await observe(page, 'POST', url, 503, action);
          check(body.error === unavailableError, 'Unexpected 503 error on ' + url);
          await visible(page.getByText(notice));
          observed[url] = 503;
          record({ method: 'POST', url, expected: 503, exactError: true, notice: true });
        } finally { page.__herAllowedHttpErrors = null; }
      };
      await page.getByLabel('测试发送目标类型').selectOption('group');
      await page.getByPlaceholder('输入白名单内的群号或 QQ 号…').fill(String(group));
      await page.getByPlaceholder('测试文本…').fill('isolated fixture');
      await unavailable('/api/test-send', () => button(page, '发送测试').click(), /本地测试发消息路由.*状态码 503/);
      await capture('send-unavailable');
      await button(page, '重置 QQ 聊天工作区').click();
      await unavailable('/api/workspace/reset', () => button(page.getByRole('dialog'), '确认重置工作区').click(),
        /工作区重置接口.*HTTP 503/);
      break;
    }
  }
  await page.waitForLoadState('networkidle');
  await capture('after');
  return observed;
}

async function browse(s, browserInfo, proof, before, dir) {
  check(!process.env.SELENIUM_REMOTE_URL, 'Refusing remote SELENIUM_REMOTE_URL');
  const { chromium, info } = browserInfo;
  const childEnv = env(s);
  const browserEnv = { ...childEnv };
  if (process.platform === 'win32') {
    for (const key of ['USERPROFILE', 'SystemDrive', 'HOMEDRIVE', 'HOMEPATH', 'ProgramData',
      'ALLUSERSPROFILE', 'PROGRAMFILES', 'PROGRAMFILES(X86)', 'PUBLIC', 'PROCESSOR_ARCHITECTURE',
      'NUMBER_OF_PROCESSORS', 'OS']) {
      if (process.env[key]) browserEnv[key] = process.env[key];
    }
  }
  // Playwright creates its own scratch directories using the Node parent's temp path.
  for (const key of ['TMP', 'TEMP', 'TMPDIR']) process.env[key] = childEnv[key];
  const actions = plain(path.join(dir, 'actions.jsonl'));
  const record = action => fs.appendFileSync(actions, JSON.stringify({ at: new Date().toISOString(), ...action }) + '\n');
  fs.writeFileSync(actions, '', { mode: 0o600 });
  const shots = plain(path.join(dir, 'screenshots'));
  fs.mkdirSync(shots, { recursive: true });
  proof.step = 'Start ' + info.selected;
  const browser = await chromium.launch({
    executablePath: info.executablePath, headless: true, env: browserEnv, timeout: 20000,
    // Redirect hops may bypass Playwright routing. Only the two console origins bypass the refusal stub.
    args: ['--disable-background-networking', '--disable-quic',
      '--proxy-server=' + new URL(consoleOrigin(s)).hostname + ':1',
      '--proxy-bypass-list=<-loopback>;' + consoleOrigin(s) + ';' + canonical(s),
      '--host-resolver-rules=MAP her.localhost ' + new URL(consoleOrigin(s)).hostname + ', MAP * ~NOTFOUND'],
  }).catch(() => blocked('Headless browser could not start'));
  try {
    proof.browser = { name: info.selected, version: browser.version() };
    const context = await browser.newContext({ viewport: { width: 1100, height: 760 },
      serviceWorkers: 'block', acceptDownloads: false, colorScheme: 'light' });
    const issues = [];
    try {
      await restrict(context, s, issues);
      const page = await context.newPage();
      await page.addInitScript(() => {
        const ids = new Set();
        const origSet = window.setInterval.bind(window);
        const origClear = window.clearInterval.bind(window);
        window.setInterval = (...args) => {
          const id = origSet(...args);
          ids.add(id);
          return id;
        };
        window.clearInterval = id => {
          ids.delete(id);
          return origClear(id);
        };
        window.__herPausePolls = () => {
          const count = ids.size;
          for (const id of ids) origClear(id);
          ids.clear();
          window.setInterval = () => 0;
          return count;
        };
      });
      page.setDefaultTimeout(15000);
      const watcher = attachIssueWatchers(page, () => 'redacted');
      const capture = async name => {
        const target = plain(path.join(shots, name + '.png'));
        const bytes = await page.screenshot({ animations: 'disabled', mask: [page.locator('input[type=password]')] });
        fs.writeFileSync(target, bytes, { mode: 0o600 });
        proof.screenshots.push(name + '.png');
        record({ capture: name });
      };
      try {
        proof.observed = await walk(s, page, proof, before, record, capture);
      } finally {
        issues.push(...await watcher.drain());
        watcher.detach();
        proof.issues = { console: 0, page: 0, http: 0, other: 0 };
        for (const issue of issues) {
          const type = issue.startsWith('console.error') ? 'console' : issue.startsWith('pageerror') ? 'page'
            : issue.startsWith('http ') ? 'http' : 'other';
          proof.issues[type]++;
        }
      }
      check(!issues.length, 'Unexpected browser issues');
    } finally { await context.close(); }
  } finally { await browser.close(); }
}

export async function drive(s, feature) {
  check(journeys.has(feature) || manual.has(feature), 'See features/README.md for valid feature slugs');
  const dir = plain(path.join(s.evidenceDir, feature));
  const proofFile = path.join(dir, 'proof.json');
  const proof = {
    status: 'fail', reason: 'Drive interrupted before completion', feature, runId: s.runId,
    platform: s.platform, commit: s.commit, executableSha256: s.executableSha256, profile: s.fixtureProfile,
    expected: journeys.get(feature), screenshots: [], limits: 'Synthetic console only, no delivery or native UI',
  };
  write(proofFile, proof);
  try {
    if (manual.has(feature)) {
      const desktop = feature.startsWith('webview2');
      proof.status = 'not-run';
      proof.reason = desktop
        ? 'Windows with HER_UI_BROWSER unset, run node her/tests/ui/run.mjs for WebView2'
        : 'Set HER_UI_BROWSER=chromium and run node her/tests/ui/run.mjs for the full walk';
      proof.instructions = 'Set HER_TEST_CLI, HER_UI_OUTPUT and HER_UI_COMMIT per features/README.md. ' +
        'Isolate externally because fixture.mjs omits public-host blocking.';
      process.exitCode = 2;
      return proof;
    }
    proof.step = 'Preflight';
    const ready = await doctor(s);
    const before = ready.report.backend;
    write(path.join(dir, 'before.json'), before);
    await browse(s, ready, proof, before, dir);
    proof.step = 'Independent backend readback';
    const after = (await doctor(s)).report.backend;
    write(path.join(dir, 'after.json'), after);
    proof.effects = { passwordInitialized: !before.passwordSet && after.passwordSet,
      backendMatches: equal({ ...before, passwordSet: true }, after),
      sources: ['/api/status', '/api/auth/status', '/api/settings', 'data/mode.json'] };
    write(path.join(dir, 'side-effects.json'), proof.effects);
    check(proof.effects.backendMatches, 'Unexpected backend change');
    proof.status = 'pass';
    delete proof.reason;
    delete proof.step;
    return proof;
  } catch (e) {
    proof.status = e.blocked ? 'blocked' : 'fail';
    proof.reason = reason(e);
    throw e;
  } finally { write(proofFile, proof); }
}
