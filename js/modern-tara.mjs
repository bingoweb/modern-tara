// modern-tara's Node driver: lints the temp copy with ESLint or stylelint
// through their APIs and prints one JSON object. Reads only the job file,
// the copy and (for type information) the repository's node_modules.
//
//   node modern-tara.mjs <job.json>

import fs from 'node:fs';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const job = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
const notes = [];
const warnings = [];
// Touched files the tool could not lint: { file, reason }.
const unscanned = [];
// Per file: what the driver resolved (browserslist, tsconfig), for the report's pins.
const pins = {};
const pinOf = (file) => (pins[file] ??= {});

// Only the job decides the browserslist environment and config.
for (const k of ['BROWSERSLIST', 'BROWSERSLIST_CONFIG', 'BROWSERSLIST_ENV', 'BROWSERSLIST_STATS', 'BROWSERSLIST_DANGEROUS_EXTEND']) delete process.env[k];

// The rule ids a config turns on (anything but 'off').
function enabledRules(config, into) {
  for (const entry of config) {
    for (const [id, level] of Object.entries(entry.rules ?? {})) {
      if ((Array.isArray(level) ? level[0] : level) !== 'off') into.add(id);
    }
  }
  return into;
}

const version = (pkg) => {
  try {
    // Read directly: some packages do not export ./package.json.
    return JSON.parse(fs.readFileSync(new URL(`./node_modules/${pkg}/package.json`, import.meta.url), 'utf8')).version;
  } catch {
    return '?';
  }
};

const norm = (p) => p.replaceAll('\\', '/');
const ext = (p) => /\.([^./]+)$/.exec(p)?.[1]?.toLowerCase() ?? '';
const isFile = (p) => {
  try {
    return fs.statSync(p).isFile();
  } catch {
    return false;
  }
};
// ESLint/stylelint ranges are UTF-16; Rust patches use UTF-8 byte offsets.
const nativeEdit = (code, fix) => fix ? [{ start: Buffer.byteLength(code.slice(0, fix.range[0])), end: Buffer.byteLength(code.slice(0, fix.range[1])), text: fix.text }] : [];

/**
 * What ESLint's prefer-template writes for `old`, without the spaces it carries
 * over from around each `+` (`${  id  }`). As it is where it does not parse.
 */
function tidyTemplates(text, old) {
  // Loaded here, for a patch with such a fix, and not for every run.
  const compiler = require('typescript');
  const head = 'async function* f() { return ';
  const file = compiler.createSourceFile('t.tsx', `${head}${text}; }`, compiler.ScriptTarget.Latest, false, compiler.ScriptKind.TSX);
  if (file.parseDiagnostics.length > 0) return text;
  const gaps = [];
  const visit = (node) => {
    if (compiler.isBinaryExpression(node)) {
      visit(node.left);
      visit(node.right);
    } else if (compiler.isTemplateExpression(node) && !old.includes(node.getText(file))) {
      for (const { expression, literal } of node.templateSpans) {
        gaps.push([expression.pos, expression.getStart(file)], [expression.end, literal.getStart(file)]);
      }
    }
  };
  const written = file.statements[0]?.body?.statements[0]?.expression;
  if (written) visit(written);
  let out = text;
  for (const [from, to] of gaps.toReversed()) {
    if (/^\s+$/.test(file.text.slice(from, to))) out = out.slice(0, from - head.length) + out.slice(to - head.length);
  }
  return out;
}

const inCopy = (rel) => `${norm(job.root).replace(/\/+$/, '')}/${rel}`;

function relative(root, filePath) {
  const r = norm(root).replace(/\/+$/, '');
  const f = norm(filePath);
  return f.toLowerCase().startsWith(`${r.toLowerCase()}/`) ? f.slice(r.length + 1) : f;
}

// TypeScript resolves packages by walking up to node_modules. The copy has
// none, so lookups under <copy>/**/node_modules read the repository's instead.
function overlayNodeModules(ts, root, repo) {
  if (!ts?.sys || !repo) return;
  const rootN = norm(root).replace(/\/+$/, '');
  const rootL = `${rootN.toLowerCase()}/`;
  const repoN = norm(repo).replace(/\/+$/, '');
  const map = (p) => {
    if (typeof p !== 'string') return p;
    const n = norm(p);
    if (!n.toLowerCase().startsWith(rootL)) return p;
    const rest = n.slice(rootN.length);
    return /\/node_modules(\/|$)/.test(rest) ? repoN + rest : p;
  };
  for (const fn of ['fileExists', 'readFile', 'directoryExists', 'getDirectories', 'realpath', 'getFileSize', 'getModifiedTime', 'readDirectory']) {
    const original = ts.sys[fn];
    if (typeof original === 'function') ts.sys[fn] = (p, ...rest) => original.call(ts.sys, map(p), ...rest);
  }
}

// ---------- browserslist ----------

const BROWSERSLIST_ENV = 'production';
const browserslistConfigs = new Map();

// The nearest browserslist config at or above `rel` inside the copy: a
// `browserslist` or `.browserslistrc` file, or a package.json `browserslist`
// key. browserslist's own search would go on above the copy, so it is not used;
// its parser and query resolution are.
function browserslistConfig(browserslist, rel) {
  const parts = rel.split('/').slice(0, -1);
  for (let i = parts.length; i >= 0; i--) {
    const dir = parts.slice(0, i).join('/');
    if (browserslistConfigs.has(dir)) {
      const hit = browserslistConfigs.get(dir);
      if (hit) return hit;
      continue;
    }
    const at = (name) => (dir ? `${dir}/${name}` : name);
    const found = [];
    for (const name of ['browserslist', '.browserslistrc']) {
      if (isFile(inCopy(at(name)))) found.push({ file: at(name), config: browserslist.parseConfig(fs.readFileSync(inCopy(at(name)), 'utf8')) });
    }
    if (isFile(inCopy(at('package.json')))) {
      let pkg;
      try {
        pkg = JSON.parse(fs.readFileSync(inCopy(at('package.json')), 'utf8').replace(/^\uFEFF/, ''));
      } catch {
        pkg = undefined;
      }
      if (pkg?.browserslist !== undefined) found.push({ file: at('package.json'), config: pkg.browserslist });
    }
    if (found.length > 1) throw new Error(`${found.map((f) => f.file).join(' and ')} both hold a browserslist config`);
    browserslistConfigs.set(dir, found[0] ?? null);
    if (found[0]) return found[0];
  }
  return null;
}

/** The browserslist targets of a file: `null` without a config, else `{ config, env, queries, targets }` or `{ config, error }`. */
function browsersFor(browserslist, rel) {
  let found;
  try {
    found = browserslistConfig(browserslist, rel);
  } catch (e) {
    return { config: null, error: e.message };
  }
  if (!found) return null;
  const sections = typeof found.config === 'object' && !Array.isArray(found.config) ? found.config : { defaults: found.config };
  const picked = sections[BROWSERSLIST_ENV] ?? sections.defaults;
  const queries = picked === undefined ? ['defaults'] : [picked].flat().flatMap((q) => String(q).split(',')).map((q) => q.trim()).filter(Boolean);
  try {
    return { config: found.file, env: BROWSERSLIST_ENV, queries, targets: browserslist(queries, { path: inCopy(rel), env: BROWSERSLIST_ENV }) };
  } catch (e) {
    return { config: found.file, env: BROWSERSLIST_ENV, queries, error: e.message };
  }
}

/** stylelint-plugin-use-baseline's `available` from browserslist queries: `baseline widely|newly|<year>`, else "widely". */
function baselineAvailable(queries = []) {
  for (const q of queries) {
    const m = /^baseline\s+(newly|widely|\d{4})\b/i.exec(q.trim());
    if (m) return /^\d/.test(m[1]) ? Number(m[1]) : m[1].toLowerCase();
  }
  return 'widely';
}

// web-features (per BCD key: the first version of each core browser) and
// baseline-browser-mapping (the engine version of downstream browsers), loaded
// only when a file has targets.
let supportData;
async function support() {
  if (!supportData) {
    const { features } = await import('web-features');
    const keys = new Map();
    for (const f of Object.values(features)) {
      for (const [key, v] of Object.entries(f.status?.by_compat_key ?? {})) keys.set(key, v.support ?? {});
    }
    const { getAllVersions } = await import('baseline-browser-mapping');
    const engines = new Map();
    for (const v of getAllVersions({ includeDownstreamBrowsers: true, includeKaiOS: true, suppressWarnings: true })) {
      if (v.engine && v.engine_version) engines.set(`${v.browser} ${vkey(v.version)}`, v);
    }
    supportData = { keys, engines };
  }
  return supportData;
}

const CORE_BROWSERS = { chrome: 'chrome', and_chr: 'chrome_android', edge: 'edge', firefox: 'firefox', and_ff: 'firefox_android', safari: 'safari', ios_saf: 'safari_ios' };
const DOWNSTREAM = { samsung: 'samsunginternet_android', opera: 'opera', op_mob: 'opera_android', android: 'webview_android', and_uc: 'uc_android', and_qq: 'qq_android', kaios: 'kai_os' };
const ENGINE_BROWSER = { Blink: 'chrome', Gecko: 'firefox' };

// Versions as browserslist and web-features write them: `15.4`, `15.2-15.3`
// (its lowest), `TP` (newest), `\u2264 18` (18).
const vparts = (v) => (/^tp$/i.test(v) ? [Infinity] : String(v).replace(/^\u2264/, '').split('-')[0].split('.').map(Number));
function vkey(v) {
  const p = vparts(v);
  while (p.length > 1 && p.at(-1) === 0) p.pop();
  return p.join('.');
}
function atLeast(have, need) {
  const a = vparts(have);
  const b = vparts(need);
  for (let i = 0; i < Math.max(a.length, b.length); i++) {
    const x = a[i] ?? 0;
    const y = b[i] ?? 0;
    if (Number.isNaN(x) || Number.isNaN(y)) return false;
    if (x !== y) return x > y;
  }
  return true;
}

// Targets no feature data covers (Opera Mini, IE, ...): left out of every
// floor and named once in the run's notes, so they never decide a verdict.
const unevaluated = new Set();
function unevaluatedNote() {
  if (unevaluated.size > 0) notes.push(`browserslist: no feature data, not evaluated: ${[...unevaluated].toSorted().join(', ')}`);
}

/**
 * The targets that lack what a finding suggests: every BCD key in `keys` must
 * be supported (web-features `by_compat_key`); a `node` target needs
 * `nodeMin`. A target neither web-features nor baseline-browser-mapping
 * covers is not evaluated (see `unevaluated`); the others form the floor.
 */
async function lacking(targets, keys, nodeMin) {
  const missing = [];
  const need = new Set();
  if (keys.length === 0 && !nodeMin) return { missing, need: [] };
  const data = keys.length > 0 ? await support() : null;
  for (const target of targets) {
    const [name, ver] = target.split(' ');
    if (name === 'node') {
      if (nodeMin && !atLeast(ver, nodeMin)) {
        missing.push(target);
        need.add(`node ${nodeMin}`);
      } else if (!nodeMin) {
        unevaluated.add(target);
      }
      continue;
    }
    if (!data) continue;
    let browser = CORE_BROWSERS[name];
    let have = ver;
    let engine = null;
    if (!browser) {
      // A downstream browser has what its engine's browser has (Samsung Internet 20 is Blink 106).
      const down = DOWNSTREAM[name] && data.engines.get(`${DOWNSTREAM[name]} ${vkey(ver)}`);
      browser = down && ENGINE_BROWSER[down.engine];
      have = down?.engine_version;
      engine = down?.engine;
    }
    if (!browser) {
      unevaluated.add(target);
      continue;
    }
    let first = null;
    let unsupported = false;
    for (const key of keys) {
      const since = data.keys.get(key)?.[browser];
      if (since === undefined) {
        unsupported = true;
        break;
      }
      if (!atLeast(have, since) && (first === null || atLeast(since, first))) first = since;
    }
    if (unsupported) {
      missing.push(target);
      need.add(`${name}: not supported`);
    } else if (first !== null) {
      const v = first.replace(/^\u2264/, '');
      missing.push(target);
      need.add(engine ? `${name} with ${engine} ${v}` : `${name} ${v}`);
    }
  }
  return { missing, need: [...need] };
}

/** Warns once about BCD keys web-features does not know (a table error, never silent). */
async function checkKeys(keys) {
  const data = await support();
  const unknown = [...new Set(keys)].filter((k) => !data.keys.has(k));
  if (unknown.length > 0) warnings.push(`web-features has no support data for ${unknown.join(', ')}: findings that need them are treated as unsupported`);
}

// ---------- TypeScript ----------

const parsedConfigs = new Map();
/** One tsconfig (extends included): `options`, `errors`, the `files` it takes (lower-case absolute paths) and its `references` (copy-relative). */
function parsedTsconfig(ts, rel) {
  if (!parsedConfigs.has(rel)) {
    const diags = [];
    const host = { ...ts.sys, onUnRecoverableConfigFileDiagnostic: (d) => diags.push(d) };
    // Component files count as inputs, so `include: ["src/**/*.vue"]` takes them.
    const components = ['.vue', '.svelte', '.astro'].map((extension) => ({ extension, isMixedContent: true, scriptKind: ts.ScriptKind.Deferred }));
    let parsed;
    try {
      parsed = ts.getParsedCommandLineOfConfigFile(inCopy(rel), {}, host, undefined, undefined, components);
    } catch (e) {
      diags.push({ messageText: e.message, category: ts.DiagnosticCategory.Error });
    }
    // 18003: no inputs matched `include`; the options are still right.
    const errors = [...diags, ...(parsed?.errors ?? [])]
      .filter((d) => d.category === ts.DiagnosticCategory.Error && d.code !== 18003)
      .map((d) => ts.flattenDiagnosticMessageText(d.messageText, ' '));
    const files = new Set((parsed?.fileNames ?? []).map((f) => norm(f).toLowerCase()));
    const references = (parsed?.projectReferences ?? []).map((r) => relative(job.root, norm(ts.resolveProjectReferencePath(r))));
    parsedConfigs.set(rel, { options: parsed?.options, errors, files, references });
  }
  return parsedConfigs.get(rel);
}

/**
 * The tsconfig that compiles `entry`: its nearest one, or when that does not
 * take the file (a solution config, `files: []` with `references`, as
 * create-vite writes), the first referenced one that does, breadth first.
 * A referenced config that does not resolve stands in when none takes the
 * file, so its error is reported rather than the solution config's options.
 */
function tsconfigFor(ts, entry) {
  const want = norm(inCopy(entry.path)).toLowerCase();
  const nearest = parsedTsconfig(ts, entry.tsconfig);
  if (nearest.files.has(want) || nearest.references.length === 0) return entry.tsconfig;
  const seen = new Set([entry.tsconfig.toLowerCase()]);
  const queue = [...nearest.references];
  let broken = null;
  while (queue.length > 0) {
    const rel = queue.shift();
    // A reference outside the copy stays an absolute path: nothing to read there.
    if (seen.has(rel.toLowerCase()) || /^([a-z]:)?\//i.test(rel)) continue;
    seen.add(rel.toLowerCase());
    const config = parsedTsconfig(ts, rel);
    if (config.files.has(want)) return rel;
    if (config.errors.length > 0 || !config.options) broken ??= rel;
    queue.push(...config.references);
  }
  return broken ?? entry.tsconfig;
}

const YEAR_MAX = 9999;
function libFileYear(name) {
  if (name === 'lib.d.ts') return 5;
  const m = /^lib\.(es\d+|esnext|es6)(?:\.full)?\.d\.ts$/i.exec(name);
  if (!m) return null;
  const v = m[1].toLowerCase();
  if (v === 'esnext') return YEAR_MAX;
  if (v === 'es6') return 2015;
  return Number(v.slice(2));
}

const TLA_MODULES = ['ES2022', 'ESNext', 'System', 'Node16', 'Node18', 'Node20', 'NodeNext', 'Preserve'];
const IMPORT_META_MODULES = ['ES2020', ...TLA_MODULES];

/**
 * What tsc makes of one file under its tsconfig ({@link tsconfigFor}, extends included):
 * target, lib (the ES year its declarations reach), module kind, whether the
 * output is CommonJS, and whether top-level await / import.meta compile.
 */
function tsInfo(ts, entry) {
  const tsconfig = tsconfigFor(ts, entry);
  const { options, errors } = parsedTsconfig(ts, tsconfig);
  if (!options || errors.length > 0) return { config: tsconfig, error: errors.join('; ') || 'not parsed' };
  const T = ts.ScriptTarget;
  const target = ts.getEmitScriptTarget(options);
  const targetYear = target >= T.ESNext ? YEAR_MAX : target === T.ES3 ? 3 : target === T.ES5 ? 5 : 2015 + (target - T.ES2015);
  const targetName = targetYear === YEAR_MAX ? 'ESNext' : `ES${targetYear}`;
  const libExplicit = Array.isArray(options.lib);
  const libs = libExplicit ? options.lib : [ts.getDefaultLibFileName(options)];
  const years = libs.map(libFileYear).filter((y) => y !== null);
  const libYear = years.length > 0 ? Math.max(...years) : 0;
  const moduleKind = ts.getEmitModuleKind(options);
  const M = ts.ModuleKind;
  const moduleName = Object.keys(M).find((k) => M[k] === moduleKind && Number.isNaN(Number(k))) ?? String(moduleKind);
  const e = ext(entry.path);
  let cjs;
  if (e === 'cts' || e === 'cjs') cjs = true;
  else if (e === 'mts' || e === 'mjs') cjs = false;
  else if (entry.kind && !['js', 'ts'].includes(entry.kind)) cjs = false;
  else {
    const implied = ts.getImpliedNodeFormatForFile(inCopy(entry.path), undefined, ts.sys, options);
    cjs = implied === M.CommonJS || (implied === undefined && [M.CommonJS, M.AMD, M.UMD].includes(moduleKind));
  }
  const allowed = (list) => !cjs && list.some((k) => M[k] === moduleKind);
  return {
    config: tsconfig,
    target: targetName,
    targetYear,
    lib: libExplicit ? options.lib.map((l) => l.replace(/^lib\./, '').replace(/\.d\.ts$/, '')) : null,
    libYear,
    module: moduleName,
    cjs,
    topLevelAwait: allowed(TLA_MODULES) && targetYear >= 2017,
    importMeta: allowed(IMPORT_META_MODULES),
    allowJs: Boolean(options.allowJs),
    checkJs: Boolean(options.checkJs),
  };
}

/**
 * Whether an ESLint line:column of `code` lies in one of its client script
 * blocks (`scripts(code)`, each `{ from, to }`). Lines break where ESLint's
 * do: CR, LF, CRLF, U+2028, U+2029; columns count UTF-16 units from 1,
 * without a BOM (ESLint drops it).
 */
function clientSpans(withBom, scripts) {
  const code = withBom.replace(/^\uFEFF/, '');
  const spans = scripts(code).map((b) => [b.from, b.to]);
  if (spans.length === 0) return null;
  const starts = [0];
  // \p{Zl} and \p{Zp} are exactly U+2028 and U+2029.
  for (const m of code.matchAll(/\r\n|[\r\n\p{Zl}\p{Zp}]/gu)) starts.push(m.index + m[0].length);
  return (line, column) => {
    const offset = (starts[line - 1] ?? Infinity) + column - 1;
    return spans.some(([from, to]) => offset >= from && offset < to);
  };
}

const LONE_CR = /\r(?!\n)/g;
const STRICT_NULL = /strictNullChecks/;
const COMPONENT_KINDS = new Set(['vue', 'svelte', 'astro']);
const TS_SCRIPT = /<script\b[^>]*\blang\s*=\s*["']?(ts|tsx|typescript)\b/i;

async function runEslint() {
  // TypeScript only where a file has a tsconfig or goes to typescript-eslint
  // (loadFor imports this same instance), patched before anything reads files.
  const ts = job.files.some((f) => f.tsconfig || f.ts || COMPONENT_KINDS.has(f.kind)) ? require('typescript') : undefined;
  overlayNodeModules(ts, job.root, job.repo);
  const browserslist = require('browserslist');
  const { ESLint } = await import('eslint');
  const { astroScan, buildConfig, loadFor, ruleIds, NULLISH, SAFE_NAMESPACE, SAFE_NULLISH, FALSY_LEFT, NO_TYPES } = await import('./modern-tara.eslint.mjs');
  const parsers = await loadFor(job.files);
  const wanted = ruleIds();
  const results = [];
  const kinds = {};
  let strictNullNote = false;
  const rules = new Set();
  const seen = new Set();
  const commonjsClassic = new Set();
  const lostModules = new Set();
  let lostIn = 0;

  // TypeScript's view of each file and its browserslist targets, before linting:
  // a file tsc emits as CommonJS gets no module rules.
  for (const entry of job.files) {
    const pin = pinOf(entry.path);
    if (COMPONENT_KINDS.has(entry.kind)) {
      let code = '';
      try {
        code = fs.readFileSync(inCopy(entry.path), 'utf8');
      } catch {
        // Reported as not readable below (ESLint returns no result).
      }
      entry.scriptTs = entry.kind === 'astro' || TS_SCRIPT.test(code);
      if (entry.kind === 'astro') {
        // A `<script>` the scan could not read was not linted: never a clean file.
        const bare = code.charCodeAt(0) === 0xfeff ? code.slice(1) : code;
        const { blocks, unparsed, broken } = astroScan(bare, parsers.astro);
        entry.client = clientSpans(code, () => blocks);
        const lineAt = (offset) => bare.slice(0, offset).split(/\r\n|[\r\n\p{Zl}\p{Zp}]/u).length;
        if (broken) {
          unscanned.push({ file: entry.path, reason: `its template could not be read (line ${lineAt(broken.offset)}: ${broken.message}), so no <script> in it was linted` });
        }
        for (const u of unparsed) {
          unscanned.push({ file: entry.path, reason: `the <script> tag on line ${lineAt(u.offset)} could not be read (${u.reason}), so its code was not linted` });
        }
      }
      // vue-eslint-parser ends a line at LF alone, ESLint and modern-tara's
      // line mapping at a lone CR too. In the copy a lone CR becomes the LF
      // it means in both HTML and JavaScript (template literals included), so
      // the line numbers agree; offsets do not move.
      const lf = entry.kind === 'vue' ? code.replaceAll(LONE_CR, '\n') : code;
      if (lf !== code) fs.writeFileSync(inCopy(entry.path), lf);
    }
    const e = ext(entry.path);
    // `.cts` is CommonJS output whatever the tsconfig says. A `.js`/`.jsx` file
    // counts only when tsc compiles it (allowJs); `.cjs` stays plain CommonJS JS.
    entry.cjs = e === 'cts';
    if (entry.tsconfig) {
      const info = tsInfo(ts, entry);
      const compiled = entry.ts || (info.allowJs && (e === 'js' || e === 'jsx'));
      info.checked = Boolean(entry.ts || entry.scriptTs || (info.allowJs && info.checkJs));
      pin.ts = info;
      entry.cjs ||= Boolean(compiled && info.cjs);
    }
    pin.browserslist = browsersFor(browserslist, entry.path);
  }

  let files = job.files;
  for (let attempt = 0; attempt < 2 && files.length > 0; attempt++) {
    const config = buildConfig(job.root, files, parsers);
    enabledRules(config, rules);
    for (const id of rules) if (id.startsWith(`${SAFE_NAMESPACE}/`)) rules.delete(id);
    const eslint = new ESLint({
      cwd: job.root,
      overrideConfigFile: true,
      overrideConfig: config,
      cache: false,
      // ESLint ignores node_modules/ and .git/ even with `ignore: false`; these
      // patterns lift that, and a file it still ignores is reported unscanned.
      ignore: true,
      ignorePatterns: ['!**/node_modules/', '!.git/'],
      errorOnUnmatchedPattern: false,
      warnIgnored: true,
    });
    const linted = await eslint.lintFiles(files.map((f) => f.path));
    const retry = [];
    for (const r of linted) {
      const file = relative(job.root, r.filePath);
      const entry = files.find((f) => f.path.toLowerCase() === file.toLowerCase());
      if (entry) seen.add(entry.path);
      const unparsed = (reason) => {
        notes.push(`${file}: ${reason}`);
        unscanned.push({ file, reason });
      };
      const ignored = r.messages.find((m) => m.ruleId === null && !m.fatal && m.message.startsWith('File ignored'));
      if (ignored) {
        unscanned.push({ file, reason: `ESLint did not lint it: ${ignored.message}` });
        continue;
      }
      const fatal = r.messages.find((m) => m.fatal);
      if (fatal) {
        if (attempt === 0 && entry && COMPONENT_KINDS.has(entry.kind)) {
          unparsed(`not parsed: ${fatal.message}`);
        } else if (attempt === 0 && entry && !entry.ts && entry.sourceType === 'script') {
          // Said to be a classic script but it is not one: lint it as the ES module it is.
          retry.push({ ...entry, sourceType: 'module', fromScript: true });
        } else if (attempt === 0 && entry) {
          // Retry once: the other module kind for JS whose kind comes from
          // package.json (`.mjs` is always a module and `.cjs` always
          // CommonJS, so their own error stands), no type info for TS.
          if (entry.ts && entry.typeAware) retry.push({ ...entry, typeAware: false });
          else if (!entry.ts && !['mjs', 'cjs'].includes(ext(entry.path))) retry.push({ ...entry, sourceType: entry.sourceType === 'module' ? 'commonjs' : 'module' });
          else unparsed(`not parsed: ${fatal.message}`);
        } else if (entry?.fromScript) {
          unparsed(`not parsed as a classic script or as an ES module: ${fatal.message}`);
        } else {
          unparsed(`not parsed: ${fatal.message}`);
        }
        continue;
      }
      if (entry) {
        kinds[entry.path] = entry.sourceType;
        if (entry.fromScript) warnings.push(`${entry.path} is in classic-scripts but parses only as an ES module`);
      }
      const classic = entry && !entry.ts && entry.sourceType === 'script';
      // `??` keeps what `||` did where SAFE_NULLISH reports the same place (and message) and FALSY_LEFT does not.
      const place = (m) => `${m.line}:${m.column}:${m.endLine}:${m.endColumn}`;
      const reportsOf = (id, key) => new Set(r.messages.filter((m) => m.ruleId === id).map(key));
      const safe = reportsOf(SAFE_NULLISH, (m) => `${place(m)}:${m.messageId}`);
      const falsy = reportsOf(FALSY_LEFT, place);
      const lost = reportsOf(NO_TYPES, (m) => m.message);
      if (lost.size > 0) lostIn++;
      for (const name of lost) lostModules.add(name);
      const originalCode = job.patch ? r.source ?? fs.readFileSync(r.filePath, 'utf8') : '';
      for (const m of r.messages) {
        if (!m.ruleId || !(wanted.has(m.ruleId) || m.ruleId.startsWith('es-x/'))) continue;
        if (STRICT_NULL.test(m.message) && m.line === 1 && m.ruleId.includes('nullish')) {
          strictNullNote = true;
          continue;
        }
        if (classic && m.ruleId === 'unicorn/prefer-module') {
          // Only CommonJS names say the file is not a classic script ('use strict' is fine there).
          if (m.messageId !== 'error/identifier') continue;
          commonjsClassic.add(entry.path);
        }
        // `fixable`: ESLint offers an autofix (a suggestion alone does not count).
        // `client`: in an .astro client script (browser code, not the server's Node).
        const client = Boolean(entry?.client?.(m.line, m.column));
        const out = { file: entry?.path ?? file, line: m.line, column: m.column, rule: m.ruleId, messageId: m.messageId ?? null, message: m.message, fixable: Boolean(m.fix), client };
        if (job.patch) {
          const bom = originalCode.startsWith('\uFEFF') ? 1 : 0;
          const range = m.fix && m.fix.range[0] >= 0 ? m.fix.range.map((n) => n + bom) : null;
          const text = range && m.ruleId === 'prefer-template' ? tidyTemplates(m.fix.text, originalCode.slice(...range)) : m.fix?.text;
          out.edits = nativeEdit(originalCode, range && { range, text });
        }
        if (m.ruleId === NULLISH) out.nullishSafe = safe.has(`${place(m)}:${m.messageId}`) && !falsy.has(place(m));
        results.push(out);
      }
    }
    if (retry.length > 0 && attempt === 0) {
      const typedOff = retry.filter((f) => f.ts).length;
      if (typedOff > 0) notes.push(`${typedOff} TypeScript file(s) were not in a tsconfig project: linted without type information.`);
    }
    files = retry;
  }
  for (const f of job.files) {
    if (!seen.has(f.path)) unscanned.push({ file: f.path, reason: isFile(inCopy(f.path)) ? 'ESLint returned no result for it' : 'not in the temp copy' });
  }
  for (const file of commonjsClassic) {
    warnings.push(`${file} is in classic-scripts but uses require/module/exports/__dirname (CommonJS): unicorn/prefer-module still applies`);
  }
  if (lostIn > 0) {
    const names = [...lostModules].slice(0, 3).join(', ') + (lostModules.size > 3 ? ', ...' : '');
    notes.push(`no types were found for ${lostModules.size} module(s) that ${lostIn} TypeScript file(s) import (${names}): the type-aware rules say nothing about values that come from there${[...lostModules].every((n) => n.startsWith('.')) ? '' : ' (are the packages installed?)'}.`);
  }
  if (strictNullNote) notes.push('prefer-nullish-coalescing needs strictNullChecks; it was skipped where the tsconfig lacks it.');
  const components = job.files.filter((f) => COMPONENT_KINDS.has(f.kind)).length;
  if (components > 0) notes.push(`${components} .vue/.svelte/.astro file(s) linted without type information (the type-aware typescript-eslint rules are skipped there).`);
  await annotateBrowsers(results, (r) => job.bcd?.[r.rule] ?? [], (r) => job.nodeMin?.[r.rule]);
  const tool = `eslint ${version('eslint')} (unicorn ${version('eslint-plugin-unicorn')}, es-x ${version('eslint-plugin-es-x')}, typescript-eslint ${version('typescript-eslint')}, typescript ${version('typescript')}, vue-eslint-parser ${version('vue-eslint-parser')}, svelte-eslint-parser ${version('svelte-eslint-parser')}, astro-eslint-parser ${version('astro-eslint-parser')}, browserslist ${version('browserslist')}, web-features ${version('web-features')})`;
  return { tool, results, notes, warnings, kinds, unscanned, pins, rules: [...rules].toSorted() };
}

/** Adds `browsers` ({ missing, need } or { error }) to each result whose file has browserslist targets. */
// `curated(r)`: the keys come from a table (a missing one is a table error and
// warns); derived keys (an unprefixed property) that web-features lacks just count as unsupported.
async function annotateBrowsers(results, keysOf, nodeMinOf = () => undefined, curated = () => true) {
  const used = new Set();
  for (const r of results) {
    const b = pins[r.file]?.browserslist;
    if (!b) continue;
    if (b.error) {
      r.browsers = { error: b.error };
      continue;
    }
    const keys = keysOf(r);
    if (curated(r)) for (const k of keys) used.add(k);
    r.browsers = await lacking(b.targets, keys, nodeMinOf(r));
  }
  if (used.size > 0) await checkKeys([...used]);
  unevaluatedNote();
}

// ---------- stylelint ----------

const VENDOR_RULES = ['property-no-vendor-prefix', 'value-no-vendor-prefix', 'selector-no-vendor-prefix', 'at-rule-no-vendor-prefix', 'media-feature-name-no-vendor-prefix'];
const PREFIX = /^-(webkit|moz|ms|o)-/i;
// The old prefixed gradient syntax is not the standard one (`top` against `to bottom`).
const OLD_GRADIENT = /-(webkit|moz|ms|o)-(repeating-)?(linear|radial)-gradient/i;
const LOGICAL_RULE = 'css/prefer-logical-properties';
const LONGHAND_RULE = 'declaration-block-no-redundant-longhand-properties';
// <style lang> values the installed syntaxes parse.
const STYLE_LANGS = new Set(['', 'css', 'scss', 'less', 'postcss', 'pcss']);

/**
 * The CSSTree line (CR, LF, CRLF and form feed each end one) of a PostCSS
 * line:column (LF lines, UTF-16 columns from 1, after a BOM PostCSS drops).
 */
function cssTreeLine(withBom, line, column) {
  const code = withBom.charCodeAt(0) === 0xfeff ? withBom.slice(1) : withBom;
  let start = 0;
  for (let l = 1; l < line; l++) {
    const next = code.indexOf('\n', start);
    if (next < 0) return line;
    start = next + 1;
  }
  const before = code.slice(0, start + Math.max(column - 1, 0));
  return (before.match(/\r\n|[\r\n\f]/g)?.length ?? 0) + 1;
}

/** The offset in `code` of a stylelint line:column (LF lines, UTF-16 columns from 1). */
function offsetOf(code, line, column) {
  let start = 0;
  for (let l = 1; l < line; l++) start = code.indexOf('\n', start) + 1;
  return start + column - 1;
}

/** A stylelint edit (`{ range, text }`) cut to the part it changes. */
function smallestEdit(code, { range: [start, end], text }) {
  const old = code.slice(start, end);
  let head = 0;
  while (head < old.length && head < text.length && old[head] === text[head]) head++;
  let tail = 0;
  while (tail < old.length - head && tail < text.length - head && old.at(-1 - tail) === text.at(-1 - tail)) tail++;
  return { start: start + head, end: end - tail, text: text.slice(head, text.length - tail) };
}

/**
 * `edit`, found in a text that already holds the `applied` edits (offsets in the
 * code they were made for), as an edit of that code; null where it touches one.
 */
function editOfOriginal(edit, applied) {
  let { start, end } = edit;
  for (const a of applied.toSorted((x, y) => x.start - y.start)) {
    if (end <= a.start) break;
    if (start < a.start + a.text.length) return null;
    const grown = a.text.length - (a.end - a.start);
    start -= grown;
    end -= grown;
  }
  return { start, end, text: edit.text };
}

/** The deepest node of a postcss root (or document) whose source range holds line:column. */
function nodeAt(root, line, column) {
  let best = null;
  const holds = (n) => {
    const s = n.source?.start;
    const e = n.source?.end;
    if (!s || !e) return false;
    const after = line > s.line || (line === s.line && column >= s.column);
    const before = line < e.line || (line === e.line && column <= e.column);
    return after && before;
  };
  root.walk((n) => {
    if (holds(n)) best = n;
  });
  return best;
}

// Logical values whose support BCD keeps per value (`css.properties.float.inline-start`).
const LOGICAL_VALUE_KEYS = new Set(['text-align', 'float', 'clear']);

/** BCD keys of what a CSS finding suggests, for the browserslist check. */
function cssKeys({ rule, message, unprefixedKey, line, column }, parsed) {
  // The replacement, first in quotes: "Expected logical property 'margin-inline-start' instead of ...".
  const replacement = message.split("'")[1];
  switch (rule) {
    case 'color-function-notation':
      return ['css.types.color.rgb.space_separated_parameters', 'css.types.color.rgb.alpha_parameter', 'css.types.color.hsl.space_separated_parameters', 'css.types.color.hsl.alpha_parameter'];
    case 'media-feature-range-notation':
      return ['css.at-rules.media.range_syntax'];
    case LOGICAL_RULE:
      if (message.startsWith('Expected logical property')) return [`css.properties.${replacement}`];
      if (message.startsWith('Expected logical value') && parsed) {
        const decl = nodeAt(parsed, line, column);
        const property = decl?.type === 'decl' ? decl.prop.toLowerCase() : '';
        if (LOGICAL_VALUE_KEYS.has(property)) return [`css.properties.${property}.${replacement}`];
      }
      return [];
    case LONGHAND_RULE: {
      const name = message.split('"')[1];
      return name ? [`css.properties.${name}`] : [];
    }
    default:
      return unprefixedKey ? [unprefixedKey] : [];
  }
}

// The PostCSS syntax of each non-CSS stylesheet kind, imported only when a file of it is there.
const SYNTAX_MODULES = { scss: 'postcss-scss', less: 'postcss-less', html: 'postcss-html' };

async function runStylelint() {
  const stylelint = (await import('stylelint')).default;
  const baselineModule = await import('stylelint-plugin-use-baseline');
  const useBaseline = baselineModule.default ?? baselineModule;
  const { default: config } = await import('./modern-tara.stylelint.mjs');
  const browserslist = require('browserslist');
  const postcss = (await import('postcss')).default;
  // Only the syntaxes these files use are imported (postcss-html alone takes about 0.3 s).
  const syntaxKey = (file) => {
    const e = ext(file);
    if (e === 'scss' || e === 'less') return e;
    if (COMPONENT_KINDS.has(e) || e === 'html') return 'html';
    return undefined;
  };
  const syntaxes = {};
  for (const key of new Set(job.files.map((f) => syntaxKey(f.path)))) {
    if (key) syntaxes[key] = (await import(SYNTAX_MODULES[key])).default;
  }
  const results = [];
  const rules = new Set();
  const probeCache = new Map();
  // Each file's postcss tree (its own syntax), for the node a warning points at.
  const parsedRoots = new Map();
  const codes = new Map();
  const lintSnippet = async (code, rulesObj, fix = false) =>
    (await stylelint.lint({ code, config: { plugins: [useBaseline], rules: rulesObj }, fix, quietDeprecationWarnings: true })).results[0];

  // A vendor-prefix finding is `high` only when stylelint's own fix gives a
  // construct use-baseline knows and finds Baseline at the file's `available`.
  async function vendorHigh(rule, snippet, name, propertyOfValue, available) {
    const key = JSON.stringify([rule, snippet, name, propertyOfValue, available]);
    if (!probeCache.has(key)) {
      probeCache.set(
        key,
        (async () => {
          const fixed = (await stylelint.lint({ code: snippet, config: { rules: { [rule]: true } }, fix: true, quietDeprecationWarnings: true })).code;
          if (typeof fixed !== 'string' || fixed === snippet) return false;
          const at = (await lintSnippet(fixed, { 'plugin/use-baseline': [true, { available }] })).warnings;
          if (at.length > 0) return false;
          // Known to the plugin: before Baseline began (2015) it reports the construct by name.
          const early = (await lintSnippet(fixed, { 'plugin/use-baseline': [true, { available: 2014 }] })).warnings.map((w) => w.text);
          const wanted = propertyOfValue ?? name;
          return early.some((t) => t.includes(`"${wanted}"`));
        })(),
      );
    }
    return probeCache.get(key);
  }

  // stylelint keeps the edit of only the first fix that touches a node
  // (`rangesOfComputedEditInfos`): the second feature of one `@media`, or an
  // at-rule around a fixed declaration, comes back without one. Such a
  // warning of a fixable core rule is linted again with its rule alone, on the
  // code with the edits found so far applied (as `--fix` applies them), until
  // it gets an edit or a round adds none.
  async function fixAfterOverlap(options, code, pending) {
    const byRule = Map.groupBy(pending, (out) => out.rule);
    for (const [rule, outs] of byRule) {
      if (!(await stylelint.rules[rule])?.meta?.fixable) continue;
      // Lines, columns and edits all count from after a BOM.
      let text = code.replace(/^\uFEFF/, '');
      const bom = code.length - text.length;
      const applied = [];
      let placed = Boolean(job.patch); // whether an edit's place in the file is known
      let open = outs.map((out) => ({ out, at: offsetOf(text, out.line, out.column) }));
      for (let round = 0; round < 8 && open.length > 0; round++) {
        const res = await stylelint.lint({ ...options, code: text, config: { ...options.config, rules: { [rule]: options.config.rules[rule] } } });
        const warnings = (res.results[0]?.warnings ?? []).filter((w) => w.rule === rule);
        const found = new Map(warnings.map((w) => [offsetOf(text, w.line, w.column), w]));
        open = open.filter(({ out, at }) => {
          const w = found.get(at);
          if (w?.text !== out.message) return false;
          if (!w.fix) return true;
          out.fixable = true;
          const e = placed && editOfOriginal(smallestEdit(text, w.fix), applied);
          if (e) out.edits = nativeEdit(code, { range: [e.start + bom, e.end + bom], text: e.text });
          return false;
        });
        const edits = warnings.filter((w) => w.fix).map((w) => smallestEdit(text, w.fix)).toSorted((a, b) => b.start - a.start);
        if (edits.length === 0) break;
        const originals = edits.map((e) => editOfOriginal(e, applied));
        if (originals.includes(null)) placed = false;
        else applied.push(...originals);
        for (const e of edits) text = text.slice(0, e.start) + e.text + text.slice(e.end);
        open = open.flatMap(({ out, at }) => {
          let moved = at;
          for (const e of edits) {
            if (at >= e.end) moved += e.text.length - (e.end - e.start);
            else if (at >= e.start) return []; // inside another fix: left as it is
          }
          return [{ out, at: moved }];
        });
      }
    }
  }

  for (const f of job.files) {
    const abs = inCopy(f.path);
    const pin = pinOf(f.path);
    pin.browserslist = browsersFor(browserslist, f.path);
    const available = pin.browserslist?.queries ? baselineAvailable(pin.browserslist.queries) : 'widely';
    pin.available = available;
    let code;
    try {
      code = fs.readFileSync(abs, 'utf8');
    } catch (e) {
      unscanned.push({ file: f.path, reason: `not readable: ${e.message}` });
      continue;
    }
    codes.set(f.path, code);
    const key = syntaxKey(f.path);
    const syntax = syntaxes[key];
    const isCss = !syntax;
    // By the key: a job with no markup file has no syntaxes.html to compare with.
    const isHtml = key === 'html';
    // postcss-html places a block by lines that a lone CR also ends, PostCSS
    // counts inside it at LF alone. A lone CR is whitespace to CSS and HTML
    // both: as a space the whole file has LF lines (git's), offsets unmoved.
    if (isHtml) code = code.replaceAll(LONE_CR, ' ');
    let parsed;
    try {
      parsed = (syntax ?? postcss).parse(code, { from: abs });
      parsedRoots.set(f.path, parsed);
    } catch {
      parsed = null; // stylelint reports the syntax error below.
    }
    if (isHtml && parsed) {
      // postcss-html drops a <style> whose lang it has no syntax for (stylus, sass): never silently.
      // Not counted: a `<style>` in a comment or in script text (no tag to
      // postcss-html either) and an empty one with `src`/`href` (no code).
      const markup = code.replaceAll(/<!--[\s\S]*?-->/g, '').replaceAll(/<script\b[\s\S]*?<\/script\s*>/gi, '');
      const tags = [...markup.matchAll(/<style\b((?:"[^"]*"|'[^']*'|[^>"'])*)>([\s\S]*?)(?:<\/style\s*>|$)/gi)].filter(
        (t) => !(/(?:^|\s)(?:src|href)\s*=/i.test(t[1]) && t[2].trim() === ''),
      );
      const langs = tags.map((t) => /(?:^|\s)lang\s*=\s*["']?([\w-]+)/i.exec(t[1])?.[1]?.toLowerCase() ?? '');
      const other = langs.filter((l) => !STYLE_LANGS.has(l));
      // `style="..."` attributes are roots of their own (`source.inline`): only the blocks count.
      const blocks = parsed.nodes.filter((root) => !root.source?.inline).length;
      if (other.length > 0 || blocks < tags.length) {
        const why = other.length > 0 ? `<style lang="${other[0]}"> is not scanned (css, scss and less are)` : `${tags.length - blocks} <style> block(s) not parsed`;
        notes.push(`${f.path}: ${why}`);
        unscanned.push({ file: f.path, reason: why });
      }
    }
    const fileConfig = config(useBaseline, available, { logical: !isCss, logicalProperties: job.logicalProperties ?? [] });
    for (const id of Object.keys(fileConfig.rules)) rules.add(id);
    const options = {
      codeFilename: abs,
      config: fileConfig,
      customSyntax: syntax,
      cache: false,
      quietDeprecationWarnings: true,
      // A file under node_modules/ or .git/ is linted like any other.
      disableDefaultIgnores: true,
      // A stylelint-disable comment never hides a finding (only modern-tara.toml waives).
      ignoreDisables: true,
      // Each warning carries the edit of its rule's own fix (`fix`), when it has one.
      computeEditInfo: true,
    };
    const res = await stylelint.lint({ ...options, code });
    const noEdit = [];
    if (res.results.length === 0 || res.results.some((r) => r.ignored)) {
      unscanned.push({ file: f.path, reason: res.results.length === 0 ? 'stylelint returned no result for it' : 'stylelint ignored it' });
      continue;
    }
    for (const r of res.results) {
      for (const w of r.warnings) {
        if (w.rule === 'CssSyntaxError') {
          notes.push(`${f.path}: not parsed: ${w.text}`);
          unscanned.push({ file: f.path, reason: `not parsed: ${w.text}` });
          continue;
        }
        // `fixable`: stylelint has the edit of an autofix for this warning.
        const out = { file: f.path, line: w.line, column: w.column, rule: w.rule, message: w.text, fixable: Boolean(w.fix) };
        // stylelint's edit offsets exclude a leading BOM.
        const bom = code.startsWith('\uFEFF') ? 1 : 0;
        if (job.patch) out.edits = nativeEdit(code, w.fix ? { range: w.fix.range.map((n) => n + bom), text: w.fix.text } : null);
        if (!w.fix) noEdit.push(out);
        if (VENDOR_RULES.includes(w.rule)) {
          const verdict = await vendorVerdict(w, parsed, available);
          out.vendorHigh = verdict.high;
          out.unprefixedKey = verdict.key;
        }
        results.push(out);
      }
      for (const w of r.invalidOptionWarnings ?? []) notes.push(`stylelint option: ${w.text}`);
    }
    await fixAfterOverlap(options, code, noEdit);
  }

  async function vendorVerdict(w, parsed, available) {
    const quoted = w.text.split('"')[1] ?? '';
    const node = parsed ? nodeAt(parsed, w.line, w.column) : null;
    switch (w.rule) {
      case 'property-no-vendor-prefix': {
        if (node?.type !== 'decl') return { high: false };
        const name = node.prop.replace(PREFIX, '').toLowerCase();
        return { high: await vendorHigh(w.rule, `a { ${node.prop}: ${node.value}; }`, name, undefined, available), key: `css.properties.${name}` };
      }
      case 'value-no-vendor-prefix': {
        if (node?.type !== 'decl' || OLD_GRADIENT.test(node.value)) return { high: false };
        return { high: await vendorHigh(w.rule, `a { ${node.prop}: ${node.value}; }`, quoted.replace(PREFIX, ''), node.prop.toLowerCase(), available) };
      }
      case 'selector-no-vendor-prefix': {
        const name = quoted.replace(/^:+/, '').replace(PREFIX, '');
        return { high: await vendorHigh(w.rule, `${quoted} { color: red; }`, name, undefined, available), key: `css.selectors.${name}` };
      }
      case 'at-rule-no-vendor-prefix': {
        const params = node?.type === 'atrule' ? node.params : '';
        const name = quoted.replace(/^@/, '').replace(PREFIX, '');
        return { high: await vendorHigh(w.rule, `${quoted} ${params} {}`, `@${name}`, undefined, available), key: `css.at-rules.${name}` };
      }
      default:
        // The fix of media-feature-name-no-vendor-prefix (`min-device-pixel-ratio`) is no standard feature.
        return { high: false };
    }
  }

  // @eslint/css: physical properties that have a logical equivalent, only
  // those in job.logicalProperties (the rule's own options allow every
  // other property and every unit); values are classified by modern-tara.
  // Plain .css only: scss, less and <style> blocks get the same check from
  // the stylelint rule of the same name (modern-tara.stylelint.mjs).
  const cssFiles = job.files.filter((f) => ext(f.path) === 'css');
  if (cssFiles.length > 0) {
    const { ESLint } = await import('eslint');
    const css = (await import('@eslint/css')).default;
    const schema = css.rules['prefer-logical-properties'].meta.schema[0].properties;
    const keep = new Set(job.logicalProperties ?? []);
    const options = {
      allowProperties: schema.allowProperties.items.enum.filter((p) => !keep.has(p)),
      allowUnits: [...schema.allowUnits.items.enum],
    };
    rules.add(LOGICAL_RULE);
    const wantedCss = new Set(cssFiles.map((f) => inCopy(f.path).toLowerCase()));
    const eslint = new ESLint({
      cwd: job.root,
      overrideConfigFile: true,
      overrideConfig: [
        {
          // A function, not `**/*.css`: `MAIN.CSS` and names with glob characters match too.
          files: [(p) => wantedCss.has(norm(p).toLowerCase())],
          language: 'css/css',
          languageOptions: { tolerant: true },
          plugins: { css },
          linterOptions: { noInlineConfig: true, reportUnusedDisableDirectives: 'off' },
          rules: { [LOGICAL_RULE]: ['warn', options] },
        },
      ],
      cache: false,
      ignore: true,
      ignorePatterns: ['!**/node_modules/', '!.git/'],
      errorOnUnmatchedPattern: false,
      warnIgnored: true,
    });
    const seen = new Set();
    for (const r of await eslint.lintFiles(cssFiles.map((f) => f.path))) {
      const file = relative(job.root, r.filePath);
      const entry = cssFiles.find((f) => f.path.toLowerCase() === file.toLowerCase());
      if (entry) seen.add(entry.path);
      for (const m of r.messages) {
        if (m.ruleId === null && !m.fatal && m.message.startsWith('File ignored')) unscanned.push({ file, reason: `@eslint/css did not lint it: ${m.message}` });
        else if (m.fatal) unscanned.push({ file, reason: `@eslint/css did not parse it: ${m.message}` });
        else if (m.ruleId === LOGICAL_RULE) results.push({ file: entry?.path ?? file, line: m.line, column: m.column, rule: m.ruleId, message: m.message, fixable: Boolean(m.fix) });
      }
    }
    for (const f of cssFiles) {
      if (!seen.has(f.path)) unscanned.push({ file: f.path, reason: '@eslint/css returned no result for it' });
    }
  }
  await annotateBrowsers(
    results,
    (r) => cssKeys(r, parsedRoots.get(r.file)),
    undefined,
    (r) => r.rule === 'color-function-notation' || r.rule === 'media-feature-range-notation',
  );
  // modern-tara maps every `css/` rule's line to git's as CSSTree (@eslint/css)
  // counts lines (src/stacks/mod.rs `line_breaks`). The stylelint rule of the
  // same name (scss, less, <style> blocks) has PostCSS lines, LF only: they go
  // out in CSSTree's numbering, which maps back to the same git line.
  for (const r of results) {
    if (r.rule === LOGICAL_RULE && ext(r.file) !== 'css' && codes.has(r.file)) r.line = cssTreeLine(codes.get(r.file), r.line, r.column);
  }
  const tool = `stylelint ${version('stylelint')} (stylelint-plugin-use-baseline ${version('stylelint-plugin-use-baseline')}, postcss-scss ${version('postcss-scss')}, postcss-less ${version('postcss-less')}, postcss-html ${version('postcss-html')}), eslint ${version('eslint')} (@eslint/css ${version('@eslint/css')}), browserslist ${version('browserslist')}, web-features ${version('web-features')}`;
  return { tool, results, notes, warnings, unscanned, pins, rules: [...rules].toSorted() };
}

const out = job.mode === 'stylelint' ? await runStylelint() : await runEslint();
process.stdout.write(JSON.stringify(out));
