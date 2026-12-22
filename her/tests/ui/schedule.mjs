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
  const first = await save(200, hideSave);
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
