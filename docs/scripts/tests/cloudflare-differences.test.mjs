import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { capabilityRows, differenceRows, loadReport, pagePath, renderPage } from '../generate-cloudflare-differences.mjs';

test('the Cloudflare page tables match the local Workers report', () => {
  const page = readFileSync(pagePath, 'utf8');
  assert.equal(renderPage(page, loadReport()), page, 'run node scripts/generate-cloudflare-differences.mjs');
});

test('every KV and Queues difference in the report has a row', () => {
  const ids = differenceRows(loadReport()).map((r) => r.id);
  for (const id of ['K1', 'K2', 'K3', 'K4', 'K5', 'K-Q1', 'K-Q2', 'K-Q3']) assert.ok(ids.includes(id), id);
});

test('the Worker capability refusals are listed by capability name', () => {
  const caps = capabilityRows(loadReport()).map((r) => r.cap);
  assert.deepEqual(caps, ['conditionalWrites', 'multipart', 'presignedUrls', 'queueConsumer']);
});

test('a difference or refusal without a documented row fails the generator', () => {
  const report = structuredClone(loadReport());
  report.kCodes.push({ id: 'K9', text: 'new' });
  assert.throws(() => differenceRows(report), /K9/);
  const other = structuredClone(loadReport());
  other.cases.push({ id: 'X-1', group: 'bucket/v1', marker: 'refused(streaming)', outcome: 'pass' });
  assert.throws(() => capabilityRows(other), /streaming/);
});
