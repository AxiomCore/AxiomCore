// Generates the infrastructure sandbox rows of introduction/support-matrix.mdx
// and the whole of infrastructure/fidelity.mdx from the emulator conformance
// reports of the infrastructure engine.
// Maintainer tool: the public pages never point at it.
//
//   node scripts/gen-infra-matrix.mjs --reports <dir>   refresh the snapshot, then the pages
//   node scripts/gen-infra-matrix.mjs [--check]         render the pages from the snapshot
//
// <dir> holds `axiom-infra-conformance/v1` reports (the engine repository's
// crates/infra-conformance/reports). The newest report per emulator is
// reduced to generated/infrastructure/conformance.json (case ids, areas,
// markers, outcomes and the expected behaviour; never endpoints, keys or
// logs), so the docs check needs no sibling checkout. Every row is labelled
// Experimental: these are emulator results, and no report from a real cloud
// account exists yet. --check fails instead of writing when a page or the
// snapshot is out of date.
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

export const docsRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');
export const snapshotPath = join(docsRoot, 'generated', 'infrastructure', 'conformance.json');
export const matrixPath = join(docsRoot, 'content', 'docs', 'introduction', 'support-matrix.mdx');
export const fidelityPath = join(docsRoot, 'content', 'docs', 'infrastructure', 'fidelity.mdx');
export const SNAPSHOT_FORMAT = 'axiom-docs-infra-conformance/v1';
const REPORT_FORMAT = 'axiom-infra-conformance/v1';
const BEGIN = '{/* BEGIN GENERATED infra-matrix */}';
const END = '{/* END GENERATED infra-matrix */}';

const PROVIDERS = {
  'floci-aws': { id: 'aws', name: 'AWS', emulator: 'AWS emulator' },
  'floci-gcp': { id: 'gcp', name: 'Google Cloud', emulator: 'GCP emulator' },
  'local-workers': { id: 'cloudflare', name: 'Cloudflare', emulator: 'local Workers runtime' },
};

// Capabilities a Worker binding refuses or a local Workers run cannot test
// (markers `refused(<cap>)` and `unsupported(<cap>)`), in public words.
export const CAPABILITIES = {
  queueConsumer: 'a queue consumer is not part of this run',
  presignedUrls: 'a Worker binding has no presigned URLs',
  conditionalWrites: 'a Worker binding has no conditional writes',
  multipart: 'a Worker binding has no multipart uploads',
  faultInjection: 'faults cannot be injected into the local Workers runtime',
  bindingAuthority: 'the local Workers runtime does not enforce binding authority',
  gcpOnly: 'the case applies to Google Cloud only',
  workersGetCeiling: 'a Worker reads objects up to a size ceiling',
  workersResponseCeiling: 'a Worker response has a size ceiling',
  realThrottling: 'the local runtime has no throttling or quotas',
};

// Known differences between the emulators and the clouds, in public words.
export const GAPS = {
  G1: 'the emulator does not enforce access checks',
  G2: 'the emulator finishes asynchronous work at once, with no eventual consistency',
  G3: 'the emulator has no throttling or quotas',
  G4: 'the managed cache needs Docker, which the sandbox does not run',
  G5: 'the GCP emulator has no managed cache service',
  G6: 'the GCP emulator serves Firestore over gRPC only',
  G7: 'the emulator accepts presigned URLs without a valid signature when checks are off',
  G8: 'the emulator does not check destination resource policies',
  G9: 'timing differs, for example a 10 second scheduler tick',
  G10: 'feature presence is still being established',
  G11: 'the AWS emulator ignores the key rotation period',
};

const AREAS = {
  'bucket/v1': 'Buckets (`bucket/v1`)',
  'queue/v1': 'Queues (`queue/v1`)',
  'topic/v1': 'Topics (`topic/v1`)',
  'collection/v1': 'Collections (`collection/v1`)',
  'cache/v1': 'Caches (`cache/v1`)',
  driver: 'Provider drivers (create, update, delete, drift and errors)',
};

/** Neutral public text: no emulator product names. */
export function neutral(text) {
  return String(text ?? '')
    .replace(/floci-gcp/gi, 'the GCP emulator')
    .replace(/floci(?:-aws)?/gi, 'the emulator')
    .replace(/—/g, ',');
}

function version(engine) {
  return String(engine).match(/\d+\.\d+\.\d+/)?.[0] ?? 'unknown';
}

/** Reduce raw reports to the snapshot: the newest report per emulator. */
export function snapshotFromReports(reports) {
  const newest = new Map();
  for (const report of reports) {
    if (report.format !== REPORT_FORMAT || !PROVIDERS[report.environment]) continue;
    const previous = newest.get(report.environment);
    if (!previous || report.finishedAt > previous.finishedAt) newest.set(report.environment, report);
  }
  const out = [...newest.values()]
    .sort((a, b) => PROVIDERS[a.environment].id.localeCompare(PROVIDERS[b.environment].id))
    .map((report) => ({
      provider: PROVIDERS[report.environment].id,
      emulatorVersion: version(report.engine),
      finishedAt: report.finishedAt,
      totals: report.totals,
      cases: report.cases.map((c) => ({
        id: c.id,
        group: c.group,
        kind: c.kind ?? c.group.split('/')[0],
        marker: c.marker,
        outcome: c.outcome,
        expected: neutral(c.expected),
      })),
    }));
  return { format: SNAPSHOT_FORMAT, reports: out };
}

export function readReports(dir) {
  return readdirSync(dir)
    .filter((name) => name.endsWith('.json'))
    .sort()
    .map((name) => JSON.parse(readFileSync(join(dir, name), 'utf8')));
}

function providerOf(id) {
  return Object.values(PROVIDERS).find((p) => p.id === id);
}

function gapText(marker) {
  const ids = [...String(marker).matchAll(/G\d+/g)].map((m) => m[0]);
  const texts = ids.map((id) => GAPS[id]).filter(Boolean);
  if (/static keys/.test(marker)) texts.push('the sandbox uses static keys');
  for (const m of String(marker).matchAll(/(?:refused|unsupported)\(([A-Za-z]+)/g)) {
    if (CAPABILITIES[m[1]]) texts.push(CAPABILITIES[m[1]]);
  }
  return texts.join('; ');
}

/** Public result of one case on one emulator. */
export function cell(c) {
  if (!c) return 'Not in the run';
  const gaps = gapText(c.marker);
  const suffix = gaps ? `: ${gaps}` : '';
  switch (c.outcome) {
    case 'pass': return 'Same';
    case 'expected-to-differ': return `Differs${suffix}`;
    case 'fail': return 'Fails';
    default: return /^(na|refused|unsupported\(gcpOnly)/.test(String(c.marker)) ? `Not applicable${suffix}` : `Not run${suffix}`;
  }
}

const escapeCell = (text) => String(text).replace(/\|/g, '\\|').replace(/\n/g, ' ').replace(/[{}<>]/g, (ch) => `\\${ch}`);

function bucketOf(outcome) {
  if (outcome === 'pass') return 'same';
  if (outcome === 'expected-to-differ') return 'differs';
  if (outcome === 'fail') return 'fails';
  return 'notRun';
}

/** The generated block of the support matrix. */
export function renderMatrix(snapshot) {
  const lines = [
    BEGIN,
    '',
    '| Provider | Resource kind | Target | Cases | Same | Differs | Fails | Not run | Status |',
    '| --- | --- | --- | --- | --- | --- | --- | --- | --- |',
  ];
  for (const report of snapshot.reports) {
    const provider = providerOf(report.provider);
    const kinds = new Map();
    for (const c of report.cases) {
      const row = kinds.get(c.kind) ?? { same: 0, differs: 0, fails: 0, notRun: 0, total: 0 };
      row[bucketOf(c.outcome)] += 1;
      row.total += 1;
      kinds.set(c.kind, row);
    }
    for (const [kind, row] of [...kinds].sort(([a], [b]) => a.localeCompare(b))) {
      lines.push(`| ${provider.name} | \`${kind}\` | Local sandbox, ${provider.emulator} ${report.emulatorVersion} | ${row.total} | ${row.same} | ${row.differs} | ${row.fails} | ${row.notRun} | Experimental |`);
    }
  }
  lines.push('');
  const dates = snapshot.reports.map((r) => `${providerOf(r.provider).emulator} ${r.finishedAt.slice(0, 10)}`).join(', ');
  lines.push(`Emulator runs: ${dates}. No run against a real cloud account has been published, so every row is Experimental.`);
  lines.push('', END);
  return lines.join('\n');
}

export function replaceBlock(text, block) {
  const start = text.indexOf(BEGIN);
  const end = text.indexOf(END);
  if (start < 0 || end < start) throw new Error('support-matrix.mdx has no generated infra-matrix region');
  return text.slice(0, start) + block + text.slice(end + END.length);
}

/** The whole fidelity page. */
export function renderFidelity(snapshot) {
  const providers = snapshot.reports.map((r) => r.provider);
  const header = providers.map((p) => providerOf(p).emulator);
  const out = [
    '---',
    'title: Sandbox fidelity',
    'description: How closely the local AWS and GCP emulators and the local Workers runtime behave like the clouds, case by case, from the conformance runs.',
    'pageType: reference',
    '---',
    '',
    '{/* Generated by docs/scripts/gen-infra-matrix.mjs; do not edit by hand. */}',
    '',
    'The local sandbox runs your infrastructure on emulators. This page lists, for',
    'each conformance case, whether the emulator behaved as the cloud is expected',
    'to. Use it to decide which behaviour you can test locally and which you',
    'should check in a live environment.',
    '',
    '<StatusNote status="experimental" title="Experimental">',
    'These results come from emulator runs only. No run against a real cloud',
    'account has been published yet, so every kind and target stays Experimental.',
    '</StatusNote>',
    '',
    '## How to read the results',
    '',
    '| Result | Meaning |',
    '| --- | --- |',
    '| Same | The emulator behaved as the cloud is expected to. |',
    '| Differs | The emulator differs in a known way, named after the colon. Check this behaviour in a live environment. |',
    '| Fails | The case failed on the emulator. Do not rely on this behaviour in the sandbox. |',
    '| Not run | The case was not run on this emulator, for the reason given if one is known. |',
    '| Not applicable | The case does not apply to this provider or emulator. |',
    '| Not in the run | This emulator\'s run has no such case. |',
    '',
    '## Runs',
    '',
    '| Emulator | Version | Finished | Cases | Passed | Failed | Differs | Skipped |',
    '| --- | --- | --- | --- | --- | --- | --- | --- |',
  ];
  for (const r of snapshot.reports) {
    const t = r.totals;
    out.push(`| ${providerOf(r.provider).emulator} | ${r.emulatorVersion} | ${r.finishedAt.slice(0, 10)} | ${t.cases} | ${t.pass} | ${t.fail} | ${t.expectedToDiffer} | ${t.skipped} |`);
  }
  const groups = [...new Set(snapshot.reports.flatMap((r) => r.cases.map((c) => c.group)))]
    .sort((a, b) => (a === 'driver') - (b === 'driver') || a.localeCompare(b));
  for (const group of groups) {
    out.push('', `## ${AREAS[group] ?? `\`${group}\``}`, '');
    const isDriver = group === 'driver';
    out.push(`| Case |${isDriver ? ' Kind |' : ''} Expected behaviour | ${header.join(' | ')} |`);
    out.push(`| --- |${isDriver ? ' --- |' : ''} --- | ${header.map(() => '---').join(' | ')} |`);
    const keys = new Map();
    for (const r of snapshot.reports) {
      for (const c of r.cases) {
        if (c.group !== group) continue;
        const key = `${c.kind}\u0000${c.id}`;
        if (!keys.has(key)) keys.set(key, { id: c.id, kind: c.kind, expected: c.expected, cells: {} });
        keys.get(key).cells[r.provider] = c;
      }
    }
    for (const row of [...keys.values()].sort((a, b) => a.id.localeCompare(b.id) || a.kind.localeCompare(b.kind))) {
      const cells = providers.map((p) => escapeCell(cell(row.cells[p])));
      out.push(`| \`${row.id}\` |${isDriver ? ` \`${row.kind}\` |` : ''} ${escapeCell(row.expected)} | ${cells.join(' | ')} |`);
    }
  }
  out.push('', '## Next steps', '',
    '- [Support and availability](/introduction/support-matrix) summarises these results per provider and kind.',
    '- [Sandbox](/infrastructure/sandbox) explains which kinds run locally.',
    '- [Test on a sandbox](/infrastructure/testing-on-a-sandbox) runs your backend tests against it.', '');
  return out.join('\n');
}

function main() {
  const args = process.argv.slice(2);
  const index = args.indexOf('--reports');
  const reportsDir = index >= 0 ? args[index + 1] : undefined;
  const checkOnly = args.includes('--check');
  const stale = [];
  const update = (path, next) => {
    let current = '';
    try { current = readFileSync(path, 'utf8'); } catch { /* new file */ }
    if (current === next) return;
    if (checkOnly) stale.push(path);
    else {
      mkdirSync(dirname(path), { recursive: true });
      writeFileSync(path, next);
      console.log(`gen-infra-matrix: wrote ${path}`);
    }
  };
  if (reportsDir) update(snapshotPath, `${JSON.stringify(snapshotFromReports(readReports(reportsDir)), null, 2)}\n`);
  const snapshot = JSON.parse(readFileSync(snapshotPath, 'utf8'));
  update(matrixPath, replaceBlock(readFileSync(matrixPath, 'utf8'), renderMatrix(snapshot)));
  update(fidelityPath, renderFidelity(snapshot));
  for (const path of stale) console.error(`gen-infra-matrix: ${path} is out of date; run without --check`);
  process.exit(stale.length ? 1 : 0);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main();
