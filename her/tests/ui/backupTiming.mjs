import assert from 'node:assert/strict';

const DIGEST = 'memory.digest.time';
const BACKUP = 'backup.time';
const MINUTE = 'memory.digest.checkMinute';

const post = (target, path) => target.waitForResponse((res) =>
  res.request().method() === 'POST' && new URL(res.url()).pathname === path);
const savedSchedule = peer => peer.getByRole('button', { name: '保存', exact: true }).waitFor({ state: 'hidden' });

export async function verifyBackupRace(page, peer, api) {
  const rows = Object.fromEntries((await api('/api/settings')).settings.map((row) => [row.key, row]));
  const timing = (digest, backup) => ({ [DIGEST]: digest, [BACKUP]: backup, [MINUTE]: 21 });
  const tpl = timing(rows[DIGEST].value, rows[BACKUP].value);
  assert.equal(rows[MINUTE].value, 21);
  const policy = (await api('/api/backups/settings')).settings;
  const keepDays = Number(policy.keepDays) + 1;
  const history = (await api('/api/settings/history?setting=backup.time')).entries;
  const backupPost = () => post(page, '/api/backups/settings');
  const saveButton = page.getByRole('button', { name: '保存备份设置', exact: true });

  await page.getByText('备份与还原', { exact: true }).click();
  await page.getByLabel(/每日时间/).fill('08:13');
  await page.getByLabel('保留天数').fill(String(keepDays));
  await peer.getByLabel(rows[DIGEST].label, { exact: true }).fill('09:12');
  const [peerSaved] = await Promise.all([post(peer, '/api/settings/schedule'), peer.keyboard.press('Control+s')]);
  assert.equal(peerSaved.status(), 200);
  const firstBody = peerSaved.request().postDataJSON();
  assert.deepEqual(firstBody, { settings: { [DIGEST]: '09:12' }, expectedTiming: tpl });
  await savedSchedule(peer);

  const [conflict] = await Promise.all([backupPost(), saveButton.click()]);
  assert.equal(conflict.status(), 409);
  assert.equal((await conflict.json()).code, 'scheduleTimingConflict');
  assert.deepEqual(conflict.request().postDataJSON(), { time: '08:13', keepDays, expectedTiming: tpl });
  await page.getByText(/日程时间已在别处更改/).first().waitFor({ state: 'visible' });
  assert.deepEqual((await api('/api/backups/settings')).settings, policy);
  assert.deepEqual((await api('/api/settings/history?setting=backup.time')).entries, history);

  await saveButton.click();
  const confirm = page.getByRole('button', { name: '确认并保存', exact: true });
  await confirm.waitFor({ state: 'visible' });
  const [saved] = await Promise.all([backupPost(), confirm.click()]);
  assert.equal(saved.status(), 200);
  assert.deepEqual(saved.request().postDataJSON(), { time: '08:13', keepDays, expectedTiming: timing('09:12', tpl[BACKUP]) });
  await confirm.waitFor({ state: 'hidden' });
  await page.getByText('已保存备份策略设置', { exact: true }).waitFor({ state: 'visible' });

  await peer.reload();
  const digestInput = peer.getByLabel(rows[DIGEST].label, { exact: true });
  assert.equal(await digestInput.inputValue(), '09:12');
  await digestInput.fill('10:14');

  await page.getByLabel(/每日时间/).fill('11:20');
  const [advanced] = await Promise.all([backupPost(), saveButton.click()]);
  assert.equal(advanced.status(), 200);
  assert.deepEqual(advanced.request().postDataJSON(), { time: '11:20', expectedTiming: timing('09:12', '08:13') });
  await page.waitForFunction(() => {
    const button = [...document.querySelectorAll('button')]
      .find(candidate => candidate.textContent?.trim() === '保存备份设置');
    return button instanceof HTMLButtonElement && button.disabled;
  });

  const [stale] = await Promise.all([post(peer, '/api/settings/schedule'), peer.keyboard.press('Control+s')]);
  assert.equal(stale.status(), 409);
  assert.deepEqual(stale.request().postDataJSON(), { settings: { [DIGEST]: '10:14' }, expectedTiming: timing('09:12', '08:13') });
  assert.equal((await stale.json()).code, 'scheduleTimingConflict');
  await peer.getByRole('alert').filter({ hasText: '日程时间冲突。原值' }).waitFor({ state: 'visible' });

  await digestInput.focus();
  await peer.keyboard.press('Control+s');
  const peerConfirm = peer.getByRole('button', { name: '确认并保存', exact: true });
  await peerConfirm.waitFor({ state: 'visible' });
  const [peerFinal] = await Promise.all([post(peer, '/api/settings/schedule'), peerConfirm.click()]);
  assert.equal(peerFinal.status(), 200);
  assert.deepEqual(peerFinal.request().postDataJSON(), { settings: { [DIGEST]: '10:14' }, expectedTiming: timing('09:12', '11:20') });
  await peerConfirm.waitFor({ state: 'hidden' });
  await savedSchedule(peer);

  const finalRows = Object.fromEntries((await api('/api/settings')).settings.map((row) => [row.key, row]));
  assert.equal(finalRows[DIGEST].value, '10:14');
  assert.equal(finalRows[BACKUP].value, '11:20');
  assert.deepEqual((await api('/api/backups/settings')).settings, { ...policy, time: '11:20', keepDays });
  const finalHistory = (await api('/api/settings/history?setting=backup.time')).entries;
  assert.equal(finalHistory.length, history.length + 2);
  assert.equal(finalHistory[0].new, '11:20');
  assert.equal(finalHistory[1].new, '08:13');
  assert.deepEqual(finalHistory.slice(2), history);
}
