import assert from 'node:assert/strict';

const DIGEST = 'memory.digest.time', BACKUP = 'backup.time', MINUTE = 'memory.digest.checkMinute';
const INITIAL = { [DIGEST]: '03:00', [BACKUP]: '04:00', [MINUTE]: 21 };

export async function verifySchedule(page, api) {
  const settings = async () => Object.fromEntries(
    (await api('/api/settings')).settings.map(s => [s.key, s]));
  const history = async key => (await api(`/api/settings/history?setting=${key}`)).entries;
  const snapshot = async () => Object.fromEntries(await Promise.all(
    Object.keys(INITIAL).map(async key => [key, await history(key)])));
  const initial = await settings();
  for (const [key, value] of Object.entries(INITIAL)) assert.equal(initial[key].value, value);
  const field = key => page.getByLabel(initial[key].label, { exact: true });
  const hideSave = () => page.getByRole('button', { name: '保存', exact: true })
    .waitFor({ state: 'hidden' });

  async function save(status, settle) {
    const writes = [];
    const onRequest = r => {
      if (r.method() === 'POST' && new URL(r.url()).pathname.startsWith('/api/settings/')) writes.push(r);
    };
    page.on('request', onRequest);
    try {
      const responseP = page.waitForResponse(r =>
        r.request().method() === 'POST' && new URL(r.url()).pathname === '/api/settings/schedule');
      const [response] = await Promise.all([responseP, page.keyboard.press('Control+s')]);
      assert.equal(response.status(), status);
      await settle();
      assert.equal(writes.length, 1);
      const req = writes[0];
      assert.deepEqual([req.method(), new URL(req.url()).pathname], ['POST', '/api/settings/schedule']);
      return req;
    } finally {
      page.off('request', onRequest);
    }
  }

  const values = async expected => {
    const current = await settings();
    for (const [key, value] of Object.entries(expected)) assert.equal(current[key].value, value);
  };
  const checkHistory = async (base, expected) => {
    for (const [key, value] of Object.entries(expected)) {
      const entries = await history(key);
      assert.deepEqual([entries[0].setting, entries[0].new], [key, value]);
      assert.deepEqual(entries.slice(1), base[key]);
    }
    assert.deepEqual(await history(MINUTE), base[MINUTE]);
  };
  const beforeFirst = await snapshot();
  await field(DIGEST).fill('04:00');
  await field(BACKUP).fill('03:00');
  const first = await save(200, async () => {
    await page.getByText('已保存 2 项日程设置', { exact: true }).waitFor({ state: 'visible' });
    await hideSave();
  });
  assert.deepEqual(first.postDataJSON().settings, { [DIGEST]: '04:00', [BACKUP]: '03:00' });
  await values({ ...INITIAL, [DIGEST]: '04:00', [BACKUP]: '03:00' });
  await checkHistory(beforeFirst, { [DIGEST]: '04:00', [BACKUP]: '03:00' });

  const beforeReject = await snapshot();
  const swapped = await settings();
  await field(DIGEST).fill('23:45');
  await field(BACKUP).fill('00:14');
  await save(409, () =>
    page.getByText('保存被拒绝').first().waitFor({ state: 'visible' }));
  assert.deepEqual(await snapshot(), beforeReject);
  const afterReject = await settings();
  for (const key of Object.keys(INITIAL)) assert.deepEqual(afterReject[key], swapped[key]);
  assert.equal(await field(DIGEST).inputValue(), '23:45');
  assert.equal(await field(BACKUP).inputValue(), '00:14');

  await field(BACKUP).fill('00:15');
  const fixed = await save(200, hideSave);
  assert.deepEqual(fixed.postDataJSON().settings, { [DIGEST]: '23:45', [BACKUP]: '00:15' });
  await values({ ...INITIAL, [DIGEST]: '23:45', [BACKUP]: '00:15' });
  await checkHistory(beforeReject, { [DIGEST]: '23:45', [BACKUP]: '00:15' });
}

export async function verifyScheduleRace(left, right, api) {
  const rows = Object.fromEntries((await api('/api/settings')).settings.map((r) => [r.key, r]));
  assert.ok(rows[DIGEST]?.label, 'missing digest setting');
  const baseline = { [DIGEST]: rows[DIGEST].value, [BACKUP]: rows[BACKUP].value, [MINUTE]: rows[MINUTE].value };
  assert.equal(baseline[MINUTE], 21);
  const history = async () => (await api('/api/settings/history?setting=' + DIGEST)).entries;
  const initialHistory = await history();
  const bodyFor = (value) => ({ settings: { [DIGEST]: value }, expectedTiming: { ...baseline } });
  const isSchedulePost = (r) => r.request().method() === 'POST' && new URL(r.url()).pathname === '/api/settings/schedule';
  const waitSchedule = (page) => page.waitForResponse(isSchedulePost);
  const label = rows[DIGEST].label;
  const leftField = left.getByLabel(label, { exact: true });
  const rightField = right.getByLabel(label, { exact: true });
  await Promise.all([leftField.fill('02:10'), rightField.fill('05:11')]);
  const [leftResponse, rightResponse] = await Promise.all([
    waitSchedule(left), waitSchedule(right), left.keyboard.press('Control+s'), right.keyboard.press('Control+s'),
  ]);
  const race = [
    { page: left, field: leftField, value: '02:10', response: leftResponse },
    { page: right, field: rightField, value: '05:11', response: rightResponse },
  ];
  for (const item of race) assert.deepEqual(item.response.request().postDataJSON(), bodyFor(item.value));
  const [winner, loser] = race.sort((a, b) => a.response.status() - b.response.status());
  assert.equal(winner.response.status(), 200);
  assert.equal(loser.response.status(), 409);
  assert.equal((await loser.response.json()).code, 'scheduleTimingConflict');
  const values = Object.fromEntries((await api('/api/settings')).settings.map((r) => [r.key, r.value]));
  assert.deepEqual(
    { [DIGEST]: values[DIGEST], [BACKUP]: values[BACKUP], [MINUTE]: values[MINUTE] },
    { ...baseline, [DIGEST]: winner.value },
  );
  const raceHistory = await history();
  assert.deepEqual(raceHistory.slice(1), initialHistory);
  assert.equal(raceHistory[0].new, winner.value);
  const alert = loser.page.getByRole('alert').filter({ hasText: '日程时间冲突。原值' });
  await alert.waitFor({ state: 'visible' });
  const message = await alert.innerText();
  for (const value of [baseline[DIGEST], winner.value, loser.value]) assert(message.includes(value));
  assert.equal(await winner.field.inputValue(), winner.value);
  assert.equal(await loser.field.inputValue(), loser.value);
  await loser.page.keyboard.press('Control+s');
  const confirm = loser.page.getByRole('button', { name: '确认并保存', exact: true });
  await confirm.waitFor({ state: 'visible' });
  const [retryResponse] = await Promise.all([waitSchedule(loser.page), confirm.click()]);
  assert.equal(retryResponse.status(), 200);
  assert.deepEqual(retryResponse.request().postDataJSON(), {
    settings: { [DIGEST]: loser.value }, expectedTiming: { ...baseline, [DIGEST]: winner.value },
  });
  const retryHistory = await history();
  assert.deepEqual(retryHistory.slice(1), raceHistory);
  assert.equal(retryHistory[0].new, loser.value);
  await loser.page.getByRole('button', { name: '保存', exact: true }).waitFor({ state: 'hidden' });
}

export async function verifySharedEditors(page, peer, api) {
  const isReq = r => r.method() === 'POST' && new URL(r.url()).pathname === '/api/settings/schedule';
  const isRes = r => isReq(r.request());
  const load = async () => Object.fromEntries((await api('/api/settings')).settings.map(s => [s.key, s.value]));
  const triple = s => ({ [DIGEST]: s[DIGEST], [BACKUP]: s[BACKUP], [MINUTE]: s[MINUTE] });
  const post = async (target, act) => {
    const [response] = await Promise.all([target.waitForResponse(isRes), act()]);
    return [response.request().postDataJSON(), response];
  };

  const initial = await load();
  assert.ok(['02:10', '05:11'].includes(initial[DIGEST]));
  assert.match(initial[BACKUP], /^\d{2}:\d{2}$/);
  assert.equal(initial[MINUTE], 21);
  const base = triple(initial);
  const historyBefore = (await api('/api/settings/history?setting=' + DIGEST)).entries;

  const pageDigest = page.locator('[data-setting-key="memory.digest.time"] input');
  const peerDigest = peer.locator('[data-setting-key="memory.digest.time"] input');
  await pageDigest.fill('03:12');
  await peerDigest.fill('07:14');
  const drawer = page.getByRole('complementary', { name: /右侧详情/ });
  await page.locator('[data-setting-key="backup.time"]').getByRole('button', { name: /详情抽屉/ }).click();
  await drawer.locator('input').fill('06:15');

  let [body, res] = await post(page, () => page.keyboard.press('Control+s'));
  assert.deepEqual(body, { settings: { [BACKUP]: '06:15' }, expectedTiming: base });
  assert.equal(res.status(), 200);
  await page.getByText('已保存日程时间').waitFor({ state: 'visible' });
  await page.getByRole('button', { name: '关闭抽屉' }).click();
  await drawer.waitFor({ state: 'hidden' });
  assert.equal(await pageDigest.inputValue(), '03:12');

  [body, res] = await post(peer, () => peer.keyboard.press('Control+s'));
  assert.equal(res.status(), 409);
  assert.match(await res.text(), /scheduleTimingConflict/);
  assert.deepEqual(body, { settings: { [DIGEST]: '07:14' }, expectedTiming: base });
  await peer.getByText(/日程时间已在别处更改/).waitFor({ state: 'visible' });
  assert.equal(await peerDigest.inputValue(), '07:14');

  let latest = triple(await load());
  assert.deepEqual(latest, { ...base, [BACKUP]: '06:15' });
  await peer.keyboard.press('Control+s');
  const peerConfirm = peer.getByRole('button', { name: '确认并保存' });
  await peerConfirm.waitFor({ state: 'visible' });
  [body, res] = await post(peer, () => peerConfirm.click());
  assert.deepEqual(body, { settings: { [DIGEST]: '07:14' }, expectedTiming: latest });
  assert.equal(res.status(), 200);
  await peerConfirm.waitFor({ state: 'hidden' });
  await peer.getByRole('button', { name: '保存', exact: true }).waitFor({ state: 'hidden' });

  latest = triple(await load());
  assert.deepEqual(latest, { ...base, [DIGEST]: '07:14', [BACKUP]: '06:15' });
  assert.equal(await pageDigest.inputValue(), '03:12');
  await page.keyboard.press('Control+s');
  let pageConfirm = page.getByRole('button', { name: '确认并保存' });
  await pageConfirm.waitFor({ state: 'visible' });
  [body, res] = await post(page, () => pageConfirm.click());
  assert.equal(body.settings[DIGEST], '03:12');
  assert.equal(body.expectedTiming[BACKUP], '06:15');
  if (res.status() === 409) {
    assert.match(await res.text(), /scheduleTimingConflict/);
    assert.deepEqual(body.expectedTiming, { ...base, [BACKUP]: '06:15' });
    await page.getByText(/日程时间已在别处更改/).waitFor({ state: 'visible' });
    await page.getByRole('button', { name: '确认并保存' }).waitFor({ state: 'hidden' });
    assert.equal(await pageDigest.inputValue(), '03:12');
    await page.keyboard.press('Control+s');
    pageConfirm = page.getByRole('button', { name: '确认并保存' });
    await pageConfirm.waitFor({ state: 'visible' });
    [body, res] = await post(page, () => pageConfirm.click());
    assert.equal(body.settings[DIGEST], '03:12');
  }
  assert.equal(res.status(), 200);
  assert.deepEqual(body, { settings: { [DIGEST]: '03:12' }, expectedTiming: latest });
  await page.getByRole('button', { name: '保存', exact: true }).waitFor({ state: 'hidden' });

  const historyAfter = (await api('/api/settings/history?setting=' + DIGEST)).entries;
  assert.equal(historyAfter.length, historyBefore.length + 2);
  assert.deepEqual(historyAfter.slice(0, 2).map(e => e.new), ['03:12', '07:14']);
  assert.deepEqual(historyAfter.slice(2), historyBefore);
}
