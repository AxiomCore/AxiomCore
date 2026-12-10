#!/usr/bin/env node
// Generates the refusal and limit tables on the Functions page from the
// function target profiles that `axiom server targets` prints.
//
// The profiles are kept in lib/function-target-profiles.json. A function
// profile is the Linux container profile minus what a function host cannot
// run, so every transport, provider and facility that the container profile
// has and a function profile lacks becomes one refusal row. Each row's code
// and replacement come from REFUSALS below; a removed item without an entry
// fails the generator, so a profile change cannot leave the page behind.
//
//   node scripts/generate-function-refusals.mjs            rewrite the tables
//   node scripts/generate-function-refusals.mjs --check    fail if they differ
//   node scripts/generate-function-refusals.mjs --from targets.json
//       refresh the snapshot from saved `axiom server targets` output, then
//       rewrite the tables
import { readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const docsRoot = join(dirname(fileURLToPath(import.meta.url)), '..');
export const snapshotPath = join(docsRoot, 'lib', 'function-target-profiles.json');
export const pagePath = join(docsRoot, 'content', 'docs', 'infrastructure', 'functions.mdx');

export const FUNCTION_TARGETS = ['function-aws-amd64', 'function-aws-arm64', 'function-gcp-amd64'];
const CONTAINER_FOR = { x86_64: 'container-amd64', aarch64: 'container-arm64' };

// What each profile difference means to a backend author, and the plan-time
// code that reports it. Keys are `<profile field>:<value>`.
export const REFUSALS = {
  'transports:sse': { what: 'Server-sent events', code: 'AIN368', instead: 'Return a JSON response, or serve the endpoint from a container workload.' },
  'transports:ndjson': { what: 'NDJSON streams', code: 'AIN368', instead: 'Return a JSON response, or serve the endpoint from a container workload.' },
  'transports:websocket': { what: 'WebSocket endpoints', code: 'AIN368', instead: 'Serve the endpoint from a container workload.' },
  'providers:localUpload': { what: 'The `localUpload` provider', code: 'AIN365', instead: 'Bind the resource to a [bucket](/infrastructure/link).' },
  'providers:memoryCache': { what: 'The `memoryCache` provider', code: 'AIN365', instead: 'Bind the resource to a `cache`.' },
  'providers:memoryCoordination': { what: 'Admission and rate limits coordinated in one instance\'s memory', code: 'AIN365', instead: 'Bind a `cache` as the coordination store.' },
  'providers:jsonSnapshot': { what: 'The `jsonSnapshot` provider', code: 'AIN365', instead: 'Bind the resource to a `collection`.' },
  'facilities:filesystem': { what: 'A persistent local filesystem', code: 'AIN361', instead: 'Keep files in a bucket and records in a collection.' },
};

const GROUPS = [
  { label: 'Lambda (`function-aws-amd64`, `function-aws-arm64`)', ids: ['function-aws-amd64', 'function-aws-arm64'] },
  { label: 'Cloud Run (`function-gcp-amd64`)', ids: ['function-gcp-amd64'] },
];

const LIMITS = [
  ['jsonRequestBytes', 'JSON request body'],
  ['jsonResponseBytes', 'JSON response body'],
  ['releaseBytes', 'Release size (unzipped on Lambda)'],
  ['releaseFiles', 'Files in a release'],
];

function mib(bytes) {
  const value = bytes / 1_048_576;
  return Number.isInteger(value) ? `${value} MiB` : `${bytes} bytes`;
}

function short(id) {
  return `\`${id}\``;
}

export function refusalRows(profiles) {
  const rows = new Map();
  for (const id of FUNCTION_TARGETS) {
    const fn = profiles[id];
    if (!fn) throw new Error(`the snapshot has no ${id} profile`);
    const base = profiles[CONTAINER_FOR[fn.architecture]];
    if (!base) throw new Error(`the snapshot has no container profile for ${fn.architecture}`);
    for (const field of ['transports', 'providers', 'facilities']) {
      const kept = new Set(fn[field]);
      for (const value of base[field]) {
        if (kept.has(value)) continue;
        const key = `${field}:${value}`;
        if (!REFUSALS[key]) throw new Error(`${id} drops ${key}; add a row for it to REFUSALS in scripts/generate-function-refusals.mjs`);
        if (!rows.has(key)) rows.set(key, new Set());
        rows.get(key).add(id);
      }
    }
  }
  return [...rows.entries()]
    .sort(([a], [b]) => (REFUSALS[a].code + a).localeCompare(REFUSALS[b].code + b))
    .map(([key, ids]) => ({ key, ids: [...ids].sort(), ...REFUSALS[key] }));
}

export function renderRefusals(profiles) {
  const lines = ['| Refused | Targets | Code | Use instead |', '| --- | --- | --- | --- |'];
  for (const row of refusalRows(profiles)) {
    const targets = row.ids.length === FUNCTION_TARGETS.length ? 'All' : row.ids.map(short).join(', ');
    lines.push(`| ${row.what} | ${targets} | \`${row.code}\` | ${row.instead} |`);
  }
  return lines.join('\n');
}

export function renderLimits(profiles) {
  const container = profiles['container-amd64'];
  const lines = [
    `| Limit | ${GROUPS.map((g) => g.label).join(' | ')} | Container, for comparison |`,
    `| --- | ${GROUPS.map(() => '---').join(' | ')} | --- |`,
  ];
  for (const [field, label] of LIMITS) {
    const cells = GROUPS.map((group) => {
      const values = new Set(group.ids.map((id) => profiles[id].limits[field]));
      if (values.size !== 1) throw new Error(`${group.label} disagree on ${field}`);
      const [value] = values;
      return field === 'releaseFiles' ? String(value) : mib(value);
    });
    const base = container.limits[field];
    lines.push(`| ${label} | ${cells.join(' | ')} | ${field === 'releaseFiles' ? base : mib(base)} |`);
  }
  return lines.join('\n');
}

function block(name) {
  return {
    start: `{/* BEGIN GENERATED ${name}: from the function target profiles by scripts/generate-function-refusals.mjs. Do not edit by hand. */}`,
    end: `{/* END GENERATED ${name} */}`,
  };
}

export function renderPage(page, profiles) {
  let out = page;
  for (const [name, body] of [['function-refusals', renderRefusals(profiles)], ['function-limits', renderLimits(profiles)]]) {
    const { start, end } = block(name);
    const from = out.indexOf(start);
    const to = out.indexOf(end);
    if (from < 0 || to < from) throw new Error(`functions.mdx has no ${name} block`);
    out = `${out.slice(0, from + start.length)}\n\n${body}\n\n${out.slice(to)}`;
  }
  return out;
}

export function loadProfiles() {
  return JSON.parse(readFileSync(snapshotPath, 'utf8')).profiles;
}

function main(argv) {
  const fromIndex = argv.indexOf('--from');
  if (fromIndex >= 0) {
    const catalog = JSON.parse(readFileSync(argv[fromIndex + 1], 'utf8'));
    const snapshot = JSON.parse(readFileSync(snapshotPath, 'utf8'));
    const profiles = {};
    for (const id of ['container-amd64', 'container-arm64', ...FUNCTION_TARGETS]) {
      if (!catalog[id]) throw new Error(`the catalog has no ${id} profile`);
      profiles[id] = catalog[id];
    }
    snapshot.profiles = profiles;
    writeFileSync(snapshotPath, `${JSON.stringify(snapshot, null, 2)}\n`);
  }
  const page = readFileSync(pagePath, 'utf8');
  const next = renderPage(page, loadProfiles());
  if (argv.includes('--check')) {
    if (next !== page) {
      console.error('functions.mdx is out of date with the function target profiles; run node scripts/generate-function-refusals.mjs');
      process.exit(1);
    }
    console.log('Function refusal and limit tables match the profiles.');
    return;
  }
  if (next !== page) writeFileSync(pagePath, next);
  console.log('Function refusal and limit tables written.');
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main(process.argv.slice(2));
