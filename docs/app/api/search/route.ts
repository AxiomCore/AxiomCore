import { source } from '@/lib/source';
import { createFromSource } from 'fumadocs-core/search/server';

export const dynamic = 'force-static';

// The static export ships this whole Orama database as one file, and
// Cloudflare Pages rejects files over 25 MiB. Keep only what the client uses:
// - The search dialog queries `content`, filters on `tags`, groups by
//   `page_id` (Orama requires a group-by property in the schema), and reads
//   `url`, `type` and `breadcrumbs` from the stored documents. Stored
//   documents keep every field; only the schema properties are indexed.
// - Results are ranked by relevance and never sorted by a property, so the
//   sort index (a second copy of every indexed string) is not built.
// fumadocs passes `schema` through to Orama's create() but leaves it out of
// its option type, hence the untyped variable. scripts/verify-static-export.mjs
// checks the exported index shape and the per-file size limit, so a fumadocs
// upgrade that stops honoring either option fails the build.
const searchOptions = {
  // https://docs.orama.com/docs/orama-js/supported-languages
  language: 'english',
  schema: {
    content: 'string',
    page_id: 'string',
    tags: 'enum[]',
    embeddings: 'vector[512]',
  },
  sort: { enabled: false },
} as const;

export const { staticGET: GET } = createFromSource(source, searchOptions);
