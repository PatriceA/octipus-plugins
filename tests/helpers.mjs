// Shared by the integration tests.
import { spawnSync } from 'node:child_process';
import { readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const REPO_ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');

/** Run the store tool (tools/store; $STORE_BIN when set, else through cargo); throws with its stderr. */
export function store(args) {
  const [exe, pre] = process.env.STORE_BIN
    ? [process.env.STORE_BIN, []]
    : ['cargo', ['run', '--quiet', '--locked', '--manifest-path', join(REPO_ROOT, 'tools', 'store', 'Cargo.toml'), '--']];
  const r = spawnSync(exe, [...pre, ...args], { cwd: REPO_ROOT, encoding: 'utf8' });
  if (r.status !== 0) throw new Error(`store ${args[0]} failed:\n${r.stdout}\n${r.stderr}`);
  return r.stdout;
}

/** Write the index v2 the store builds from `records` ({ published, sources, revoked, generatedAt, expires }) to `indexFile`. */
export function writeIndex(records, indexFile) {
  const recordsFile = `${indexFile}.records.json`;
  writeFileSync(recordsFile, JSON.stringify(records));
  store(['site-data', '--records', recordsFile, '--index', indexFile, '--out', `${indexFile}.site-data.json`]);
}

/** Build the site from `indexFile` (or none: an empty marketplace) into `out`, with the store's site data. */
export function buildSite(out, indexFile, statsFile) {
  const env = { ...process.env, SITE_OUT: out, ASTRO_TELEMETRY_DISABLED: '1' };
  delete env.MARKETPLACE_STATS;
  delete env.MARKETPLACE_INDEX;
  delete env.MARKETPLACE_SITE_DATA;
  if (indexFile) {
    const data = `${out}.site-data.json`;
    store(['site-data', '--index', indexFile, ...(statsFile ? ['--stats', statsFile] : []), '--out', data]);
    env.MARKETPLACE_INDEX = indexFile;
    env.MARKETPLACE_SITE_DATA = data;
  }
  const r = spawnSync(process.execPath, [join(REPO_ROOT, 'node_modules', 'astro', 'bin', 'astro.mjs'), 'build', '--root', join(REPO_ROOT, 'site'), '--silent'], { cwd: REPO_ROOT, env, encoding: 'utf8' });
  if (r.status !== 0) throw new Error(`site build failed:\n${r.stdout}\n${r.stderr}`);
}

/** Every HTML file under `dir`, as [path, text]. */
export function htmlPages(dir) {
  return readdirSync(dir, { recursive: true, withFileTypes: true })
    .filter((e) => e.isFile() && e.name.endsWith('.html'))
    .map((e) => { const p = join(e.parentPath, e.name); return [p, readFileSync(p, 'utf8')]; });
}

/** What no page may contain: external scripts, analytics, cookies. */
export function assertCleanPages(assert, dir) {
  const pages = htmlPages(dir);
  assert.ok(pages.length > 0);
  for (const [p, html] of pages) {
    assert.doesNotMatch(html, /<script[^>]+src=["']?https?:/i, `${p}: an external script`);
    assert.doesNotMatch(html, /<script[^>]+src=["']?\/\//i, `${p}: an external script`);
    assert.doesNotMatch(html, /document\.cookie|google-analytics|googletagmanager|plausible|gtag\(/i, `${p}: tracking`);
    assert.doesNotMatch(html, /style="/, `${p}: an inline style attribute (blocked by the CSP)`);
    for (const m of html.matchAll(/<img[^>]+src="([^"]+)"/g)) assert.ok(m[1].startsWith('/') && !m[1].startsWith('//'), `${p}: a remote image ${m[1]}`);
  }
}
