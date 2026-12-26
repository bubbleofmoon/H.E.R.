import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import fs from 'node:fs/promises';
import { createConnection } from 'node:net';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { CONSOLE_TOKEN, GROUP_KEY, GROUP2_KEY } from './fixture.mjs';

const exec = promisify(execFile);

async function readControlPort(portFile, child) {
  return waitFor(async () => {
    assertDesktopRunning(child);
    const raw = await fs.readFile(portFile, 'utf8').catch(error => {
      if (['ENOENT', 'EBUSY', 'EPERM', 'EACCES'].includes(error.code)) return '';
      throw error;
    });
    const text = raw.trim();
    if (!/^\d{1,5}$/.test(text)) return false;
    const port = Number(text);
    return port >= 1 && port <= 65535 ? port : false;
  }, 'the debug WebView2 test control port file', 30_000);
}

function controlCall(port, token, method, params) {
  return new Promise((resolve, reject) => {
    const socket = createConnection({ host: '127.0.0.1', port });
    let data = '';
    socket.setEncoding('utf8');
    socket.setTimeout(10_000, () => socket.destroy(new Error(`WebView2 test control timeout: ${method}`)));
    socket.once('error', reject);
    socket.once('connect', () => socket.write(`${JSON.stringify({ token, method, params })}\n`));
    socket.on('data', chunk => {
      data += chunk;
      const newline = data.indexOf('\n');
      if (newline < 0) return;
      socket.end();
      try {
        const response = JSON.parse(data.slice(0, newline));
        if (!response.ok) throw new Error(response.error || `${method} failed`);
        resolve(response.result);
      } catch (error) {
        reject(error);
      }
    });
    socket.once('end', () => {
      if (!data.includes('\n')) reject(new Error(`WebView2 test control closed before a response: ${method}`));
    });
  });
}

function makeControl(port, token, child) {
  const cdp = async (method, params = {}) => {
    const response = await controlCall(port, token, method, params);
    return JSON.parse(response);
  };
  return {
    cdp,
    async evaluate(expression) {
      const response = await cdp('Runtime.evaluate', {
        expression, awaitPromise: true, returnByValue: true,
      });
      if (response.exceptionDetails) {
        throw new Error(response.exceptionDetails.exception?.description || response.exceptionDetails.text || 'WebView2 evaluation failed');
      }
      return response.result?.value;
    },
    async duringNavigation(expression) {
      assertDesktopRunning(child);
      try {
        return await this.evaluate(expression);
      } catch (error) {
        if (/execution context was destroyed|cannot find context with specified id|inspected target navigated/i.test(error.message)) {
          return false;
        }
        throw error;
      }
    },
    async pressNavigationKey(key) {
      const windowsVirtualKeyCode = { Tab: 9, End: 35, Home: 36 }[key];
      for (const type of ['rawKeyDown', 'keyUp']) {
        await cdp('Input.dispatchKeyEvent', { type, key, code: key, windowsVirtualKeyCode });
      }
    },
    async pressEnter() {
      await cdp('Input.dispatchKeyEvent', {
        type: 'rawKeyDown', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13,
      });
      await cdp('Input.dispatchKeyEvent', {
        type: 'char', key: 'Enter', code: 'Enter', text: '\r', unmodifiedText: '\r', windowsVirtualKeyCode: 13,
      });
      await cdp('Input.dispatchKeyEvent', {
        type: 'keyUp', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13,
      });
    },
  };
}

async function waitFor(check, label, timeout = 15_000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const value = await check();
    if (value) return value;
    await delay(100);
  }
  throw new Error(`WebView2 timed out waiting for ${label}`);
}

async function waitForDocument(control, origin) {
  return waitFor(() => control.duringNavigation(`(() => {
    if (window.location.origin !== ${JSON.stringify(origin)}) return false;
    const token = window.sessionStorage?.getItem('consoleToken') || window.localStorage?.getItem('consoleToken');
    return !new URLSearchParams(window.location.search).has('token')
      && Boolean(token) && typeof window.herQqLogin === 'function'
      && Boolean(document.querySelector('h1'));
  })()`), 'the signed-in console document', 30_000);
}

export async function withWebView(cli, fixture, run) {
  const { root, env } = fixture;
  const tokenFile = path.join(root, 'data', 'console-token');
  await fs.writeFile(tokenFile, CONSOLE_TOKEN);
  await exec('icacls.exe', [tokenFile, '/inheritance:r', '/grant:r', `${env.USERNAME}:(F)`,
    '*S-1-5-18:(F)', '*S-1-5-32-544:(F)'], { env, windowsHide: true, timeout: 10_000 });
  const profile = path.join(root, 'data', 'desktop-webview2');
  const desktop = path.join(path.dirname(cli), 'her.exe');
  const controlToken = randomBytes(16).toString('hex');
  const controlPortFile = path.join(profile, 'test-control-port');
  const child = spawn(desktop, ['app', '--runtime-root', root, '--hidden'], {
    cwd: root, windowsHide: true, stdio: 'ignore',
    env: {
      ...env,
      HER_TEST_BLOCK_PUBLIC_HOSTS: '1',
      HER_WEBVIEW2_TEST_CONTROL_TOKEN: controlToken,
      WEBVIEW2_USER_DATA_FOLDER: profile,
    },
  });
  const closed = new Promise(resolve => child.once('close', resolve));
  const spawned = new Promise((resolve, reject) => {
    child.once('spawn', resolve);
    child.once('error', reject);
  });
  let spawnedOk = false;
  try {
    await spawned;
    spawnedOk = true;
    const controlPort = await readControlPort(controlPortFile, child);
    const control = makeControl(controlPort, controlToken, child);
    await waitFor(async () => {
      assertDesktopRunning(child);
      try {
        await control.evaluate('document.readyState');
        return true;
      } catch {
        return false;
      }
    }, 'the debug WebView2 control channel');
    const rejectedToken = `${controlToken[0] === '0' ? '1' : '0'}${controlToken.slice(1)}`;
    try {
      await controlCall(controlPort, rejectedToken, 'Runtime.evaluate', { expression: 'true' });
      throw new Error('WebView2 test control accepted an invalid token');
    } catch (error) {
      if (!/test token is invalid/.test(String(error))) throw error;
    }
    try {
      await controlCall(controlPort, controlToken, 'Browser.getVersion', {});
      throw new Error('WebView2 test control accepted an unallowed method');
    } catch (error) {
      if (!/test method is not allowed/.test(String(error))) throw error;
    }
    await waitForDocument(control, fixture.origin);
    const session = await control.evaluate("window.sessionStorage.getItem('consoleToken') || window.localStorage.getItem('consoleToken')");
    if (!session || session === CONSOLE_TOKEN) throw new Error('HER desktop did not issue its own console session');
    const version = await control.evaluate("navigator.userAgent.match(/Edg\\/([0-9.]+)/)?.[1] || 'unknown'");
    await run(control, session, version);
  } finally {
    if (spawnedOk && child.pid && child.exitCode === null && child.signalCode === null) {
      child.kill();
      await Promise.race([closed, delay(5000)]);
    }
  }
}

function assertDesktopRunning(child) {
  if (child.exitCode !== null || child.signalCode !== null) {
    throw new Error('HER desktop exited before the WebView2 test control became ready');
  }
}

export async function verifySharedStatusWebView(control, origin) {
  await control.cdp('Page.enable', {});
  const installed = await control.cdp('Page.addScriptToEvaluateOnNewDocument', {
    source: `(() => {
      const originalFetch = window.fetch.bind(window);
      const originalSetInterval = window.setInterval.bind(window);
      Object.defineProperty(document, 'hidden', { configurable: true, get: () => false });
      Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'visible' });
      window.setInterval = (callback, delay, ...args) => delay === 15000
        ? 0 : originalSetInterval(callback, delay, ...args);
      const test = window.__herTest = {
        originalFetch, originalSetInterval, statusCalls: 0, releasedInitial: false,
        resolveInitial: null, baseline: null, handleStatus: null, writes: [], issues: [],
      };
      window.addEventListener('error', event => test.issues.push('error: ' + (event.message || 'resource')));
      window.addEventListener('unhandledrejection', event => test.issues.push('rejection: ' + String(event.reason)));
      document.addEventListener('securitypolicyviolation', event => test.issues.push('csp: ' + event.violatedDirective));
      window.fetch = (input, init) => {
        const raw = typeof input === 'string' ? input : input.url;
        const pathname = new URL(raw, location.href).pathname;
        const method = String(init?.method || (input instanceof Request ? input.method : 'GET')).toUpperCase();
        if (!['GET', 'HEAD', 'OPTIONS'].includes(method)) test.writes.push(method + ' ' + pathname);
        if (pathname === '/api/status' && !test.releasedInitial) {
          test.statusCalls += 1;
          return new Promise(resolve => {
            test.resolveInitial = () => {
              test.releasedInitial = true;
              resolve(new Response(JSON.stringify({ ok: false, error: 'controlled unavailable' }), {
                status: 503, headers: { 'content-type': 'application/json' },
              }));
            };
          });
        }
        if (pathname === '/api/status' && typeof test.handleStatus === 'function') {
          return test.handleStatus(originalFetch, input, init);
        }
        if (pathname === '/api/status' && test.releasedInitial) {
          return originalFetch(input, init).then(async res => {
            if (!res.ok || res.status === 204) return res;
            const body = await res.text();
            try {
              test.baseline = JSON.parse(body);
            } catch (error) {
              test.issues.push('baseline-json: ' + String(error));
            }
            return new Response(body, { status: res.status, statusText: res.statusText, headers: res.headers });
          });
        }
        return originalFetch(input, init);
      };
    })();`,
  });
  try {
    await control.cdp('Page.reload', {});
    await waitFor(() => control.duringNavigation(`(() => {
      const mode = document.querySelector('#overview-global-mode');
      return window.__herTest?.statusCalls === 1 && mode?.disabled
        && document.querySelector('header')?.innerText.includes('检查中');
    })()`), 'initial loading status');
    await control.evaluate('window.__herTest.resolveInitial(); true');
    await waitFor(() => control.evaluate(`(() => {
      const mode = document.querySelector('#overview-global-mode');
      return mode?.disabled && document.querySelector('header')?.innerText.includes('状态不可用');
    })()`), 'unavailable status');

    const focusRefresh = () => control.evaluate(`(() => {
      const button = [...document.querySelectorAll('button')].find(item => item.textContent?.includes('立即刷新'));
      if (!button || button.disabled) return false;
      button.focus();
      return document.activeElement === button;
    })()`);
    const pressRefresh = async () => {
      await waitFor(focusRefresh, 'an enabled refresh control for keyboard input');
      await control.pressEnter();
    };
    await pressRefresh();
    await waitFor(() => control.evaluate(`(() => {
      const mode = document.querySelector('#overview-global-mode');
      const header = document.querySelector('header')?.innerText || '';
      return Boolean(window.__herTest.releasedInitial && window.__herTest.baseline)
        && mode?.value === 'mimic' && !mode.disabled
        && header.includes('mimic') && header.includes('运行中');
    })()`), 'recovered status after the unavailable state');

    await control.evaluate(`(() => {
      const response = (payload, status = 200) => Promise.resolve(new Response(JSON.stringify(payload), {
        status, headers: { 'content-type': 'application/json' },
      }));
      const base = window.__herTest.baseline;
      const state = window.__herTest.statusState = { calls: 0, releaseOlder: null, olderConsumed: null };
      window.__herTest.handleStatus = () => {
        state.calls += 1;
        if (state.calls === 1) return response({ ok: false, error: 'controlled stale' }, 503);
        if (state.calls === 2) {
          return response({ ...base, mode: 'chatonly', roleMode: 'active', socialV2Paused: false });
        }
        if (state.calls === 3) return new Promise(resolve => {
          state.olderConsumed = new Promise(done => {
            state.releaseOlder = () => {
              const res = new Response(
                JSON.stringify({ ...base, mode: 'mimic', roleMode: 'active', socialV2Paused: false }),
                { status: 200, headers: { 'content-type': 'application/json' } },
              );
              const readText = res.text.bind(res);
              res.text = () => readText().finally(done);
              resolve(res);
            };
          });
        });
        return response({ ...base, mode: 'closed-agent', roleMode: 'silent', socialV2Paused: true });
      };
      return true;
    })()`);

    await pressRefresh();
    await waitFor(() => control.evaluate(`(() => {
      const mode = document.querySelector('#overview-global-mode');
      const header = document.querySelector('header')?.innerText || '';
      return window.__herTest.statusState.calls === 1 && mode?.value === 'mimic' && mode.disabled
        && header.includes('状态已过期') && header.includes('mimic');
    })()`), 'stale status after a failed refresh');
    await pressRefresh();
    await waitFor(() => control.evaluate(`(() => {
      const mode = document.querySelector('#overview-global-mode');
      const header = document.querySelector('header')?.innerText || '';
      return window.__herTest.statusState.calls === 2 && mode?.value === 'chatonly' && !mode.disabled
        && header.includes('chatonly') && header.includes('运行中');
    })()`), 'status recovery to chatonly');

    await pressRefresh();
    await waitFor(() => control.evaluate('window.__herTest.statusState.calls === 3'), 'older status request');
    await control.evaluate(`(() => {
      if (document.hidden !== false) throw new Error('expected document.hidden to be false for visibilitychange trigger');
      document.dispatchEvent(new Event('visibilitychange'));
      return true;
    })()`);
    await waitFor(() => control.evaluate(`(() => {
      const mode = document.querySelector('#overview-global-mode');
      const header = document.querySelector('header')?.innerText || '';
      return window.__herTest.statusState.calls === 4 && mode?.value === 'closed-agent' && !mode.disabled
        && header.includes('closed-agent') && header.includes('已暂停');
    })()`), 'newer status response');
    await control.evaluate(`(async () => {
      const state = window.__herTest.statusState;
      if (!state?.releaseOlder || !state?.olderConsumed) {
        throw new Error('older status response hook is missing');
      }
      state.releaseOlder();
      await state.olderConsumed;
      await new Promise(resolve => setTimeout(resolve, 0));
      return true;
    })()`);
    const final = await control.evaluate(`(() => {
      const mode = document.querySelector('#overview-global-mode');
      const header = document.querySelector('header')?.innerText || '';
      return {
        origin: window.location.origin,
        mode: mode?.value,
        disabled: mode?.disabled,
        headerHasMode: header.includes('closed-agent'),
        headerHasPaused: header.includes('已暂停'),
        calls: window.__herTest.statusState.calls,
        writes: window.__herTest.writes,
        issues: window.__herTest.issues,
      };
    })()`);
    if (final.origin !== origin || final.mode !== 'closed-agent' || final.disabled
      || !final.headerHasMode || !final.headerHasPaused || final.calls !== 4) {
      throw new Error(`WebView2 status recovery did not settle: ${JSON.stringify(final)}`);
    }
    if (final.writes.length) throw new Error(`WebView2 status recovery issued unexpected writes: ${final.writes.join(', ')}`);
    if (final.issues.length) throw new Error(`WebView2 page issues: ${final.issues.join('; ')}`);
    return final;
  } finally {
    await control.evaluate(`(() => {
      if (window.__herTest) {
        window.fetch = window.__herTest.originalFetch;
        window.setInterval = window.__herTest.originalSetInterval;
      }
      delete document.hidden;
      delete document.visibilityState;
      return true;
    })()`).catch(() => {});
    await control.cdp('Page.removeScriptToEvaluateOnNewDocument', { identifier: installed.identifier }).catch(() => {});
  }
}

export async function verifyVisualInputWebView(control, { api, origin }) {
  const setting = 'conversation.automaticVisualInput';
  const read = async stored => {
    const view = await api('/api/settings/conversations');
    assert.equal(view.storeError ?? null, null);
    const check = (conversation, expected) => {
      const row = view.conversations.find(item => item.conversation === conversation);
      assert.equal(row?.admitted, true, conversation);
      assert.deepEqual(row.settings[setting], { stored: expected, storedNone: false, value: expected ?? true });
      const revision = view.editRevisions[conversation][setting];
      assert.match(revision, /.+/);
      return revision;
    };
    return { revision: check(GROUP_KEY, stored), other: check(GROUP2_KEY, null) };
  };

  await control.evaluate("location.assign('/conversations')");
  await waitFor(() => control.duringNavigation(`
    location.origin === ${JSON.stringify(origin)} && location.pathname === '/conversations'
      && Boolean(document.querySelector('table tbody tr[tabindex]'))
  `), 'the conversation list');
  // Observe the real requests without replacing any responses.
  await control.evaluate(`(() => {
    const originalFetch = window.fetch.bind(window);
    window.visualWrites = [];
    window.fetch = (input, init) => {
      const path = new URL(input instanceof Request ? input.url : input, location.href).pathname;
      if (init?.method === 'POST' && path.startsWith('/api/settings/conversation/')) {
        window.visualWrites.push({ path, body: JSON.parse(init.body) });
      }
      return originalFetch(input, init);
    };
  })()`);

  const inspect = expression => control.evaluate(`(() => {
    const drawer = document.querySelector('aside[aria-label="右侧详情检视抽屉"]');
    const find = (selector, text) => [...drawer.querySelectorAll(selector)].find(el => el.innerText.trim() === text);
    const visual = drawer && find('label', '自动附带图片和视频')?.control;
    const hint = visual && document.getElementById(visual.getAttribute('aria-describedby'));
    return (${expression});
  })()`);
  const focus = (expression, label) => waitFor(() => inspect(`(() => {
    const target = ${expression};
    if (!target || target.disabled) return false;
    target.focus();
    return document.activeElement === target;
  })()`), label);
  const saved = stored => waitFor(() => inspect(`
    visual && !visual.disabled && visual.value === ${JSON.stringify(String(stored ?? ''))}
      && !drawer.innerText.includes('有未保存的更改')
      && hint?.checkVisibility({ visibilityProperty: true, opacityProperty: true })
      && hint.innerText.includes('${stored === null ? '已保存为开启（默认）' : '已保存为关闭（本会话指定）'}')
      && hint.innerText
  `), `saved visual input (${stored ?? 'default'})`);
  const open = async stored => {
    await focus(`[...document.querySelectorAll('table tbody tr')].find(row =>
      row.innerText.includes(${JSON.stringify(GROUP_KEY)}))`, 'fixture conversation');
    await control.pressEnter();
    await focus(`drawer && find('[role="tab"]', '单会话设置')`, 'conversation settings tab');
    await control.pressEnter();
    const hint = await saved(stored);
    assert.match(hint, /完整原文件.*原声.*位置.*元数据.*模型只理解画面/);
    if (stored === null) assert.match(hint, /首选路由不支持/);
  };
  const writes = [];
  const save = async (before, stored) => {
    const reset = stored === null;
    await focus("find('label', '单会话临时模式')?.control", 'temporary mode before automatic visual input');
    await control.pressNavigationKey('Tab');
    assert(await inspect('document.activeElement === visual'), 'Tab reaches automatic visual input');
    await control.pressNavigationKey(reset ? 'Home' : 'End');
    assert.equal(await inspect('visual.value'), String(stored ?? ''));
    await focus("find('footer button', '保存')", 'enabled save button');
    await control.pressEnter();
    await saved(stored);
    writes.push({
      path: `/api/settings/conversation/${reset ? 'reset' : 'set'}`,
      body: { conversation: GROUP_KEY, setting, expectedRevision: before.revision, ...(reset ? {} : { value: stored }) },
    });
    assert.deepEqual(await control.evaluate('window.visualWrites'), writes);
    const after = await read(stored);
    assert.notEqual(after.revision, before.revision);
    assert.equal(after.other, before.other, 'second conversation revision unchanged');
    return after;
  };

  const initial = await read(null);
  await open(null);
  const off = await save(initial, false);
  await focus(`drawer.querySelector('[aria-label="关闭抽屉"]')`, 'close drawer');
  await control.pressEnter();
  await waitFor(() => inspect('!drawer'), 'drawer closed');
  await open(false);
  assert.deepEqual(await read(false), off);
  await save(off, null);
}
