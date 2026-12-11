#!/usr/bin/env node
// Generates the differences and capability tables on the Cloudflare page
// from the local Workers conformance report.
//
// The report is kept, trimmed, in lib/local-workers-report.json: its K-codes
// (each documented difference between Cloudflare and the other providers)
// and its cases with their markers and outcomes. A marker `x(<K-code>)` is a
// check whose result differs on Cloudflare as documented; `refused(<cap>)` is
// a check the Worker target refuses at assessment, naming the capability.
// Each K-code and capability needs a row in DIFFERENCES or CAPABILITIES
// below; one without a row fails the generator, so a new difference in the
// report cannot leave the page behind.
//
//   node scripts/generate-cloudflare-differences.mjs            rewrite the tables
//   node scripts/generate-cloudflare-differences.mjs --check    fail if they differ
//   node scripts/generate-cloudflare-differences.mjs --from report.json
//       refresh the snapshot from a conformance report, then rewrite the tables
import { readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const docsRoot = join(dirname(fileURLToPath(import.meta.url)), '..');
export const snapshotPath = join(docsRoot, 'lib', 'local-workers-report.json');
export const pagePath = join(docsRoot, 'content', 'docs', 'infrastructure', 'cloudflare.mdx');

const GROUPS = {
  'bucket/v1': 'R2 (`bucket`)',
  'queue/v1': 'Queues (`queue`)',
  'collection/v1': 'Workers KV (`collection`)',
};

// What each K-code means to a backend author. `local` says whether the local
// stand-in shows the difference; the checks column comes from the report.
export const DIFFERENCES = {
  K1: { group: 'collection/v1', what: 'A read in another location can return a value up to about 60 seconds old.', local: 'Not shown: one location only.' },
  K2: { group: 'collection/v1', what: '`query` lists up to 100 keys by prefix, then reads each key, so a page is not a consistent snapshot. The link step warns with `AIN373`.', local: 'Same behaviour.' },
  K3: { group: 'collection/v1', what: 'Workers KV keeps an item for at least 60 seconds. An `expiresAt` nearer than that is stored for 60 seconds, and Axiom hides the item on read once its own `expiresAt` has passed.', local: 'Same result on read.' },
  K4: { group: 'collection/v1', what: 'About one write per second to the same key; faster writes to one key can be throttled.', local: 'Not enforced.' },
  K5: { group: 'collection/v1', what: '`query` lists keys in ascending order only. A descending query is refused with `invalidInput`.', local: 'Same behaviour.' },
  'K-Q1': { group: 'queue/v1', what: '`sendBatch` reports no outcome per entry. If the call fails, the whole batch is indeterminate.', local: 'Same behaviour.' },
  'K-Q2': { group: 'queue/v1', what: 'A message holds at most 128 KB, where the other providers allow 256 KiB. A larger message is `tooLarge`.', local: 'Same behaviour.' },
  'K-Q3': { group: 'queue/v1', what: 'Messages carry no attributes of their own. Axiom sends the body and attributes in one envelope, and no trace context travels with the message.', local: 'Same behaviour.' },
};

// What each Worker capability refusal means, and what to use instead.
export const CAPABILITIES = {
  multipart: { what: 'Streamed multipart upload (`store`) on an R2 binding', instead: 'Use `put` for objects within the request limit, or run the backend on a native or container target.' },
  presignedUrls: { what: '`signedReadUrl` and `signedWriteUrl` on an R2 binding', instead: 'Serve the object through an action, or run the backend on a native or container target.' },
  conditionalWrites: { what: '`ifVersion` or `ifAbsent` on a KV `put` or `delete`, or on an R2 `delete`', instead: 'Remove the condition, or keep the data in a store that supports it.' },
  queueConsumer: { what: 'Consuming a queue (`deliver`, consumers, jobs and schedules)', instead: 'Send from the Worker; run consumers, jobs and schedules in a backend on a container target.' },
};

function markerArg(marker, kind) {
  const m = new RegExp(`^${kind}\\(([^)]*)\\)$`).exec(marker);
  return m ? m[1].split(';').map((s) => s.trim()) : [];
}

export function differenceRows(report) {
  const known = new Set(report.kCodes.map((k) => k.id));
  for (const id of known) {
    if (!DIFFERENCES[id]) throw new Error(`the report has ${id}; add a row for it to DIFFERENCES in scripts/generate-cloudflare-differences.mjs`);
  }
  const counts = new Map();
  for (const c of report.cases) {
    for (const id of markerArg(c.marker, 'x')) {
      if (!known.has(id)) throw new Error(`${c.id} names ${id}, which the report does not define`);
      counts.set(id, (counts.get(id) ?? 0) + 1);
    }
  }
  return report.kCodes.map(({ id }) => ({ id, checks: counts.get(id) ?? 0, ...DIFFERENCES[id] }));
}

export function capabilityRows(report) {
  const rows = new Map();
  for (const c of report.cases) {
    const caps = [...markerArg(c.marker, 'refused'), ...markerArg(c.marker, 'unsupported').filter((x) => CAPABILITIES[x])];
    for (const cap of markerArg(c.marker, 'refused')) {
      if (!CAPABILITIES[cap]) throw new Error(`${c.id} is refused for ${cap}; add a row for it to CAPABILITIES in scripts/generate-cloudflare-differences.mjs`);
    }
    for (const cap of caps) {
      if (!rows.has(cap)) rows.set(cap, { groups: new Set(), checks: 0 });
      rows.get(cap).groups.add(c.group);
      rows.get(cap).checks += 1;
    }
  }
  return [...rows.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([cap, r]) => ({ cap, groups: [...r.groups].sort(), checks: r.checks, ...CAPABILITIES[cap] }));
}

export function renderDifferences(report) {
  const lines = ['| Code | Service | On Cloudflare | Local stand-in | Checks that differ |', '| --- | --- | --- | --- | --- |'];
  for (const row of differenceRows(report)) {
    lines.push(`| ${row.id} | ${GROUPS[row.group]} | ${row.what} | ${row.local} | ${row.checks || 'None'} |`);
  }
  return lines.join('\n');
}

export function renderCapabilities(report) {
  const lines = ['| Capability | Refused | Service | Use instead | Checks |', '| --- | --- | --- | --- | --- |'];
  for (const row of capabilityRows(report)) {
    lines.push(`| \`${row.cap}\` | ${row.what} | ${row.groups.map((g) => GROUPS[g]).join(', ')} | ${row.instead} | ${row.checks} |`);
  }
  return lines.join('\n');
}

function block(name) {
  return {
    start: `{/* BEGIN GENERATED ${name}: from the local Workers conformance report by scripts/generate-cloudflare-differences.mjs. Do not edit by hand. */}`,
    end: `{/* END GENERATED ${name} */}`,
  };
}

export function renderPage(page, report) {
  let out = page;
  for (const [name, body] of [['cloudflare-differences', renderDifferences(report)], ['worker-capabilities', renderCapabilities(report)]]) {
    const { start, end } = block(name);
    const from = out.indexOf(start);
    const to = out.indexOf(end);
    if (from < 0 || to < from) throw new Error(`cloudflare.mdx has no ${name} block`);
    out = `${out.slice(0, from + start.length)}\n\n${body}\n\n${out.slice(to)}`;
  }
  return out;
}

export function loadReport() {
  return JSON.parse(readFileSync(snapshotPath, 'utf8'));
}

// Trim a full conformance report to the snapshot: no paths, timings or
// free-text results, only what the tables read.
export function trim(full) {
  const note = (full.notes ?? []).find((n) => n.startsWith('K-codes: '));
  if (!note) throw new Error('the report has no K-codes note');
  const kCodes = [...note.slice('K-codes: '.length).matchAll(/(K-?Q?\d+) (.*?)(?=; K-?Q?\d+ |$)/g)].map((m) => ({ id: m[1], text: m[2] }));
  return {
    format: full.format,
    environment: full.environment,
    source: `infra-conformance local Workers run, ${String(full.startedAt).slice(0, 10)}`,
    kCodes,
    cases: full.cases.map((c) => ({ id: c.id, group: c.group, marker: c.marker, outcome: c.outcome })),
  };
}

function main(argv) {
  const fromIndex = argv.indexOf('--from');
  if (fromIndex >= 0) {
    const full = JSON.parse(readFileSync(argv[fromIndex + 1], 'utf8'));
    if (full.environment !== 'local-workers') throw new Error(`expected a local-workers report, got ${full.environment}`);
    writeFileSync(snapshotPath, `${JSON.stringify(trim(full), null, 2)}\n`);
  }
  const page = readFileSync(pagePath, 'utf8');
  const next = renderPage(page, loadReport());
  if (argv.includes('--check')) {
    if (next !== page) {
      console.error('cloudflare.mdx is out of date with the local Workers report; run node scripts/generate-cloudflare-differences.mjs');
      process.exit(1);
    }
    console.log('Cloudflare difference and capability tables match the report.');
    return;
  }
  if (next !== page) writeFileSync(pagePath, next);
  console.log('Cloudflare difference and capability tables written.');
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main(process.argv.slice(2));
