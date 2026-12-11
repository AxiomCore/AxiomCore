import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const script = path.join(path.dirname(fileURLToPath(import.meta.url)), '..', '..', 'tools', 'docs-vs-binary.py');

// A stand-in for `axiom` that prints clap-style help for a small command tree.
const fakeAxiom = `#!/bin/sh
case "$*" in
"--version") echo "axiom 9.9.9" ;;
"--help") printf 'Usage: axiom <COMMAND>\\n\\nCommands:\\n  auth  Administer authentication\\n  init  \\n  help  Print this message\\n\\nOptions:\\n  -h, --help  Print help\\n' ;;
"auth --help") printf 'Usage: axiom auth [OPTIONS] <COMMAND>\\n\\nCommands:\\n  users   List and ban users\\n  status  Show whether authentication is\\n          enabled and ready\\n  help    Print this message\\n\\nOptions:\\n      --environment <ENVIRONMENT>  Environment\\n' ;;
"auth users --help") printf 'Usage: axiom auth users <COMMAND>\\n\\nCommands:\\n  list  List users\\n  ban   Ban a user\\n\\nOptions:\\n  -h, --help  Print help\\n' ;;
*) printf 'Usage: axiom leaf\\n\\nOptions:\\n  -h, --help  Print help\\n' ;;
esac
`;

function fixture(pages) {
  const dir = mkdtempSync(path.join(tmpdir(), 'docs-vs-binary-'));
  const bin = path.join(dir, 'axiom');
  writeFileSync(bin, fakeAxiom);
  chmodSync(bin, 0o755);
  const docs = path.join(dir, 'docs');
  mkdirSync(docs);
  for (const [name, text] of Object.entries(pages)) writeFileSync(path.join(docs, name), text);
  return { dir, bin, docs };
}

function run(pages) {
  const { dir, bin, docs } = fixture(pages);
  try {
    const result = spawnSync('python3', ['-I', script, '--axiom', bin, '--docs', docs, '--json'], { encoding: 'utf8' });
    return { status: result.status, report: result.status === 2 ? null : JSON.parse(result.stdout), stderr: result.stderr };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test('reports commands that no code block or inline code shows', () => {
  const { status, report } = run({
    'a.mdx': [
      'Run `axiom auth --environment production users list` to list users.',
      'The axiom auth status command is only named in prose here.',
      'An unbalanced ` backtick must not make the next paragraph code.',
      '',
      'Prose again: axiom auth status` and more.',
      '```bash title="Terminal"',
      '# axiom auth users ban is only a comment',
      'axiom init \\',
      '  --module axiom-fastapi',
      'axiom nonsense here',
      '```',
    ].join('\n'),
  });
  assert.equal(status, 1);
  assert.equal(report.binary, 'axiom 9.9.9');
  // init, auth, auth users, auth users list, auth users ban, auth status; `help` is skipped.
  assert.equal(report.commands, 6);
  assert.deepEqual(report.undocumented, ['auth status', 'auth users ban']);
  assert.deepEqual(report.docs_words_not_in_binary, { nonsense: ['a.mdx'] });
});

test('exits 0 when every command is documented', () => {
  const { status, report } = run({
    'a.mdx': '```text title="Usage"\naxiom auth status\naxiom auth users ban <USER>\n```\n',
    'b.md': 'See `axiom auth users list` and `axiom init`.',
  });
  assert.equal(status, 0);
  assert.deepEqual(report.undocumented, []);
});

test('fails with status 2 when the binary cannot run', () => {
  const result = spawnSync('python3', ['-I', script, '--axiom', '/nonexistent/axiom'], { encoding: 'utf8' });
  assert.equal(result.status, 2);
  assert.match(result.stderr, /docs-vs-binary/);
});


test('reads explicitly scoped suffix tables and skips positional placeholders', () => {
  const { status, report } = run({
    'a.mdx': [
      'Each row starts with `axiom auth`.', '',
      '| Command suffix | Description |', '| --- | --- |',
      '| `users USER list`, `users USER ban` | Users |', '',
      '| Command following `axiom auth` | Result |', '| --- | --- |',
      '| `status` | Status |', '', 'Run `axiom init`.',
    ].join('\n'),
  });
  assert.equal(status, 0);
  assert.deepEqual(report.undocumented, []);
});

test('does not infer suffixes from unrelated tables or previous sections', () => {
  const { report } = run({
    'a.mdx': [
      'Each row starts with `axiom auth`.', '',
      '| Command suffix | Result |', '| --- | --- |', '| `status` | Status |', '',
      '## Other', '', '| Command suffix | Result |', '| --- | --- |',
      '| `users ban` | Unscoped |', '',
      '| Option | Description |', '| --- | --- |', '| `users list` | Not commands |',
    ].join('\n'),
  });
  assert.deepEqual(report.undocumented, ['auth users', 'auth users ban', 'auth users list', 'init']);
});

// ---------------------------------------------------------------------------
// Infrastructure reference pages: error codes, support matrix, fidelity and
// schemas are generated or checked from the binary's registries and the
// committed snapshots in generated/infrastructure/.

import { existsSync, readdirSync, readFileSync } from 'node:fs';
import * as codes from '../gen-infra-codes.mjs';
import * as matrix from '../gen-infra-matrix.mjs';
import * as schemas from '../gen-infra-schemas.mjs';

const workspace = path.resolve(codes.docsRoot, '..', '..');
const readText = (file) => readFileSync(file, 'utf8');
const codesExport = () => codes.parseExport(readText(codes.snapshotPath));

test('every registry code has a row on the error-codes page and the page names no unknown code', () => {
  const result = codes.comparePage(codesExport(), readText(codes.pagePath));
  assert.deepEqual(result.missing, []);
  assert.deepEqual(result.unknown, []);
});

test('removing a required code from the error-codes page fails the check', () => {
  const exported = codesExport();
  const required = exported.registries.find((registry) => registry.required);
  const victim = required.codes[0];
  const page = readText(codes.pagePath);
  const without = page.split('\n').filter((line) => !line.startsWith(`| \`${victim}\` |`)).join('\n');
  assert.notEqual(without, page);
  const result = codes.comparePage(exported, without);
  assert.deepEqual(result.missing.map((m) => m.code), [victim]);
});

test('adding a code the binary does not know to the error-codes page fails the check', () => {
  const page = `${readText(codes.pagePath)}\n| \`AIN998\` | Invented | error | None. |\n| \`AXINFRA_NOT_A_CODE\` | Invented | None. |\n`;
  const result = codes.comparePage(codesExport(), page);
  assert.deepEqual(result.unknown, ['AIN998', 'AXINFRA_NOT_A_CODE']);
});

test('a first cell naming several codes documents each of them', () => {
  const { documented } = codes.pageCodes('| `AIN340`, `AIN341` | Both | error | Fix. |\n');
  assert.deepEqual([...documented], ['AIN340', 'AIN341']);
});

test('the codes snapshot matches the binary when AXIOM_BIN is set', { skip: !process.env.AXIOM_BIN && 'set AXIOM_BIN to an axiom build' }, () => {
  const output = spawnSync(process.env.AXIOM_BIN, ['__codes', '--json'], { encoding: 'utf8' });
  assert.equal(output.status, 0, output.stderr);
  assert.equal(codes.canonicalExport(codes.parseExport(output.stdout)), readText(codes.snapshotPath));
});

test('the generated support-matrix rows and the fidelity page equal the committed pages', () => {
  const snapshot = JSON.parse(readText(matrix.snapshotPath));
  const page = readText(matrix.matrixPath);
  assert.equal(matrix.replaceBlock(page, matrix.renderMatrix(snapshot)), page);
  assert.equal(matrix.renderFidelity(snapshot), readText(matrix.fidelityPath));
  for (const line of page.split('\n').filter((l) => /^\| (AWS|Google Cloud) \| `/.test(l))) {
    assert.match(line, /\| Experimental \|$/, line);
  }
});

const reportsDir = path.join(workspace, 'axiom-infra', 'crates', 'infra-conformance', 'reports');
test('the conformance snapshot matches the engine reports', { skip: !existsSync(reportsDir) && 'no sibling axiom-infra checkout' }, () => {
  const fresh = `${JSON.stringify(matrix.snapshotFromReports(matrix.readReports(reportsDir)), null, 2)}\n`;
  assert.equal(fresh, readText(matrix.snapshotPath));
});

test('matrix and fidelity text never name the emulator product or carry endpoints', () => {
  for (const file of [matrix.snapshotPath, matrix.fidelityPath, matrix.matrixPath]) {
    const text = readText(file);
    assert.doesNotMatch(text, /floci/i, file);
    assert.doesNotMatch(text, /127\.0\.0\.1|localhost:\d/, file);
  }
});

test('the schema page equals its rendering and lists every schema file', () => {
  const snapshot = JSON.parse(readText(schemas.snapshotPath));
  const page = readText(schemas.pagePath);
  assert.equal(schemas.renderPage(snapshot), page);
  assert.ok(snapshot.schemas.length >= 5);
  for (const schema of snapshot.schemas) assert.ok(page.includes(`## \`${schema.file}\``), schema.file);
  assert.ok(page.includes(snapshot.seed.format));
});

const libDir = path.join(workspace, 'axiom-lib');
test('the schema snapshot lists every infrastructure schema file of the library', { skip: !existsSync(path.join(libDir, 'schemas')) && 'no sibling axiom-lib checkout' }, () => {
  const files = readdirSync(path.join(libDir, 'schemas')).filter((name) => schemas.SCHEMA_FILE.test(name)).sort();
  const snapshot = JSON.parse(readText(schemas.snapshotPath));
  assert.deepEqual(snapshot.schemas.map((s) => s.file), files);
  assert.equal(`${JSON.stringify(schemas.snapshotFromLib(libDir), null, 2)}\n`, readText(schemas.snapshotPath));
});
