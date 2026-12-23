import assert from 'node:assert/strict';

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
