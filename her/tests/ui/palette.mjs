import assert from 'node:assert/strict';

async function compose(input, keys, check) {
  const composition = type => input.evaluate((el, event) =>
    el.dispatchEvent(new CompositionEvent(event, { bubbles: true, data: '工具' })), type);
  await composition('compositionstart');
  for (const key of keys) {
    const allowed = await input.evaluate((el, key) => el.dispatchEvent(new KeyboardEvent('keydown', {
      key, bubbles: true, cancelable: true, ctrlKey: key === 's' || key === 'k',
    })), key);
    assert.equal(allowed, true, `candidate key intercepted by app: ${key}`);
    await check();
  }
  await composition('compositionend');
}

async function verifyDestinations(page) {
  const mutations = [];
  const track = request => {
    const path = new URL(request.url()).pathname;
    if (path.startsWith('/api/settings') && /^(POST|PUT|DELETE)$/.test(request.method())) {
      mutations.push(`${request.method()} ${path}`);
    }
  };
  page.on('request', track);
  const keyA = 'socialV2.tools.sendVoice';
  const keyB = 'socialV2.voice.enabled';
  const readOnlyKey = 'console.administratorPassword';
  const search = page.getByPlaceholder('搜索设置键名、标签、说明或分组…');
  const palette = page.getByRole('combobox', { name: '全局命令搜索' });
  const drawer = page.getByRole('complementary', { name: '右侧详情检视抽屉' });
  const row = key => page.locator(`main [data-setting-key="${key}"]`);
  const switchFor = key => row(key).getByRole('switch');
  const drawerKey = key => drawer.getByText(key, { exact: true }).first();
  const discard = page.getByRole('dialog')
    .filter({ has: page.getByRole('button', { name: '放弃并定位' }) });
  const drawerSwitchFocused = () => page.waitForFunction(() => {
    const active = document.activeElement;
    return active?.getAttribute('role') === 'switch' && !!active.closest('aside, [role="complementary"]');
  });
  const jump = async key => {
    await page.keyboard.press('Control+k');
    await palette.fill(key);
    await page.waitForFunction(key => {
      const input = document.activeElement;
      const option = document.getElementById(input?.getAttribute('aria-activedescendant') ?? '');
      return option?.dataset.settingKey === key;
    }, key);
    await palette.press('Enter');
    await palette.waitFor({ state: 'hidden' });
  };
  try {
    await page.locator('main [data-setting-key]').first().waitFor({ state: 'visible' });
    const switchB = switchFor(keyB);
    assert.deepEqual([await switchFor(keyA).count(), await switchB.count()], [1, 1], 'both switches required');
    const initialB = await switchB.isChecked();
    await switchB.click();
    assert.equal(await switchB.isChecked(), !initialB, 'switch must toggle');
    await search.fill(keyB);
    await row(keyA).waitFor({ state: 'hidden' });
    await jump(keyA);
    await drawerKey(keyA).waitFor({ state: 'visible' });
    assert.equal(await switchB.isChecked(), !initialB, 'registry draft must survive jump');
    const drawerSwitch = drawer.getByRole('switch');
    await drawerSwitchFocused();
    await jump(keyA);
    assert.equal(await discard.count(), 0, 'same-key jump must not prompt');
    await drawerSwitchFocused();
    const dirtyState = !(await drawerSwitch.isChecked());
    await drawerSwitch.click();
    await search.focus();
    await compose(search, ['Escape', 's', 'k'], async () => {
      assert.equal(await discard.count(), 0);
      assert.equal(await palette.count(), 0);
      assert.equal(await drawerSwitch.isChecked(), dirtyState);
      assert.deepEqual(mutations, []);
    });
    assert.equal(await drawerSwitch.isChecked(), dirtyState, 'drawer switch must become dirty');
    await jump(keyB);
    await discard.first().waitFor({ state: 'visible' });
    assert.equal(await discard.count(), 1, 'exactly one discard dialog expected');
    assert.match(await discard.innerText(), /抽屉草稿/);
    await page.keyboard.press('Escape');
    await discard.first().waitFor({ state: 'hidden' });
    assert.ok(await drawerKey(keyA).isVisible(), 'Esc must keep original drawer');
    assert.equal(await drawerSwitch.isChecked(), dirtyState, 'Esc must leave draft untouched');
    await jump(keyB);
    await discard.first().waitFor({ state: 'visible' });
    await discard.getByRole('button', { name: '放弃并定位' }).click();
    await discard.first().waitFor({ state: 'hidden' });
    await drawerKey(keyB).waitFor({ state: 'visible' });
    await drawerSwitchFocused();
    await jump(readOnlyKey);
    await drawerKey(readOnlyKey).waitFor({ state: 'visible' });
    await page.waitForFunction(() => document.activeElement?.matches('aside[aria-label="右侧详情检视抽屉"]'));
    await drawer.getByRole('button', { name: '关闭抽屉' }).click();
    assert.equal(await switchB.isChecked(), !initialB, 'registry draft must survive drawer discard');
    await switchB.click();
    assert.equal(await switchB.isChecked(), initialB);
    assert.deepEqual(mutations, [], 'location must not mutate settings');
  } finally {
    page.off('request', track);
  }
}

// Run in the built Chromium console and the hosted WebView2 fixture.
export async function verifyPalette(page, fixture, allowHttpErrors) {
  const { settings } = await fixture.api('/api/settings');
  const keys = settings.filter(item => item.group === 'tools').map(item => item.key);
  assert(keys.length > 18, 'Fixture needs a result beyond the previous cutoff');
  const input = page.getByRole('combobox', { name: '全局命令搜索' });
  const options = page.getByRole('listbox', { name: '搜索结果' });
  await page.locator('main [data-setting-key]').first().waitFor({ state: 'visible' });
  const start = page.url();
  await page.keyboard.press('Control+k');
  await input.fill('工具开关');
  const entries = await options.getByRole('option').evaluateAll(nodes =>
    nodes.map(node => ({ id: node.id, key: node.dataset.settingKey })));
  assert.deepEqual(entries.map(item => item.key).filter(Boolean), keys);
  const active = () => input.getAttribute('aria-activedescendant');
  const first = await active();
  assert.equal(first, entries[0].id);
  await compose(input, ['ArrowDown', 'ArrowUp', 'Enter', 'Escape', 's', 'k'], async () => {
    assert.equal(await input.isVisible(), true);
    assert.equal(await active(), first);
    assert.equal(page.url(), start);
  });

  const last = entries.findLastIndex(item => item.key);
  for (let i = 1; i <= last; i++) {
    await input.press('ArrowDown');
    assert.equal(await active(), entries[i].id);
  }
  const target = entries[last];
  await page.waitForFunction(id => {
    const row = document.getElementById(id);
    const list = row?.closest('[role="listbox"]');
    if (!list || list.scrollTop === 0) return false;
    const bounds = list.getBoundingClientRect();
    const box = row.getBoundingClientRect();
    return box.top >= bounds.top - 1 && box.bottom <= bounds.bottom + 1;
  }, target.id);
  await input.press('Enter');
  await input.waitFor({ state: 'hidden' });
  const drawer = page.getByRole('complementary', { name: '右侧详情检视抽屉' });
  await drawer.getByText(target.key, { exact: true }).first().waitFor({ state: 'visible' });
  await drawer.getByRole('button', { name: '关闭抽屉' }).click();
  await verifyDestinations(page);

  await page.keyboard.press('Control+k');
  await input.fill(target.key);
  const expired = route => route.fulfill({ status: 401, json: { ok: false, error: 'unauthorized' } });
  await page.route('**/api/settings', expired);
  try {
    await allowHttpErrors(page, [401], async () => {
      await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')));
      await page.waitForURL(url => url.pathname === '/login');
      await input.waitFor({ state: 'hidden' });
      await page.keyboard.press('Control+k');
      assert.equal(await input.count(), 0);
    }, '/api/settings');
  } finally {
    await page.unroute('**/api/settings', expired);
  }
}
