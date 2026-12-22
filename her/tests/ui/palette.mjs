import assert from 'node:assert/strict';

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
  await input.evaluate(el => {
    const compose = type => el.dispatchEvent(new CompositionEvent(type, { bubbles: true, data: '工具' }));
    compose('compositionstart');
    for (const key of ['ArrowDown', 'ArrowUp', 'Enter', 'Escape', 's', 'k']) {
      el.dispatchEvent(new KeyboardEvent('keydown', {
        key, bubbles: true, cancelable: true, ctrlKey: key === 's' || key === 'k',
      }));
    }
    compose('compositionend');
  });
  assert.equal(await active(), first);
  assert.equal(page.url(), start);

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
