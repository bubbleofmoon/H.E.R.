import assert from 'node:assert/strict';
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

export async function verifyRetainedList(page) {
  const search = page.getByLabel('搜索会话名、ID、人设、路由');
  const query = GROUP_KEY.split(':')[1];
  await search.fill(query);
  await page.locator('table tbody tr').filter({ hasText: GROUP_KEY }).first().press('Enter');
  const drawer = page.getByRole('complementary', { name: '右侧详情检视抽屉' });
  const prompt = drawer.getByLabel('首轮初始提示词');
  const draft = 'unsaved inspector draft';
  const original = await prompt.inputValue();
  await prompt.fill(draft);
  await drawer.getByRole('tab', { name: '恢复与队列' }).press('Enter');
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
    assert.equal(await search.inputValue(), query);
    assert.ok(Math.abs(await trigger.evaluate(node => node.getBoundingClientRect().top) - top) < 2);
    await drawer.getByRole('tab', { name: '互动与状态' }).press('Enter');
    assert.equal(await prompt.inputValue(), draft);
    assert.deepEqual(writes, []);
  } finally {
    page.off('request', track);
  }
  await prompt.fill(original);
}
