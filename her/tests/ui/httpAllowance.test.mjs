import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import { httpAllowanceMatches, normalizeHttpAllowanceRule } from './httpAllowance.mjs';
import { INDEPENDENT_POLL_SCOPE } from './faults.mjs';
import { attachIssueWatchers } from './issueWatchers.mjs';
import { allowHttpErrors } from './walk.mjs';

const poll = { methods: ['GET'], exactPaths: ['/api/status', '/api/settings', '/api/releases'] };
const rules = [
  normalizeHttpAllowanceRule([503], poll),
  normalizeHttpAllowanceRule([409], { methods: ['POST'], exactPaths: ['/api/settings/schedule'] }),
];

assert.equal(httpAllowanceMatches(rules, 503, '/api/status', 'GET'), true);
assert.equal(httpAllowanceMatches(rules, 503, '/api/status/extra', 'GET'), false);
assert.equal(httpAllowanceMatches(rules, 503, '/api/status', 'POST'), false);
assert.equal(httpAllowanceMatches(rules, 503, '/api/settings', 'GET'), true);
assert.equal(httpAllowanceMatches(rules, 503, '/api/settings', 'POST'), false);
assert.equal(httpAllowanceMatches(rules, 503, '/api/releases/approve', 'POST'), false);
assert.equal(httpAllowanceMatches(rules, 409, '/api/settings/schedule', 'POST'), true);
assert.equal(httpAllowanceMatches(rules, 409, '/api/settings/schedule/extra', 'POST'), false);
assert.equal(httpAllowanceMatches(rules, 409, '/api/settings/schedule', 'GET'), false);
assert.equal(httpAllowanceMatches(rules, 500, '/api/status', 'GET'), false);

const empty = [normalizeHttpAllowanceRule([503], { methods: ['GET'], exactPaths: [] })];
assert.equal(httpAllowanceMatches(empty, 503, '/api/status', 'GET'), false);
assert.equal(httpAllowanceMatches([normalizeHttpAllowanceRule([503], '/api/releases')],
  503, '/api/releases/approve', 'POST'), true, 'explicit legacy prefix callers retain prefix semantics');

const mutablePaths = ['/api/status'];
const copied = normalizeHttpAllowanceRule([503], { methods: ['GET'], exactPaths: mutablePaths });
mutablePaths.push('/api/settings/schedule');
assert.equal(httpAllowanceMatches([copied], 503, '/api/settings/schedule', 'GET'), false);
assert.throws(() => normalizeHttpAllowanceRule([503], { pathPrefix: '/api/' }), /invalid HTTP allowance scope/);
assert.throws(() => normalizeHttpAllowanceRule([503], {}), /invalid HTTP allowance scope/);
assert.throws(() => normalizeHttpAllowanceRule([503], { exactPaths: undefined }), /invalid HTTP allowance exactPaths/);
assert.throws(() => normalizeHttpAllowanceRule([503], { methods: null }), /invalid HTTP allowance methods/);
assert.throws(() => normalizeHttpAllowanceRule([503], ''), /invalid HTTP allowance path prefix/);
assert.throws(() => normalizeHttpAllowanceRule([503], ['']), /invalid HTTP allowance exact path/);
assert.throws(() => normalizeHttpAllowanceRule([503], [123]), /invalid HTTP allowance exact path/);

const backgroundReads = [normalizeHttpAllowanceRule([503], INDEPENDENT_POLL_SCOPE)];
assert.deepEqual(INDEPENDENT_POLL_SCOPE, {
  methods: ['GET'],
  exactPaths: ['/api/qq/login', '/api/releases'],
});
for (const path of INDEPENDENT_POLL_SCOPE.exactPaths) {
  assert.equal(httpAllowanceMatches(backgroundReads, 503, path, 'GET'), true);
  assert.equal(httpAllowanceMatches(backgroundReads, 503, path, 'POST'), false);
  assert.equal(httpAllowanceMatches(backgroundReads, 503, path + '/other', 'GET'), false);
  assert.equal(httpAllowanceMatches(backgroundReads, 500, path, 'GET'), false);
  assert.equal(httpAllowanceMatches(backgroundReads, 409, path, 'GET'), false);
}
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/dependencies', 'GET'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/schedule', 'GET'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/settings', 'GET'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/settings/schedule', 'GET'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/backups/settings', 'GET'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/auth/status', 'GET'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/memory/migration', 'GET'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/socialV2/activity', 'POST'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/releases/approve', 'POST'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/backups/settings', 'POST'), false);

const page = {};
await allowHttpErrors(page, [503], async () => {
  assert.equal(page.__herAllowedHttpErrors.length, 1);
  await allowHttpErrors(page, [409], async () => {
    assert.equal(page.__herAllowedHttpErrors.length, 2);
    assert.notEqual(page.__herAllowedHttpErrors[0], page.__herAllowedHttpErrors[1]);
  }, { methods: ['POST'], exactPaths: ['/api/settings/schedule'] });
  assert.equal(page.__herAllowedHttpErrors.length, 1);
}, INDEPENDENT_POLL_SCOPE);
assert.equal(page.__herAllowedHttpErrors, null);
await assert.rejects(() => allowHttpErrors(page, [500], async () => {
  throw new Error('scenario failed');
}, '/api/status'), /scenario failed/);
assert.equal(page.__herAllowedHttpErrors, null);

const events = new EventEmitter();
events.evaluate = async () => [];
events.__herAllowedHttpErrors = [normalizeHttpAllowanceRule([503], INDEPENDENT_POLL_SCOPE)];
const watcher = attachIssueWatchers(events);
events.emit('response', {
  status: () => 503,
  url: () => 'http://her.localhost/api/releases',
  request: () => ({ method: () => 'GET' }),
});
events.emit('console', {
  type: () => 'error',
  text: () => 'Failed to load resource: the server responded with a status of 503 (Service Unavailable)',
  location: () => ({ url: 'http://her.localhost/api/releases' }),
});
assert.deepEqual(await watcher.drain(), [], 'the matching response console error is consumed');
events.emit('console', {
  type: () => 'error',
  text: () => 'Failed to load resource: the server responded with a status of 503 (Service Unavailable)',
  location: () => ({ url: 'http://her.localhost/api/releases' }),
});
assert.deepEqual(await watcher.drain(), [
  'console.error: Failed to load resource: the server responded with a status of 503 (Service Unavailable)',
], 'an allowance is consumed once');
events.emit('response', {
  status: () => 503,
  url: () => 'http://her.localhost/api/releases',
  request: () => ({ method: () => 'GET' }),
});
events.emit('console', {
  type: () => 'error',
  text: () => 'Failed to load resource: the server responded with a status of 503',
  location: () => ({ url: '' }),
});
assert.deepEqual(await watcher.drain(), [
  'console.error: Failed to load resource: the server responded with a status of 503',
], 'a console error with no URL cannot be tied to an allowed response');
events.emit('response', {
  status: () => 503,
  url: () => 'http://her.localhost/api/settings/schedule',
  request: () => ({ method: () => 'POST' }),
});
events.emit('console', {
  type: () => 'error',
  text: () => 'Failed to load resource: the server responded with a status of 503 (Service Unavailable)',
  location: () => ({ url: 'http://her.localhost/api/settings/schedule' }),
});
assert.deepEqual(await watcher.drain(), [
  'http 503: POST /api/settings/schedule',
  'console.error: Failed to load resource: the server responded with a status of 503 (Service Unavailable)',
], '503 from a target mutation endpoint still fails');
events.emit('response', {
  status: () => 503,
  url: () => 'http://her.localhost/api/settings',
  request: () => ({ method: () => 'GET' }),
});
events.emit('console', {
  type: () => 'error',
  text: () => 'Failed to load resource: the server responded with a status of 503 (Service Unavailable)',
  location: () => ({ url: 'http://her.localhost/api/settings' }),
});
assert.deepEqual(await watcher.drain(), [
  'http 503: GET /api/settings',
  'console.error: Failed to load resource: the server responded with a status of 503 (Service Unavailable)',
], '503 from settings reads still fails');
watcher.detach();

console.log('HTTP allowance matcher: passed');
