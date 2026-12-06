import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative, resolve } from 'node:path';
import { createCloudflareHeaders } from '../lib/deployment-policy.mjs';
import { legacyRedirects, legacyReaderRedirects } from '../lib/legacy-redirects.mjs';

import { toReaderMarkdown } from '../lib/content-model.mjs';

const docsRoot = resolve(import.meta.dirname, '..');
const outputRoot = join(docsRoot, 'out');

function requireFile(path) {
  if (!existsSync(path) || !statSync(path).isFile()) throw new Error(`Static export is missing ${path}`);
  return readFileSync(path, 'utf8');
}

function hasExportedPath(path) {
  const relative = path === '/' ? 'index.html' : path.slice(1);
  return [
    join(outputRoot, relative),
    join(outputRoot, `${relative}.html`),
    join(outputRoot, relative, 'index.html'),
  ].some((candidate) => existsSync(candidate));
}

requireFile(join(outputRoot, 'index.html'));
for (const path of [
  '/api/search',
  '/api/health',
  '/version.json',
  '/llms.txt',
  '/llms-full.txt',
  '/sitemap.xml',
  '/robots.txt',
  '/.well-known/security.txt',
  '/docs/reference/versioning-and-deprecation.mdx',
  '/semantic-service/schemas/index.json',
  '/semantic-service/schemas/operations/node.find.request.json',
  '/semantic-service/skill/SKILL.md',
  '/semantic-service/skill/references/operations.md',
]) {
  if (!hasExportedPath(path)) throw new Error(`Static export is missing route output for ${path}`);
}

const headers = requireFile(join(outputRoot, '_headers'));
for (const required of [
  'Content-Security-Policy:',
  "default-src 'self'",
  'X-Frame-Options: DENY',
  '/api/health',
  'Content-Type: application/json; charset=utf-8',
  'Cache-Control: no-store',
  '/api/search',
  '/semantic-service/schemas/*',
  '/semantic-service/skill/*',
]) {
  if (!headers.includes(required)) throw new Error(`Cloudflare _headers is missing ${required}`);
}
if (headers !== createCloudflareHeaders()) throw new Error('Cloudflare _headers differs from the deployment policy');

const redirects = requireFile(join(outputRoot, '_redirects'));
for (const redirect of legacyRedirects) {
  for (const source of [redirect.source, `${redirect.source}/`]) {
    const expected = `${source} ${redirect.destination}/ ${redirect.permanent ? 301 : 302}`;
    if (!redirects.split('\n').includes(expected)) throw new Error(`Missing redirect: ${expected}`);
  }
}
for (const redirect of legacyReaderRedirects) {
  const expected = `${redirect.source} ${redirect.destination} 301`;
  if (!redirects.split('\n').includes(expected)) throw new Error(`Missing reader redirect: ${expected}`);
}

const contentRoot = join(docsRoot, 'content', 'docs');
const files = readdirSync(contentRoot, { recursive: true }).filter((file) => file.endsWith('.mdx'));
const legacyAnchors = JSON.parse(readFileSync(join(docsRoot, 'lib', 'legacy-heading-anchors.json'), 'utf8'));
for (const [route, anchors] of Object.entries(legacyAnchors)) {
  const html = requireFile(join(outputRoot, route === '/' ? 'index.html' : route.slice(1) + '/index.html'));
  for (const anchor of anchors) {
    if (!html.includes(`id="${anchor}"`)) throw new Error(`Static compatibility anchor missing: ${route}#${anchor}`);
  }
}
const agents = JSON.parse(requireFile(join(outputRoot, 'agents.json')));
if (agents.pageCount !== files.length || agents.pages.length !== files.length) throw new Error('Static agent index is incomplete');
for (const file of files) {
  const slug = file.replace(/\.mdx$/, '').replace(/\/index$/, '');
  const canonical = `https://docs.axiomcore.dev/${slug === 'index' ? '' : slug + '/'}`;
  const expected = toReaderMarkdown(readFileSync(join(contentRoot, file), 'utf8'), { canonical });
  const reader = requireFile(join(outputRoot, 'docs', `${slug}.mdx`));
  if (reader !== expected) throw new Error(`Static reader lost source semantics: ${file}`);
  if (!agents.pages.some((page) => page.url === canonical)) throw new Error(`Agent index omits ${canonical}`);
}
// app/api/search/route.ts indexes only the properties the search client queries
// and skips the sort index; both keep the file under the Cloudflare limit.
const searchIndex = JSON.parse(requireFile(join(outputRoot, 'api', 'search')));
const indexedProperties = [...searchIndex.index?.searchableProperties ?? []].sort().join(',');
if (indexedProperties !== 'content,embeddings,page_id,tags') {
  throw new Error(`Static search index has unexpected indexed properties: ${indexedProperties}`);
}
if (searchIndex.sorting?.enabled !== false) throw new Error('Static search index still contains a sort index');
if (!(searchIndex.docs?.count > 0)) throw new Error('Static search index has no documents');

// Cloudflare Pages rejects any asset over 25 MiB, and the release plane checks
// the same bound. Fail here first, and warn early while there is room to act.
const cloudflareFileLimit = 25 * 1024 * 1024;
const fileSizeWarning = 20 * 1024 * 1024;
const outputSizes = readdirSync(outputRoot, { recursive: true })
  .map((file) => join(outputRoot, file))
  .filter((path) => statSync(path).isFile())
  .map((path) => ({ path: relative(outputRoot, path), size: statSync(path).size }))
  .sort((a, b) => b.size - a.size);
const formatMiB = (size) => `${(size / 1024 / 1024).toFixed(2)} MiB`;
const oversized = outputSizes.filter((file) => file.size > cloudflareFileLimit);
if (oversized.length > 0) {
  throw new Error(`Static export files exceed the Cloudflare Pages 25 MiB limit: ${oversized.map((file) => `${file.path} (${formatMiB(file.size)})`).join(', ')}`);
}
for (const file of outputSizes.filter((entry) => entry.size > fileSizeWarning)) {
  console.warn(`Warning: ${file.path} is ${formatMiB(file.size)}, close to the Cloudflare Pages 25 MiB limit.`);
}
const largest = outputSizes[0];

console.log(`Cloudflare static export verified: routes, headers, ${legacyRedirects.length} human redirects, ${legacyReaderRedirects.length} reader redirects, and ${files.length} complete Markdown readers; largest file ${largest.path} (${formatMiB(largest.size)}).`);
