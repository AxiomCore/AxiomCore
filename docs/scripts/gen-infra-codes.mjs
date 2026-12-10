// Keeps the infrastructure rows of reference/error-codes.mdx in step with the
// code registries compiled into the Axiom CLI.
// Maintainer tool: the public pages never point at it.
//
//   node scripts/gen-infra-codes.mjs --binary <axiom>   refresh the snapshot
//   node scripts/gen-infra-codes.mjs [--check]          compare page and snapshot
//
// The binary's hidden `axiom __codes --json` command prints every registry
// (`axiom-codes/v1`). The snapshot is committed as
// generated/infrastructure/codes.json so the docs check needs no binary.
// The page fails the check when a code of a `required` registry has no row,
// or when the page names an `AIN` or `AXINFRA_` code that no registry knows.
// With --binary and --check, a snapshot that differs from the binary fails.
import { execFileSync } from 'node:child_process';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

export const docsRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');
export const snapshotPath = join(docsRoot, 'generated', 'infrastructure', 'codes.json');
export const pagePath = join(docsRoot, 'content', 'docs', 'reference', 'error-codes.mdx');
export const CODES_FORMAT = 'axiom-codes/v1';

const CODE = /^(?:AIN\d{3}|AXINFRA_[A-Z0-9_]*[A-Z0-9])$/;

/** Parse and check an `axiom-codes/v1` export. */
export function parseExport(text) {
  const value = JSON.parse(text);
  if (value.format !== CODES_FORMAT) throw new Error(`expected ${CODES_FORMAT}, found ${value.format}`);
  if (!Array.isArray(value.registries) || value.registries.length === 0) throw new Error('no registries');
  for (const registry of value.registries) {
    if (typeof registry.id !== 'string' || !Array.isArray(registry.codes)) throw new Error('malformed registry');
  }
  return value;
}

/** The snapshot without the CLI version, which changes on every release. */
export function canonicalExport(value) {
  return `${JSON.stringify({ format: value.format, registries: value.registries }, null, 2)}\n`;
}

/** Codes the page documents (first cell of a table row) and mentions anywhere in inline code. */
export function pageCodes(text) {
  const documented = new Set();
  const mentioned = new Set();
  for (const line of text.split('\n')) {
    // The first cell may name several codes: | `AIN340`, `AIN341` | ...
    const first = line.match(/^\|([^|]*)\|/)?.[1] ?? '';
    for (const match of first.matchAll(/`([A-Z0-9_]+)`/g)) if (CODE.test(match[1])) documented.add(match[1]);
  }
  for (const match of text.matchAll(/`([A-Z][A-Z0-9_]+)`/g)) {
    if (CODE.test(match[1])) mentioned.add(match[1]);
  }
  return { documented, mentioned };
}

/** Compare a page with an export: required codes without a row, and page codes no registry knows. */
export function comparePage(exported, text) {
  const { documented, mentioned } = pageCodes(text);
  const known = new Set(exported.registries.flatMap((registry) => registry.codes));
  const missing = [];
  for (const registry of exported.registries) {
    if (!registry.required) continue;
    for (const code of registry.codes) if (!documented.has(code)) missing.push({ code, registry: registry.id });
  }
  const unknown = [...mentioned].filter((code) => !known.has(code)).sort();
  const optional = exported.registries
    .filter((registry) => !registry.required)
    .flatMap((registry) => registry.codes.filter((code) => !documented.has(code)));
  return { missing, unknown, undocumentedOptional: [...new Set(optional)].sort(), documented: documented.size };
}

function binaryExport(binary) {
  return parseExport(execFileSync(binary, ['__codes', '--json'], { encoding: 'utf8' }));
}

function main() {
  const args = process.argv.slice(2);
  const index = args.indexOf('--binary');
  const binary = index >= 0 ? args[index + 1] : undefined;
  const checkOnly = args.includes('--check');
  let failed = false;
  if (binary) {
    const fresh = canonicalExport(binaryExport(binary));
    let current = '';
    try { current = readFileSync(snapshotPath, 'utf8'); } catch { /* first run */ }
    if (fresh !== current) {
      if (checkOnly) {
        console.error(`gen-infra-codes: ${snapshotPath} differs from \`${binary} __codes --json\`; run without --check`);
        failed = true;
      } else {
        mkdirSync(dirname(snapshotPath), { recursive: true });
        writeFileSync(snapshotPath, fresh);
        console.log(`gen-infra-codes: wrote ${snapshotPath}`);
      }
    }
  }
  const exported = parseExport(readFileSync(snapshotPath, 'utf8'));
  const result = comparePage(exported, readFileSync(pagePath, 'utf8'));
  for (const { code, registry } of result.missing) console.error(`missing on the page: ${code} (${registry})`);
  for (const code of result.unknown) console.error(`on the page but in no registry: ${code}`);
  if (result.undocumentedOptional.length) {
    console.log(`reserved codes without a row (allowed): ${result.undocumentedOptional.join(', ')}`);
  }
  if (result.missing.length || result.unknown.length) failed = true;
  console.log(`gen-infra-codes: ${result.documented} documented codes, ${result.missing.length} missing, ${result.unknown.length} unknown`);
  process.exit(failed ? 1 : 0);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main();
