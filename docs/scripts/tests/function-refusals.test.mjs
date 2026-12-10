import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { loadProfiles, pagePath, refusalRows, renderPage, FUNCTION_TARGETS } from '../generate-function-refusals.mjs';

test('the Functions page tables match the function target profiles', () => {
  const page = readFileSync(pagePath, 'utf8');
  assert.equal(renderPage(page, loadProfiles()), page, 'run node scripts/generate-function-refusals.mjs');
});

test('every function profile refuses the long-lived transports and instance-local providers', () => {
  const rows = refusalRows(loadProfiles());
  for (const key of ['transports:sse', 'transports:ndjson', 'transports:websocket', 'providers:localUpload', 'providers:memoryCache', 'facilities:filesystem']) {
    const row = rows.find((r) => r.key === key);
    assert.ok(row, key);
    assert.deepEqual(row.ids, [...FUNCTION_TARGETS].sort(), key);
  }
});

test('a profile difference without a documented row fails the generator', () => {
  const profiles = structuredClone(loadProfiles());
  profiles['function-gcp-amd64'].providers = profiles['function-gcp-amd64'].providers.filter((p) => p !== 'httpClient');
  assert.throws(() => refusalRows(profiles), /providers:httpClient/);
});
