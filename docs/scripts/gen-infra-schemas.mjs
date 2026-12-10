// Generates reference/infrastructure-schemas.mdx from the infrastructure JSON
// Schemas and the seed file format of the Axiom library.
// Maintainer tool: the public pages never point at it.
//
//   node scripts/gen-infra-schemas.mjs --lib <axiom-lib dir>   refresh the snapshot, then the page
//   node scripts/gen-infra-schemas.mjs [--check]               render the page from the snapshot
//
// <axiom-lib dir> is a checkout of the library: every
// schemas/axiom-infrastructure-*-v1.schema.json file is read, and the seed
// format and its kind table come from src/infrastructure/seed.rs. The result
// is committed as generated/infrastructure/schemas.json so the docs check
// needs no sibling checkout. Schema descriptions are not copied: they cite
// internal design records. --check fails instead of writing when the page or
// the snapshot is out of date.
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

export const docsRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');
export const snapshotPath = join(docsRoot, 'generated', 'infrastructure', 'schemas.json');
export const pagePath = join(docsRoot, 'content', 'docs', 'reference', 'infrastructure-schemas.mdx');
export const SNAPSHOT_FORMAT = 'axiom-docs-infra-schemas/v1';
export const SCHEMA_FILE = /^axiom-infrastructure-[a-z-]+-v\d+\.schema\.json$/;

// Public one-line purpose per format; a schema without one shows its title.
const PURPOSE = {
  'axiom-infrastructure-contract/v1': 'The public contract an infrastructure package exports: environments, resources, outputs, imports and composite kinds. Backends and other projects compile against it.',
  'axiom-infrastructure-plan/v1': 'The private plan the engine applies: providers, parameters, resources, workloads, notifications, outputs and Terraform roots, with digests of the contract, sources and catalog.',
  'axiom-infrastructure-outputs/v1': 'The non-secret outputs of one environment or instance after an apply, tied to the plan digest.',
  'axiom-infrastructure-link/v1': 'The record of one workload\'s link: bindings, configuration, secret references and the cloud grants derived for it. It holds no values.',
  'axiom-infrastructure-projects-lock/v1': 'Pins the backend and database projects an infrastructure project releases with, in `.axiom/AxiomProjects.lock`.',
};

const refName = (ref) => String(ref).split('/').pop();

function typeOf(schema) {
  if (!schema || typeof schema !== 'object') return 'any';
  if ('const' in schema) return `\`${JSON.stringify(schema.const)}\``;
  if (Array.isArray(schema.enum)) return schema.enum.map((v) => `\`${JSON.stringify(v)}\``).join(', ');
  if (schema.$ref) return `object (\`${refName(schema.$ref)}\`)`;
  if (schema.type === 'array') return `array of ${typeOf(schema.items)}`;
  if (Array.isArray(schema.type)) return schema.type.join(' or ');
  if (schema.type) return schema.type;
  if (schema.oneOf || schema.anyOf) return 'one of several shapes';
  return 'any';
}

/** Reduce one schema document to the facts the page shows. */
export function summariseSchema(file, schema) {
  const required = new Set(schema.required ?? []);
  const format = schema.properties?.format?.const ?? null;
  return {
    file,
    id: schema.$id ?? null,
    title: schema.title ?? file,
    format,
    fields: Object.entries(schema.properties ?? {}).map(([name, value]) => ({
      name,
      type: typeOf(value),
      required: required.has(name),
    })),
    definitions: Object.keys(schema.$defs ?? {}).sort(),
  };
}

/** The seed format string and its kind table, from seed.rs. */
export function seedFromSource(text) {
  const format = text.match(/pub const SEED_FORMAT: &str = "([^"]+)"/)?.[1];
  if (!format) throw new Error('seed.rs: no SEED_FORMAT');
  const kinds = [];
  for (const line of text.split('\n')) {
    const row = line.match(/^\/\/! \| `([A-Za-z]+)` \| (.+) \|$/);
    if (row) kinds.push({ kind: row[1], operations: row[2].replace(/\\\|/g, 'or') });
  }
  if (kinds.length === 0) throw new Error('seed.rs: no kind table');
  return { format, kinds };
}

export function snapshotFromLib(libDir) {
  const dir = join(libDir, 'schemas');
  const files = readdirSync(dir).filter((name) => SCHEMA_FILE.test(name)).sort();
  return {
    format: SNAPSHOT_FORMAT,
    schemas: files.map((file) => summariseSchema(file, JSON.parse(readFileSync(join(dir, file), 'utf8')))),
    seed: seedFromSource(readFileSync(join(libDir, 'src', 'infrastructure', 'seed.rs'), 'utf8')),
  };
}

const anchor = (file) => file.replace(/\.schema\.json$/, '');

export function renderPage(snapshot) {
  const out = [
    '---',
    'title: Infrastructure document schemas',
    'description: JSON Schema files and the seed format of infrastructure contracts, plans, outputs, link records and project locks.',
    'pageType: reference',
    '---',
    '',
    '{/* Generated by docs/scripts/gen-infra-schemas.mjs; do not edit by hand. */}',
    '',
    'The infrastructure commands read and write the JSON documents below. Each has a',
    'JSON Schema (draft 2020-12) that tools can validate against. The documents are',
    'canonical JSON: arrays are sorted and unique, and optional fields are omitted',
    'when empty. Seed files are hand-written and have no schema file.',
    '',
    '<StatusNote status="experimental" title="Experimental">',
    'Infrastructure formats are Experimental. A `v1` format keeps its fields within a',
    'release line, but new optional fields can appear.',
    '</StatusNote>',
    '',
    '## Formats',
    '',
    '| Format | Schema file | Purpose |',
    '| --- | --- | --- |',
  ];
  for (const s of snapshot.schemas) {
    const purpose = PURPOSE[s.format] ?? s.title;
    out.push(`| \`${s.format ?? s.title}\` | [\`${s.file}\`](#${anchor(s.file)}) | ${purpose} |`);
  }
  out.push(`| \`${snapshot.seed.format}\` | none | Data a sandbox starts with. See [Seed data](/infrastructure/seeds). |`);
  for (const s of snapshot.schemas) {
    out.push('', `## \`${s.file}\``, '', `<span id="${anchor(s.file)}" />`, '');
    out.push(`${s.title}.${s.id ? ` Schema id: \`${s.id}\`.` : ''}`, '');
    out.push('| Field | Type | Required |', '| --- | --- | --- |');
    for (const f of s.fields) out.push(`| \`${f.name}\` | ${f.type} | ${f.required ? 'yes' : 'no'} |`);
    if (s.definitions.length) {
      out.push('', `Shared definitions: ${s.definitions.map((d) => `\`${d}\``).join(', ')}.`);
    }
  }
  out.push('', `## Seed files (\`${snapshot.seed.format}\`)`, '',
    'A seed file names one resource and lists the operations that load it. Only',
    'these kinds take seed data; any other kind is refused with `AXINFRA_SEED_KIND`.', '',
    '| Kind | Operations |', '| --- | --- |');
  for (const k of snapshot.seed.kinds) out.push(`| \`${k.kind}\` | ${k.operations} |`);
  out.push('', '## Next steps', '',
    '- [Plan and apply](/infrastructure/plan-and-apply) shows where plans and outputs are written.',
    '- [Link](/infrastructure/link) explains link records.',
    '- [Runtime errors](/reference/error-codes#infrastructure-diagnostics-ain) lists the codes these formats raise.', '');
  return out.join('\n');
}

function main() {
  const args = process.argv.slice(2);
  const index = args.indexOf('--lib');
  const libDir = index >= 0 ? args[index + 1] : undefined;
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
      console.log(`gen-infra-schemas: wrote ${path}`);
    }
  };
  if (libDir) update(snapshotPath, `${JSON.stringify(snapshotFromLib(libDir), null, 2)}\n`);
  update(pagePath, renderPage(JSON.parse(readFileSync(snapshotPath, 'utf8'))));
  for (const path of stale) console.error(`gen-infra-schemas: ${path} is out of date; run without --check`);
  process.exit(stale.length ? 1 : 0);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main();
