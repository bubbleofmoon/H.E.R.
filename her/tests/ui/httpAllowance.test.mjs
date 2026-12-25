import assert from 'node:assert/strict';
import { httpAllowanceMatches, normalizeHttpAllowanceRule } from './httpAllowance.mjs';
import { INDEPENDENT_POLL_SCOPE } from './faults.mjs';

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
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/dependencies', 'GET'), true);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/schedule', 'GET'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/settings', 'GET'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/backups/settings', 'GET'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/socialV2/activity', 'POST'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/releases/approve', 'POST'), false);
assert.equal(httpAllowanceMatches(backgroundReads, 503, '/api/backups/settings', 'POST'), false);

console.log('HTTP allowance matcher: passed');
