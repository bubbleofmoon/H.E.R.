import assert from 'node:assert/strict';

const DIGEST = 'memory.digest.time';
const BACKUP = 'backup.time';
const MINUTE = 'memory.digest.checkMinute';
const timing = (digest, backup, minute) => ({ [DIGEST]: digest, [BACKUP]: backup, [MINUTE]: minute });

export async function verifyTimingRestore(page, api, showSettings) {
  const post = async (path, action) => {
    const [response] = await Promise.all([
      page.waitForResponse((r) => r.request().method() === 'POST' && new URL(r.url()).pathname === path),
      action(),
    ]);
    return response;
  };
  const button = (name) => page.getByRole('button', { name, exact: true });
  const confirmUndo = button('确认撤销');
  const row = page.locator(`[data-setting-key="${DIGEST}"]`);
  const history = async () => (await api(`/api/settings/history?setting=${DIGEST}`)).entries;
  const showHistory = () => page.getByText('变更历史', { exact: true }).click();

  await api('/api/settings/schedule', { settings: { [DIGEST]: '06:10', [BACKUP]: '04:00', [MINUTE]: 21 } });
  await showSettings();
  await row.getByRole('button', { name: '恢复默认', exact: true }).click();
  const reset = await post('/api/settings/reset', () => button('确认恢复').click());
  assert.equal(reset.status(), 200);
  const resetBody = await reset.json();
  assert.equal(resetBody.setting, DIGEST);
  assert.deepEqual(reset.request().postDataJSON(), {
    setting: DIGEST, expectedTiming: timing('06:10', '04:00', 21),
  });
  assert.equal(resetBody.value, '03:00');
  const rows = Object.fromEntries((await api('/api/settings')).settings.map(row => [row.key, row.value]));
  assert.deepEqual([rows[DIGEST], rows[BACKUP], rows[MINUTE]], ['03:00', '04:00', 21]);
  await page.getByText(/已恢复默认/).first().waitFor();

  await showHistory();
  const entries = await history();
  const id = entries[0].entry;
  const undo = page.locator(`[data-history-entry="${id}"]`).getByRole('button', { name: '撤销', exact: true });
  const confirm = async () => {
    await confirmUndo.waitFor({ state: 'hidden' });
    await undo.click();
    return post('/api/settings/undo', () => confirmUndo.click());
  };

  await undo.click();
  await confirmUndo.waitFor();
  await api('/api/settings/set', { setting: BACKUP, value: '06:20' });
  const stale = await post('/api/settings/undo', () => confirmUndo.click());
  assert.equal(stale.status(), 409);
  assert.equal((await stale.json()).code, 'scheduleTimingConflict');
  assert.deepEqual(stale.request().postDataJSON(), {
    entry: id, confirm: false, expectedTiming: timing('03:00', '04:00', 21),
  });
  await page.getByText(/日程时间已在别处更改/).first().waitFor();
  assert.deepEqual(await history(), entries);

  const collision = await confirm();
  assert.equal(collision.status(), 409);
  assert.notEqual((await collision.json()).code, 'scheduleTimingConflict');
  assert.deepEqual(collision.request().postDataJSON().expectedTiming, timing('03:00', '06:20', 21));
  await confirmUndo.waitFor({ state: 'hidden' });
  assert.deepEqual(await history(), entries);

  await api('/api/settings/set', { setting: BACKUP, value: '04:00' });
  await showSettings();
  await showHistory();
  const restored = await confirm();
  assert.equal(restored.status(), 200);
  const restoredBody = await restored.json();
  assert.equal(restoredBody.stored, '06:10');
  assert.equal(restoredBody.setting, DIGEST);
  assert.equal(restoredBody.entry, id);
  const after = await history();
  assert.equal(after.length, entries.length + 1);
  assert.equal(after[0].source, 'undo');
  assert.deepEqual(after.slice(1), entries);
  await page.locator(`[data-history-entry="${after[0].entry}"]`).waitFor();
  assert.equal(await undo.isDisabled(), true);
}

export async function verifyTimingRestart({ api, restart }) {
  const snapshot = async () => {
    const { settings } = await api('/api/settings');
    const policy = (await api('/api/backups/settings')).settings;
    const times = [];
    for (const key of [DIGEST, BACKUP, MINUTE]) {
      const row = settings.find(setting => setting.key === key);
      assert.ok(row?.editRevision, `missing revision for ${key}`);
      const { entries } = await api('/api/settings/history?setting=' + key);
      times.push({ key, revision: row.editRevision, stored: row.stored, value: row.value, entries });
    }
    assert.equal(policy.time, times[1].value);
    return { policy, times };
  };
  const before = await snapshot();
  assert.equal(before.times[0].entries[0].source, 'undo');
  assert.equal(before.times[0].value, '06:10');
  await restart();
  assert.deepEqual(await snapshot(), before);
}
