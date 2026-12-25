import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import { request as httpRequest } from 'node:http';
import path from 'node:path';
import { developmentRoot } from '../../../scripts/fixture-paths.mjs';
import { validateCatalogue } from './catalogue.mjs';
import { runFaultSuite, verifySharedStatus } from './faults.mjs';
import { verifyPalette } from './palette.mjs';
import { verifyBehaviorLinks, verifyRetainedList } from './inspection.mjs';
import { CONSOLE_TOKEN, withFixture } from './fixture.mjs';
import { writeReport } from './report.mjs';
import { allowHttpErrors, allowNetworkAborts, openPage, pages, unavailablePages, walks } from './walk.mjs';
import { verifySchedule } from './schedule.mjs';

const catalogue = JSON.parse(await fs.readFile(new URL('./catalogue.json', import.meta.url)));
validateCatalogue(catalogue, walks, unavailablePages);
if (process.argv.includes('--validate-catalogue')) {
  console.log('Console catalogue matches the declared walks');
  process.exit(0);
}

const { HER_TEST_CLI, HER_UI_COMMIT, HER_UI_OUTPUT } = process.env;
const browserOption = process.env.HER_UI_BROWSER ?? '';
assert(HER_TEST_CLI && path.isAbsolute(HER_TEST_CLI), 'Set HER_TEST_CLI to the absolute path of the development her-cli');
assert(HER_UI_OUTPUT && path.isAbsolute(HER_UI_OUTPUT), 'Set HER_UI_OUTPUT to an absolute artifact parent directory');
assert(/^[a-f0-9]{40}$/.test(HER_UI_COMMIT ?? ''), 'Set HER_UI_COMMIT to the full source commit SHA');
assert(['linux', 'win32'].includes(process.platform), 'The hosted matrix supports Linux and Windows');
assert(browserOption === '' || browserOption === 'webview-status',
  `Unsupported HER_UI_BROWSER value: ${browserOption} (expected unset or webview-status)`);

const isWindows = process.platform === 'win32';
const isWebViewStatus = browserOption === 'webview-status';
if (isWebViewStatus) {
  assert(isWindows, 'HER_UI_BROWSER=webview-status is only supported on Windows');
}

let AxeBuilder;
let chromium;
let withWebView;
let withWebViewStatus;
let verifySharedStatusWebView;
if (isWebViewStatus) {
  ({ withWebView: withWebViewStatus, verifySharedStatusWebView } = await import('./webviewStatus.mjs'));
} else {
  ([{ default: AxeBuilder }, { chromium }, { withWebView }] = await Promise.all([
    import('@axe-core/playwright'),
    import('playwright'),
    import('./webview.mjs'),
  ]));
}

const PRIMARY_VIEWPORT = { width: 1100, height: 760 };
const NARROW_VIEWPORT = { width: 900, height: 800 };
const LINUX_MATRIX = [
  { viewport: PRIMARY_VIEWPORT, theme: 'light', includeCaptures: true },
  { viewport: NARROW_VIEWPORT, theme: 'dark', includeCaptures: false },
];
const LEGACY_REDIRECTS = [
  ['/personas', '/persona'],
  ['/tasks', '/schedule'],
  ['/settings/conversations', '/conversations'],
  ['/settings/models', '/models'],
];
const SPOT_DARK_ROUTES = ['/', '/conversations', '/models'];
const WEBVIEW_ROUTES = [
  { route: '/', heading: '总览' },
  { route: '/conversations', heading: '会话' },
  { route: '/persona', heading: '人设与提示词' },
  { route: '/models', heading: '模型与用量' },
  { route: '/schedule', heading: '日程与任务' },
  { route: '/settings', heading: '全部设置与变更历史' },
];

const viewportSize = ({ width, height }) => `${width}x${height}`;
const platform = isWindows ? 'windows' : 'linux';
const directory = path.join(HER_UI_OUTPUT, `console-ui-${HER_UI_COMMIT}-${platform}${isWebViewStatus ? '-webview-status' : ''}`);
developmentRoot(HER_UI_OUTPUT, HER_TEST_CLI);
developmentRoot(directory, HER_TEST_CLI);
await fs.mkdir(HER_UI_OUTPUT, { recursive: true });
await fs.mkdir(directory);
await fs.mkdir(path.join(directory, 'screenshots'));
const report = {
  commit: HER_UI_COMMIT,
  platform,
  browsers: {},
  screenshots: [],
  a11y: { scans: [], findings: [] },
  faults: [],
  functions: [],
  errors: [],
};
const checks = new Map();
const blocked = new Map();

function fixtureMessage(error) {
  const message = error instanceof Error ? error.message : String(error);
  return message.replace(/([?&]token=)[^\s&"'#]+/g, '$1[redacted]');
}

function canonicalOrigin(origin) {
  const u = new URL(origin);
  u.hostname = 'her.localhost';
  return u.origin;
}

function allowedOrigins(origin) {
  return new Set([origin, canonicalOrigin(origin)]);
}

async function restrictToConsole(context, origin) {
  const origins = allowedOrigins(origin);
  await context.route('**/*', route => origins.has(new URL(route.request().url()).origin)
    ? route.continue() : route.abort());
  await context.routeWebSocket('**/*', socket => socket.close());
}

function attachIssueWatchers(page) {
  const issues = [];
  const allowedConsoleStatuses = new Set();
  const isAllowedHttp = (status, pathname) => {
    const allowed = page.__herAllowedHttpErrors;
    if (!allowed?.statuses?.has(status)) return false;
    return !allowed.pathPrefix || pathname.startsWith(allowed.pathPrefix);
  };
  const onResponse = res => {
    const status = res.status();
    if (status < 400) return;
    let pathname = '';
    try {
      pathname = new URL(res.url()).pathname;
    } catch {
      pathname = res.url();
    }
    if (isAllowedHttp(status, pathname)) {
      allowedConsoleStatuses.add(status);
      return;
    }
    issues.push(`http ${status}: ${res.request().method()} ${pathname}`);
  };
  const onPageError = err => issues.push(`pageerror: ${fixtureMessage(err)}`);
  const onConsole = msg => {
    if (msg.type() !== 'error') return;
    const text = msg.text();
    if (page.__herAllowNetworkAborts && text === 'Failed to load resource: net::ERR_FAILED') return;
    const m = text.match(/status of (\d{3})\b/);
    if (m && allowedConsoleStatuses.has(Number(m[1]))) return;
    issues.push(`console.error: ${text}`);
  };
  page.on('response', onResponse);
  page.on('pageerror', onPageError);
  page.on('console', onConsole);
  return {
    reset: async () => {
      // Retain any delayed issues/CSP events emitted between checks so drain() cannot miss them.
      allowedConsoleStatuses.clear();
    },
    drain: async () => {
      const csp = await page.evaluate(() => {
        const list = window.__herCspViolations ?? [];
        window.__herCspViolations = [];
        return list;
      }).catch(() => []);
      const startup = page.__herStartupIssues?.splice(0) ?? [];
      const out = [...startup, ...issues, ...csp.map(v => `csp: ${v}`)];
      issues.length = 0;
      allowedConsoleStatuses.clear();
      return out;
    },
    detach: () => {
      page.off('response', onResponse);
      page.off('pageerror', onPageError);
      page.off('console', onConsole);
    },
  };
}

async function assertNoOverflow(page, label) {
  const metrics = await page.evaluate(() => {
    const main = document.querySelector('main');
    return {
      scrollWidth: document.documentElement.scrollWidth,
      innerWidth: window.innerWidth,
      mainScrollWidth: main ? main.scrollWidth : 0,
      mainClientWidth: main ? main.clientWidth : window.innerWidth,
    };
  });
  assert(metrics.scrollWidth <= metrics.innerWidth + 1,
    `${label}: document horizontal overflow ${metrics.scrollWidth} > ${metrics.innerWidth}`);
  assert(metrics.mainScrollWidth <= metrics.mainClientWidth + 1,
    `${label}: main horizontal overflow ${metrics.mainScrollWidth} > ${metrics.mainClientWidth}`);
}

async function withPage(browser, viewport, origin, run, { theme = 'light', storageState } = {}) {
  const context = await browser.newContext({
    viewport, colorScheme: theme, timezoneId: 'UTC', serviceWorkers: 'block', storageState,
  });
  try {
    await restrictToConsole(context, origin);
    await context.addInitScript(t => {
      try {
        window.localStorage.setItem('herTheme', t);
      } catch {
        // Ignore non-origin storage contexts like about:blank.
      }
      if (!window.__herCspHooked) {
        window.__herCspHooked = true;
        window.__herCspViolations = [];
        document.addEventListener('securitypolicyviolation', ev => {
          window.__herCspViolations.push(`${ev.violatedDirective}:${ev.blockedURI}`);
        });
      }
    }, theme);
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    page.setDefaultNavigationTimeout(8000);
    await run(page, context);
  } finally {
    await context.close();
  }
}

async function runAxeScan(page, { route, theme, size }) {
  const results = await new AxeBuilder({ page })
    .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'])
    .analyze();
  const blocking = [];
  for (const violation of results.violations) {
    const nodes = violation.nodes.map(n => n.target.join(' '));
    const finding = {
      route,
      theme,
      size,
      id: violation.id,
      impact: violation.impact ?? 'unknown',
      description: violation.description,
      help: violation.help,
      helpUrl: violation.helpUrl,
      nodes,
    };
    report.a11y.findings.push(finding);
    if (violation.impact === 'critical' || violation.impact === 'serious') {
      blocking.push(`[${finding.impact}] ${finding.id}: ${finding.description} (targets: ${nodes.join(', ')})`);
    }
  }
  report.a11y.scans.push({
    route,
    theme,
    size,
    status: blocking.length > 0 ? 'fail' : 'pass',
    blockingCount: blocking.length,
    findingCount: results.violations.length,
    ...(blocking.length > 0 ? { detail: blocking.join('; ') } : {}),
  });
  if (blocking.length > 0) {
    throw new Error(`WCAG 2.1 AA blocking violation(s) on ${route} (${theme}, ${size}): ${blocking.join('; ')}`);
  }
}

async function prepareRoute(page, { route, theme, spec, origin, token, expectedHeading, openDrawer = false, skipLoad = false }) {
  await page.emulateMedia({ colorScheme: theme }).catch(() => {});
  if (!skipLoad) {
    if (spec) {
      await openPage(page, origin, route, spec, token);
    } else {
      const target = new URL(route, origin);
      if (token) target.searchParams.set('token', token);
      const nav = await page.goto(target.toString(), { waitUntil: 'domcontentloaded' });
      assert.equal(nav?.status(), 200, `GET ${route}: unexpected status ${nav?.status()}`);
      await page.waitForFunction(expected => window.location.pathname === expected, route, { timeout: 8000 });
      if (expectedHeading) {
        await page.locator('h1').filter({ hasText: expectedHeading }).first().waitFor({ state: 'visible', timeout: 10_000 });
      } else {
        await page.locator('h1').first().waitFor({ state: 'visible', timeout: 10_000 });
      }
      await page.waitForLoadState('networkidle').catch(() => {});
    }
  }
  let hasDarkStyles = theme !== 'dark';
  if (theme === 'dark') {
    await page.waitForFunction(() => document.documentElement.classList.contains('dark'), null, { timeout: 5000 });
    hasDarkStyles = await page.evaluate(() => {
      if (!document.documentElement.classList.contains('dark')) return false;
      const bg = getComputedStyle(document.body).backgroundColor;
      const m = bg.match(/^rgb\((\d+),\s*(\d+),\s*(\d+)\)$/);
      if (!m) return false;
      return Number(m[1]) <= 32 && Number(m[2]) <= 32 && Number(m[3]) <= 32;
    });
  }
  if (openDrawer) {
    const row = page.locator('table tbody tr').first();
    await row.waitFor({ state: 'visible', timeout: 8000 });
    await row.click();
    await page.getByRole('complementary', { name: '右侧详情检视抽屉' }).waitFor({ state: 'visible', timeout: 8000 });
    await page.getByText('读取会话详情中…').waitFor({ state: 'hidden', timeout: 8000 }).catch(() => {});
    await page.waitForLoadState('networkidle').catch(() => {});
  }
  return hasDarkStyles;
}

async function captureRoute(page, { browser, size, route, theme, spec, origin, token, expectedHeading, openDrawer = false, scanA11y = false }) {
  const routeSlug = (route === '/' ? 'overview' : route.slice(1).replaceAll('/', '-')) + (openDrawer ? '-drawer' : '');
  const name = `${browser}-${size}-${routeSlug}-${theme}`;
  const screenshot = async suffix => {
    const file = `screenshots/${name}${suffix}.png`;
    await page.screenshot({ path: path.join(directory, file), animations: 'disabled', timeout: 8000 });
    return file;
  };
  const watcher = attachIssueWatchers(page);
  const entry = { browser, size, route: openDrawer ? `${route}#drawer` : route, theme, hasDarkStyles: theme !== 'dark' };
  try {
    entry.hasDarkStyles = await prepareRoute(page, { route, theme, spec, origin, token, expectedHeading, openDrawer });
    if (theme === 'dark') {
      assert(entry.hasDarkStyles, `${browser} ${size} ${entry.route} (dark): computed background did not switch to dark canvas`);
    }
    await assertNoOverflow(page, `${browser} ${size} ${entry.route} (${theme})`);
    if (scanA11y) {
      await runAxeScan(page, { route: entry.route, theme, size });
    }
    const issues = await watcher.drain();
    assert.equal(issues.length, 0, issues.join('; '));
    report.screenshots.push({ ...entry, status: 'pass', file: await screenshot('') });
  } catch (error) {
    const detail = fixtureMessage(error);
    const file = await screenshot('-failed').catch(() => undefined);
    report.screenshots.push({ ...entry, status: 'fail', detail, file });
  } finally {
    watcher.detach();
  }
}

async function auditRouteA11y(page, { size, route, theme, spec, origin, expectedHeading, openDrawer = false, skipLoad = false }) {
  const targetRoute = openDrawer ? `${route}#drawer` : route;
  const watcher = attachIssueWatchers(page);
  const beforeCount = report.a11y.scans.length;
  try {
    const hasDarkStyles = await prepareRoute(page, { route, theme, spec, origin, expectedHeading, openDrawer, skipLoad });
    if (theme === 'dark') {
      assert(hasDarkStyles, `chromium ${size} ${targetRoute} (dark): computed background did not switch to dark canvas`);
    }
    await assertNoOverflow(page, `chromium ${size} ${targetRoute} (${theme})`);
    await runAxeScan(page, { route: targetRoute, theme, size });
    const issues = await watcher.drain();
    assert.equal(issues.length, 0, issues.join('; '));
  } catch (error) {
    const detail = fixtureMessage(error);
    if (report.a11y.scans.length === beforeCount) {
      report.a11y.scans.push({ route: targetRoute, theme, size, status: 'fail', blockingCount: 0, findingCount: 0, detail });
    }
    report.errors.push(`a11y ${targetRoute} (${theme}, ${size}): ${detail}`);
  } finally {
    watcher.detach();
  }
}

function probeLoopbackGet(origin, pathAndQuery, headers = {}) {
  return new Promise((resolve, reject) => {
    const url = new URL(origin);
    const req = httpRequest({
      host: '127.0.0.1',
      port: Number(url.port),
      path: pathAndQuery,
      method: 'GET',
      headers: { host: url.host, ...headers },
    }, res => {
      res.resume();
      res.on('end', () => resolve({ status: res.statusCode ?? 0, location: res.headers.location ?? null }));
    });
    req.setTimeout(5000, () => req.destroy(new Error(`Redirect probe timeout: ${origin}${pathAndQuery}`)));
    req.on('error', reject);
    req.end();
  });
}

async function verifyLegacyRedirects(browser, fixture, canonical, storageState, viewport) {
  const cookieHeader = (storageState?.cookies ?? []).map(c => `${c.name}=${c.value}`).join('; ');
  for (const [legacyPath, canonicalPath] of LEGACY_REDIRECTS) {
    const resCanonical = await probeLoopbackGet(canonical, legacyPath, cookieHeader ? { cookie: cookieHeader } : {});
    if (resCanonical.status !== 302 || resCanonical.location !== canonicalPath) {
      report.errors.push(`Canonical redirect ${legacyPath} -> ${canonicalPath}: got HTTP ${resCanonical.status} (${resCanonical.location})`);
    }
    const resAlias = await probeLoopbackGet(fixture.origin, legacyPath);
    const expectedAliasLocation = `${canonical}${canonicalPath}`;
    if (resAlias.status !== 302 || resAlias.location !== expectedAliasLocation) {
      report.errors.push(`Alias redirect ${legacyPath} -> ${expectedAliasLocation}: got HTTP ${resAlias.status} (${resAlias.location})`);
    }
  }
  await withPage(browser, viewport, fixture.origin, async page => {
    for (const [legacyPath, canonicalPath] of LEGACY_REDIRECTS) {
      await page.goto(`${canonical}${legacyPath}`, { waitUntil: 'domcontentloaded' });
      await page.waitForFunction(expected => window.location.pathname === expected, canonicalPath, { timeout: 8000 });
    }
  }, { storageState });
}

function recordBlockedWalk(group, size, detail) {
  report.errors.push(`chromium ${size} ${detail}`);
  for (const key of Object.keys(walks[group])) {
    const source = `${group}.${key}`;
    const id = `chromium/${size}/${source}`;
    if (!checks.has(id)) checks.set(id, { source, browser: 'chromium', size, status: 'fail', detail });
  }
}

async function runSingleCheck(page, group, key, fixture, browser, size, sharedState, watcher) {
  const source = `${group}.${key}`;
  const result = { source, browser, size, status: 'pass' };
  await watcher.reset();
  try {
    await walks[group][key]({ page, ...fixture, state: sharedState });
    await assertNoOverflow(page, `${browser} ${size} ${source}`);
    const issues = await watcher.drain();
    assert.equal(issues.length, 0, issues.join('; '));
  } catch (error) {
    await watcher.drain().catch(() => []);
    result.status = 'fail';
    result.detail = fixtureMessage(error);
    const file = `screenshots/${browser}-${size}-walk-${group}-${key}-failed.png`;
    await page.screenshot({ path: path.join(directory, file), animations: 'disabled', timeout: 5000 }).catch(() => {});
    console.error(browser, size, source, result.detail);
  }
  checks.set(`${browser}/${size}/${source}`, result);
}

async function runWalk(page, group, fixture, browser, size, sharedState, existingWatcher) {
  const watcher = existingWatcher ?? attachIssueWatchers(page);
  try {
    for (const key of Object.keys(walks[group])) {
      await runSingleCheck(page, group, key, fixture, browser, size, sharedState, watcher);
    }
  } finally {
    if (!existingWatcher) watcher.detach();
  }
}

async function runLinuxViewport(browser, { viewport, theme, includeCaptures }) {
  const size = viewportSize(viewport);
  // Fixture A: captures + 11 independent functional groups (may mutate social-v2 tokens via v2-reset).
  await withFixture(HER_TEST_CLI, async fixture => {
    const canonical = canonicalOrigin(fixture.origin);
    const sharedState = { token: CONSOLE_TOKEN, canonicalOrigin: canonical };
    let authState;

    if (includeCaptures) {
      await withPage(browser, NARROW_VIEWPORT, fixture.origin, async page => {
        await auditRouteA11y(page, {
          size: viewportSize(NARROW_VIEWPORT), route: '/setup', theme: 'dark',
          origin: canonical, expectedHeading: '首次设置管理员密码',
        });
      }, { theme: 'dark' });
    }

    await withPage(browser, viewport, fixture.origin, async (page, context) => {
      if (includeCaptures) {
        await captureRoute(page, {
          browser: 'chromium', size, route: '/setup', theme: 'light',
          origin: canonical, expectedHeading: '首次设置管理员密码', scanA11y: true,
        });
      }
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
    }, { theme });

    if (includeCaptures) {
      await withPage(browser, viewport, fixture.origin, async page => {
        await captureRoute(page, {
          browser: 'chromium', size, route: '/login', theme: 'light',
          origin: canonical, expectedHeading: 'HER 控制台登录', scanA11y: true,
        });
      }, { theme: 'light' });
      await withPage(browser, NARROW_VIEWPORT, fixture.origin, async page => {
        await captureRoute(page, {
          browser: 'chromium', size: viewportSize(NARROW_VIEWPORT), route: '/login', theme: 'dark',
          origin: canonical, expectedHeading: 'HER 控制台登录', scanA11y: true,
        });
      }, { theme: 'dark' });

      await verifyLegacyRedirects(browser, fixture, canonical, authState, viewport);

      const authedPages = Object.entries(pages)
        .filter(([group]) => group !== 'auth')
        .map(([, spec]) => spec);
      await withPage(browser, viewport, fixture.origin, async page => {
        for (const spec of authedPages) {
          await captureRoute(page, {
            browser: 'chromium', size, route: spec.route, theme: 'light',
            spec, origin: canonical, expectedHeading: spec.heading, scanA11y: true,
          });
          if (spec.route === '/conversations') {
            await auditRouteA11y(page, {
              size, route: '/conversations', theme: 'light',
              spec, origin: canonical, expectedHeading: spec.heading, openDrawer: true, skipLoad: true,
            });
          }
        }
      }, { theme: 'light', storageState: authState });

      await withPage(browser, NARROW_VIEWPORT, fixture.origin, async page => {
        const darkSize = viewportSize(NARROW_VIEWPORT);
        for (const spec of authedPages) {
          if (spec.route === '/conversations') {
            await auditRouteA11y(page, {
              size: darkSize, route: spec.route, theme: 'dark',
              spec, origin: canonical, expectedHeading: spec.heading,
            });
            await captureRoute(page, {
              browser: 'chromium', size: darkSize, route: spec.route, theme: 'dark',
              origin: canonical, expectedHeading: spec.heading, openDrawer: true, scanA11y: true,
            });
          } else if (SPOT_DARK_ROUTES.includes(spec.route)) {
            await captureRoute(page, {
              browser: 'chromium', size: darkSize, route: spec.route, theme: 'dark',
              origin: canonical, expectedHeading: spec.heading, scanA11y: true,
            });
          } else {
            await auditRouteA11y(page, {
              size: darkSize, route: spec.route, theme: 'dark',
              spec, origin: canonical, expectedHeading: spec.heading,
            });
          }
        }
      }, { theme: 'dark', storageState: authState });
    }

    // Run behavior after audit so behavior.v2-reset cannot cancel fixture-paused-turn prior to audit.turns-*.
    const independentGroups = [
      ...Object.keys(walks).filter(g => g !== 'auth' && g !== 'security' && g !== 'behavior'),
      'behavior',
    ];
    for (const group of independentGroups) {
      const spec = pages[group];
      try {
        await withPage(browser, viewport, fixture.origin, async page => {
          const watcher = attachIssueWatchers(page);
          try {
            await openPage(page, canonical, spec.route, spec);
            const startupIssues = await watcher.drain();
            assert.equal(startupIssues.length, 0, `${spec.route} startup: ${startupIssues.join('; ')}`);
            await runWalk(page, group, fixture, 'chromium', size, sharedState, watcher);
          } finally {
            watcher.detach();
          }
        }, { theme, storageState: authState });
      } catch (error) {
        recordBlockedWalk(group, size, `${spec.route} walk: ${fixtureMessage(error)}`);
      }
    }
  });

  // Fixture B: isolated auth + security walks so v2-reset cannot revoke TOKENS[GROUP_KEY] prior to authorize-read.
  await withFixture(HER_TEST_CLI, async fixture => {
    const canonical = canonicalOrigin(fixture.origin);
    const sharedState = { token: CONSOLE_TOKEN, canonicalOrigin: canonical };
    try {
      await withPage(browser, viewport, fixture.origin, async page => {
        const watcher = attachIssueWatchers(page);
        try {
          await runWalk(page, 'auth', fixture, 'chromium', size, sharedState, watcher);
          await runWalk(page, 'security', fixture, 'chromium', size, sharedState, watcher);
        } finally {
          watcher.detach();
        }
      }, { theme });
    } catch (error) {
      recordBlockedWalk('auth', size, `auth/security walk: ${fixtureMessage(error)}`);
      recordBlockedWalk('security', size, `auth/security walk: ${fixtureMessage(error)}`);
    }
  });
}

async function runWebViewSchedule(page, fixture, token) {
  const watcher = attachIssueWatchers(page);
  try {
    await openPage(page, fixture.origin, '/schedule', pages.schedule, token);
    await allowHttpErrors(page, [409], () => verifySchedule(page, fixture.api), '/api/settings/schedule');
    const issues = await watcher.drain();
    assert.equal(issues.length, 0, issues.join('; '));
    report.faults.push({
      id: 'schedule-webview', label: 'Atomic schedule, midnight boundary, history and keyboard retry', status: 'pass',
    });
  } finally {
    watcher.detach();
  }
}

if (isWindows && isWebViewStatus) {
  const browser = 'WebView2';
  const faultId = 'shared-status-webview';
  const faultLabel = 'Initial loading, unavailable, stale and recovered status via WebView2 keyboard refresh and response ordering';
  try {
    await withFixture(HER_TEST_CLI, async fixture => {
      await withWebViewStatus(HER_TEST_CLI, fixture, async (control, _session, version) => {
        report.browsers[browser] = version;
        await verifySharedStatusWebView(control, fixture.origin);
        report.faults.push({
          id: faultId,
          label: faultLabel,
          status: 'pass',
        });
      });
    });
  } catch (error) {
    report.faults.push({
      id: faultId,
      label: faultLabel,
      status: 'fail',
      detail: fixtureMessage(error),
    });
  }
} else if (isWindows) {
  const browser = 'WebView2';
  let nativeSize;
  try {
    await withFixture(HER_TEST_CLI, async fixture => {
      await withWebView(HER_TEST_CLI, fixture, async (page, session, version) => {
        report.browsers[browser] = version;
        await restrictToConsole(page.context(), fixture.origin);
        await page.evaluate(() => {
          if (!window.__herCspHooked) {
            window.__herCspHooked = true;
            window.__herCspViolations = [];
            document.addEventListener('securitypolicyviolation', ev => {
              window.__herCspViolations.push(`${ev.violatedDirective}:${ev.blockedURI}`);
            });
          }
        });
        await page.addInitScript(() => {
          if (!window.__herCspHooked) {
            window.__herCspHooked = true;
            window.__herCspViolations = [];
            document.addEventListener('securitypolicyviolation', ev => {
              window.__herCspViolations.push(`${ev.violatedDirective}:${ev.blockedURI}`);
            });
          }
        });
        page.setDefaultTimeout(8000);
        page.setDefaultNavigationTimeout(8000);
        nativeSize = await page.evaluate(() => `${innerWidth}x${innerHeight}`);

        const bannerWatcher = attachIssueWatchers(page);
        try {
          await page.evaluate(() => window.herQqLogin?.('needs-login'));
          const loginBtn = page.getByRole('button', { name: '打开 QQ 登录窗口' });
          await loginBtn.waitFor({ state: 'visible', timeout: 5000 });
          await page.evaluate(() => window.herQqLogin?.('logged-in'));
          await loginBtn.waitFor({ state: 'hidden', timeout: 5000 });
          const bannerIssues = await bannerWatcher.drain();
          assert.equal(bannerIssues.length, 0, bannerIssues.join('; '));
        } catch (error) {
          const file = `screenshots/WebView2-${nativeSize}-qq-login-banner-failed.png`;
          await page.screenshot({ path: path.join(directory, file), animations: 'disabled', timeout: 5000 }).catch(() => {});
          report.screenshots.push({
            browser, size: nativeSize, route: '/#qq-login-banner', theme: 'light',
            status: 'fail', detail: fixtureMessage(error), file,
          });
        } finally {
          bannerWatcher.detach();
        }

        await runWebViewSchedule(page, fixture, session);
        for (const { route, heading } of WEBVIEW_ROUTES) {
          await captureRoute(page, {
            browser, size: nativeSize, route, theme: 'light', origin: fixture.origin, token: session, expectedHeading: heading,
          });
        }
        const paletteWatcher = attachIssueWatchers(page);
        try {
          await openPage(page, fixture.origin, '/', pages.overview, session);
          await verifySharedStatus(page, allowHttpErrors);
          report.faults.push({ id: 'shared-status-webview', label: 'Keyboard refresh, stale state and response order', status: 'pass' });
          await verifyBehaviorLinks(page, () => openPage(page, fixture.origin, '/behavior', pages.behavior, session));
          report.faults.push({ id: 'behavior-links-webview', label: 'Behavior keyboard navigation and draft retention', status: 'pass' });
          await openPage(page, fixture.origin, '/conversations', pages.conversations, session);
          await verifyRetainedList(page, fixture, () => openPage(page, fixture.origin, '/audit', pages.audit, session));
          report.faults.push({ id: 'retained-list-webview', label: 'Read retained turns with keyboard and restore the drawer draft', status: 'pass' });
          await openPage(page, fixture.origin, '/settings', pages.settings, session);
          await verifyPalette(page, fixture, allowHttpErrors);
          const issues = await paletteWatcher.drain();
          assert.equal(issues.length, 0, issues.join('; '));
          report.faults.push({ id: 'palette-webview', label: 'WebView2 settings keyboard, composition and expiry', status: 'pass' });
        } finally {
          paletteWatcher.detach();
        }
      });
    });
  } catch (error) {
    report.screenshots.push({ browser, status: 'fail', detail: fixtureMessage(error) });
  }
} else {
  let browser;
  try {
    browser = await chromium.launch();
    report.browsers.chromium = browser.version();
    for (const runSpec of LINUX_MATRIX) {
      const size = viewportSize(runSpec.viewport);
      try {
        await runLinuxViewport(browser, runSpec);
      } catch (error) {
        const detail = `Fixture: ${fixtureMessage(error)}`;
        blocked.set(`chromium/${size}`, detail);
        report.errors.push(`chromium ${size}: ${detail}`);
      }
    }
    try {
      await withFixture(HER_TEST_CLI, async fixture => {
        const canonical = canonicalOrigin(fixture.origin);
        const faultResults = await runFaultSuite({
          browser,
          viewport: PRIMARY_VIEWPORT,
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
        });
        report.faults.push(...faultResults);
      });
    } catch (error) {
      const detail = `Fault suite: ${fixtureMessage(error)}`;
      report.errors.push(detail);
      report.faults.push({
        id: 'fault-suite',
        label: 'Fault-injection & ergonomics suite',
        status: 'fail',
        detail,
      });
    }
  } catch (error) {
    const detail = `Chromium run: ${fixtureMessage(error)}`;
    blocked.set('chromium', detail);
    report.errors.push(detail);
  } finally {
    await browser?.close().catch(error => report.errors.push(`chromium cleanup: ${fixtureMessage(error)}`));
  }
}

const functionCount = Object.keys(catalogue.functions).length;
for (const [id, placement] of Object.entries(catalogue.functions)) {
  if (isWindows) {
    report.functions.push({
      id, ...placement, status: 'skipped', detail: `${functionCount}-function walk runs on Linux Chromium.`, checks: [],
    });
    continue;
  }
  const results = placement.sources.flatMap(source => LINUX_MATRIX.map(({ viewport }) => {
    const size = viewportSize(viewport);
    const result = checks.get(`chromium/${size}/${source}`)
      ?? { source, browser: 'chromium', size, status: 'fail',
        detail: blocked.get(`chromium/${size}`) ?? blocked.get('chromium') ?? `No result recorded for ${source}` };
    if (!placement.readOnlySources?.includes(source)) return result;
    return { ...result, kind: 'read-only', status: result.status === 'pass' ? 'read-only' : result.status };
  }));
  const statuses = results.map(result => result.status);
  const status = ['fail', 'pass', 'read-only'].find(s => statuses.includes(s)) ?? 'fail';
  report.functions.push({ id, ...placement, status, checks: results });
}
await writeReport(directory, report);
console.log(`Console UI report: ${directory}`);
const compactFailDetail = raw => {
  const clean = String(raw ?? 'failed').replace(/\s+/g, ' ').trim()
    .replace(/([?&]token=)[^\s&"'#]+/g, '$1[redacted]')
    .replace(/\b\d{7,}\b/g, '[num]');
  return clean.length > 240 ? `${clean.slice(0, 237)}...` : clean;
};
for (let i = 0; i < report.errors.length; i += 1) {
  console.error(`FAIL: console_ui errors error-${i + 1}: ${compactFailDetail(report.errors[i])}`);
}
for (const entry of report.screenshots) {
  if (entry.status !== 'fail') continue;
  const id = [entry.browser, entry.size, entry.route, entry.theme].filter(Boolean).join('/') || 'screenshot';
  console.error(`FAIL: console_ui screenshots ${id}: ${compactFailDetail(entry.detail)}`);
}
for (const entry of report.a11y.scans) {
  if (entry.status !== 'fail') continue;
  const id = [entry.route, entry.theme, entry.size].filter(Boolean).join('/') || 'a11y';
  console.error(`FAIL: console_ui a11y ${id}: ${compactFailDetail(entry.detail)}`);
}
for (const entry of report.faults) {
  if (entry.status !== 'fail') continue;
  const id = entry.id || entry.label || 'fault';
  console.error(`FAIL: console_ui faults ${id}: ${compactFailDetail(entry.detail)}`);
}
for (const entry of report.functions) {
  if (entry.status !== 'fail') continue;
  const failedChecks = (entry.checks ?? []).filter(c => c.status === 'fail');
  const detail = entry.detail
    || failedChecks.map(c => `${c.source}(${c.size}): ${c.detail || 'fail'}`).join('; ')
    || 'failed';
  console.error(`FAIL: console_ui functions ${entry.id}: ${compactFailDetail(detail)}`);
}
process.exitCode = Number(report.errors.length > 0 || report.screenshots.some(result => result.status === 'fail')
  || report.a11y.scans.some(result => result.status === 'fail')
  || report.faults.some(result => result.status === 'fail')
  || report.functions.some(result => result.status === 'fail'));
