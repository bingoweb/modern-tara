// Flat ESLint config owned by modern-tara: modernizer rules only, built per
// run for the files of the temp copy. Never merged with a repository config.

import unicorn from 'eslint-plugin-unicorn';

// typescript-eslint (which loads TypeScript) and eslint-plugin-es-x are the
// slowest imports here, about 1.7 s and 0.4 s: loadFor() imports each only
// when a file needs it, so the hook on a .js file under a recent Node floor
// skips both.
let tseslint;
let typescript;
let esx;
let safePlugin;

// es-x rules come per file from modern-tara (`esx`): only features the
// engines.node minimum does not ship yet; reported as kind "baseline".

// eslint-plugin-unicorn 80 names the old no-array-for-each rule `no-for-each`.
export const UNICORN = [
  'prefer-at',
  'prefer-structured-clone',
  'prefer-node-protocol',
  'prefer-string-replace-all',
  'prefer-array-find',
  'prefer-array-flat-map',
  'prefer-array-some',
  'prefer-includes',
  'prefer-number-properties',
  'prefer-global-this',
  'prefer-module',
  'prefer-top-level-await',
  'prefer-abort-signal-timeout',
  'prefer-url-can-parse',
  'prefer-set-methods',
  'prefer-iterator-helpers',
  'prefer-promise-with-resolvers',
  'prefer-import-meta-properties',
  'prefer-string-starts-ends-with',
  'prefer-spread',
  'prefer-modern-dom-apis',
  'prefer-modern-math-apis',
  'prefer-object-from-entries',
  'prefer-optional-catch-binding',
  'no-for-each',
  'prefer-group-by',
  'prefer-array-from-async',
  'prefer-regexp-escape',
  // Shorter code: no-array-sort and no-array-reverse (toSorted/toReversed, ES2023) have no autofix.
  'no-for-loop',
  'no-useless-spread',
  'prefer-negative-index',
  'prefer-string-slice',
  'no-array-sort',
  'no-array-reverse',
];

// typescript-eslint rules that need type information (projectService).
export const TS_TYPED = ['prefer-optional-chain', 'prefer-nullish-coalescing', 'prefer-includes', 'prefer-string-starts-ends-with'];
export const TS_UNTYPED = ['prefer-for-of'];
export const NULLISH = '@typescript-eslint/prefer-nullish-coalescing';
// Two private rules rate each NULLISH finding; they are never findings
// themselves. `??` keeps what `||` did only where the tested value cannot be a
// falsy non-nullish value (`''`, `0`, `0n`, `false`, `NaN`). SAFE_NULLISH is
// the rule again with `ignorePrimitives` (it skips string, number, bigint and
// boolean constituents, any and unknown); FALSY_LEFT is ours and reports where
// a truthiness test may still see such a value: a type parameter by its
// constraint (none: anything) and an object type `''`, `0`, `0n` or `false`
// is assignable to (`{}`, `Object`, `{ length: number }`). A finding is safe
// where SAFE_NULLISH reports the same place and FALSY_LEFT does not.
export const SAFE_NAMESPACE = 'modern-tara-safe';
export const SAFE_NULLISH = `${SAFE_NAMESPACE}/prefer-nullish-coalescing`;
export const FALSY_LEFT = `${SAFE_NAMESPACE}/falsy-left`;
// Ours too: an import whose module TypeScript does not find. What comes from
// it has no type, and the type-aware rules are silent about it.
export const NO_TYPES = `${SAFE_NAMESPACE}/no-types`;
const noTypes = {
  meta: { type: 'problem', schema: [], messages: { missing: '{{ name }}' } },
  create(context) {
    const services = context.sourceCode.parserServices;
    const checker = services.program.getTypeChecker();
    const check = (node) => {
      const source = node.source;
      // `import './x.css'` brings no value.
      if (!source || (node.type === 'ImportDeclaration' && node.specifiers.length === 0)) return;
      if (!checker.getSymbolAtLocation(services.esTreeNodeToTSNodeMap.get(source))) context.report({ node: source, messageId: 'missing', data: { name: source.value } });
    };
    return { ImportDeclaration: check, ExportNamedDeclaration: check, ExportAllDeclaration: check };
  },
};

/** Whether a value of `type` may be falsy without being null or undefined. */
function mayBeFalsy(checker, type, depth = 0) {
  const falsy = [checker.getStringLiteralType(''), checker.getNumberLiteralType(0), checker.getBigIntLiteralType({ negative: false, base10Value: '0' }), checker.getFalseType()];
  return (type.isUnion() ? type.types : [type]).some((t) => {
    if (t.flags & (typescript.TypeFlags.Null | typescript.TypeFlags.Undefined | typescript.TypeFlags.Void)) return false;
    const generic = (x) => (x.flags & typescript.TypeFlags.Instantiable) !== 0;
    if (generic(t) || (t.isIntersection() && t.types.some(generic))) {
      const constraint = checker.getBaseConstraintOfType(t);
      return !constraint || constraint === t || depth > 8 || mayBeFalsy(checker, constraint, depth + 1);
    }
    return falsy.some((f) => checker.isTypeAssignableTo(f, t));
  });
}

const falsyLeft = {
  meta: { type: 'problem', schema: [], messages: { falsy: 'The tested value may be falsy without being nullish.' } },
  create(context) {
    const services = context.sourceCode.parserServices;
    if (!services?.program) return {};
    const checker = services.program.getTypeChecker();
    const falsy = (node) => mayBeFalsy(checker, services.getTypeAtLocation(node));
    // Where prefer-nullish-coalescing reports: the operator of `||` and `||=`.
    const operator = (node) => {
      if (!falsy(node.left)) return;
      const token = context.sourceCode.getTokenAfter(node.left, (t) => t.type === 'Punctuator' && t.value === node.operator);
      context.report({ loc: token.loc, messageId: 'falsy' });
    };
    // A ternary or if test of `a` or `!a` (not a comparison) tests truthiness; it reports the whole node.
    const test = (node) => {
      const t = node.test;
      if (t.type === 'BinaryExpression' || t.type === 'LogicalExpression') return;
      if (falsy(t.type === 'UnaryExpression' ? t.argument : t)) context.report({ node, messageId: 'falsy' });
    };
    return {
      'LogicalExpression[operator="||"]': operator,
      'AssignmentExpression[operator="||="]': operator,
      ConditionalExpression: test,
      IfStatement: (node) => node.alternate === null && test(node),
    };
  },
};

/** The rules of the private namespace: SAFE_NULLISH, FALSY_LEFT and NO_TYPES (made once typescript-eslint is loaded). */
function makeSafePlugin() {
  return {
    meta: { name: SAFE_NAMESPACE },
    rules: { 'prefer-nullish-coalescing': tseslint.plugin.rules['prefer-nullish-coalescing'], 'falsy-left': falsyLeft, 'no-types': noTypes },
  };
}
// Core rules that move code to an ES2015+ construct. prefer-const is left out:
// let and const are the same generation, so it is style, not age.
export const CORE = ['prefer-object-has-own', 'no-var', 'prefer-template', 'object-shorthand'];

export function ruleIds() {
  return new Set([
    ...UNICORN.map((r) => `unicorn/${r}`),
    ...TS_TYPED.map((r) => `@typescript-eslint/${r}`),
    ...TS_UNTYPED.map((r) => `@typescript-eslint/${r}`),
    ...CORE,
  ]);
}

const norm = (p) => p.replaceAll('\\', '/').toLowerCase();

// File patterns are functions on the absolute path, so names with glob
// characters (`[id].tsx`, `(group)`) match exactly.
function matcher(root, paths) {
  const wanted = new Set(paths.map((p) => norm(`${root}/${p}`)));
  return (filePath) => wanted.has(norm(filePath));
}

// The client `<script>` blocks of an .astro file, as ESLint processor blocks
// (`<file>.astro/<n>_<name>`). astro-eslint-parser parses the frontmatter and
// the template only. Astro processes (bundles as a TypeScript module,
// `scriptN.ts`) only a `<script>` with no attribute other than `src`; any
// other attribute (`is:inline`, `type="module"`, `defer`, `data-*`, a spread)
// leaves it unprocessed, as written: plain JavaScript, a classic script
// unless `type="module"` (`inlineN.js`, `inlineN.mjs`). See
// https://docs.astro.build/en/guides/client-side-scripts/#script-processing
// `define:vars` wraps the script in a function, so it is always a classic
// script. Everything outside a block is blanked to spaces with the line
// breaks kept (all ESLint counts: CR, LF, U+2028, U+2029) and a BOM kept
// (ESLint drops it from each block as from the file), so lines, columns and
// fix ranges are the file's own.
const blank = (text) => text.replaceAll(/[^\r\n\u2028\u2029\uFEFF]/g, ' ');
const SCRIPT_TYPES = new Set(['', 'module', 'text/javascript', 'application/javascript']);
export const ASTRO_BLOCK = /\.astro[\\/]\d+_(?:script\d+\.ts|inline\d+\.m?js)$/i;

/** The name of a JSX element or attribute name node (`is:inline` either way), or null for `<a.b>`. */
function jsxName(node) {
  if (node.type === 'JSXIdentifier') return node.name;
  if (node.type === 'JSXNamespacedName') return `${node.namespace.name}:${node.name.name}`;
  return null;
}

/**
 * The client script blocks of an .astro file, each `{ text, filename, from,
 * to }` (`from`/`to`: the offsets of its code in `text`), `unparsed`: `{
 * offset, reason }` of each `<script>` element whose code could not be told
 * apart, and `broken`: `{ offset, message }` when the template itself was
 * not read to its end (its scripts were not linted, so either way the file
 * is unscanned). `astro` is the astro-eslint-parser module: the Astro
 * compiler's own template parser, so a `<script` or `<!--` inside a string,
 * an expression or a comment is what Astro makes of it. Offsets are UTF-16
 * code-unit indices into `withBom`. A leading BOM is set aside before the
 * parse, so ESLint's processor (the file as read, BOM kept) and the driver
 * (BOM dropped) scan the same text; each block keeps it, and ESLint drops
 * it from a block as from the file.
 */
export function astroScan(withBom, astro) {
  const bom = withBom.charCodeAt(0) === 0xfeff ? 1 : 0;
  const text = withBom.slice(bom);
  const shifted = (list) => list.map((u) => ({ ...u, offset: u.offset + bom }));
  const found = [];
  const unparsed = [];
  let template;
  try {
    template = astro.parseTemplate(text);
  } catch (error) {
    const offset = Number.isInteger(error?.index) ? error.index : 0;
    return { blocks: [], unparsed, broken: shifted([{ offset, message: String(error?.message ?? error) }])[0] };
  }
  const { ast } = template.result;
  // The compiler drops an unterminated `<!--` at the end of the file (HTML:
  // a comment up to the end, so no code; astro-eslint-parser 3.2.0 then fails
  // on the file, which leaves it unscanned); any other text past the last
  // node it returns was not read (a stray `</div>` ends its reading silently).
  const end = Math.max(ast.frontmatter?.end ?? 0, ...ast.body.map((n) => n.end));
  const rest = text.slice(end);
  // Only a comment that never closes is accepted: text after a closed one was dropped.
  const openComment = rest.trimStart().startsWith('<!--') && !rest.includes('-->');
  if (rest.trim() !== '' && !openComment) {
    const offset = end + rest.length - rest.trimStart().length;
    return { blocks: [], unparsed, broken: shifted([{ offset, message: 'the parser stopped reading here' }])[0] };
  }
  template.walk(ast, (node, _parents, walk) => {
    if (node.type === 'AstroFrontmatter' || node.type === 'AstroScript') {
      walk.skipChildren();
      return;
    }
    if (node.type !== 'JSXElement') return;
    const open = node.openingElement;
    const name = jsxName(open.name);
    // `is:raw` children are text to the compiler, but Astro writes them out
    // as they are: a `<script>` there reaches the browser unlinted. (A
    // `<script is:raw>` is a script with an attribute, read below.)
    const isRaw = open.attributes.some((a) => a.type === 'JSXAttribute' && jsxName(a.name)?.toLowerCase() === 'is:raw');
    if (isRaw && name?.toLowerCase() !== 'script') {
      const raw = text.slice(open.end, node.closingElement?.start ?? node.end);
      const script = /<script[\s/>]/i.exec(raw);
      if (script) unparsed.push({ offset: open.end + script.index, reason: 'it is inside an is:raw element: Astro writes it out as it is, but reads it as text, not as a script' });
      walk.skipChildren();
      return;
    }
    // A capitalised `<Script>` is a component, not an HTML script.
    if (name?.toLowerCase() !== 'script' || name[0] !== 's') return;
    if (name !== 'script') {
      unparsed.push({ offset: open.start, reason: 'its tag name is not lower-case, so the Astro compiler does not read its code as a script' });
      return;
    }
    if (open.selfClosing) return;
    const close = node.closingElement;
    const from = open.end;
    const to = close?.start;
    if (!close || text[from - 1] !== '>' || !text.startsWith('</', to) || to < from) {
      unparsed.push({ offset: open.start, reason: 'its end was not found' });
      return;
    }
    const attrs = open.attributes.map((a) =>
      a.type === 'JSXAttribute' ? { name: jsxName(a.name)?.toLowerCase() ?? '{', value: a.value } : { name: '{', value: a },
    );
    const attr = (wanted) => attrs.find((a) => a.name === wanted);
    if (attr('src')) return;
    const typeAttr = attr('type');
    let type = '';
    if (typeAttr?.value) {
      if (typeAttr.value.type !== 'Literal' || typeof typeAttr.value.value !== 'string') {
        unparsed.push({ offset: open.start, reason: 'its type is an expression, so whether it is JavaScript is not known' });
        return;
      }
      type = typeAttr.value.value.trim().toLowerCase();
    }
    if (!SCRIPT_TYPES.has(type)) return;
    const vars = Boolean(attr('define:vars'));
    let kind = 'script';
    if (attrs.length > 0) kind = type === 'module' && !vars ? 'module' : 'classic';
    found.push({ from, to, kind });
  });
  const blocks = found
    .toSorted((a, b) => a.from - b.from)
    .map(({ from, to, kind }, i) => {
      const n = i + 1;
      const filename = { script: `script${n}.ts`, module: `inline${n}.mjs`, classic: `inline${n}.js` }[kind];
      const code = withBom.slice(0, bom) + blank(text.slice(0, from)) + text.slice(from, to) + blank(text.slice(to));
      return { text: code, filename, from: from + bom, to: to + bom };
    });
  return { blocks, unparsed: shifted(unparsed), broken: null };
}

/** The ESLint processor that adds the client script blocks of {@link astroScan}; a file it cannot read is reported by the driver. */
const astroProcessor = (astro) => ({
  meta: { name: 'modern-tara-astro-scripts' },
  preprocess: (text) => [text, ...astroScan(text, astro).blocks],
  postprocess: (messages) => messages.flat(),
  supportsAutofix: true,
});

// A classic script (`sourceType: 'script'`, browser code in a package that
// is not a module) cannot use these: they all ask for ES modules. A classic
// script keeps `prefer-module` all the same: the driver keeps only its
// `require`/`module`/`exports`/`__dirname`/`__filename` findings there (a
// file that uses them is CommonJS, not a classic script) and warns.
export const MODULE_ONLY = ['prefer-module', 'prefer-top-level-await', 'prefer-import-meta-properties'];
// The CommonJS names a classic script is linted with, so prefer-module sees them.
const COMMONJS_GLOBALS = { require: 'readonly', module: 'writable', exports: 'writable', __dirname: 'readonly', __filename: 'readonly' };

/** `kind`: js, ts, vue, svelte or astro. `cjs`: TypeScript emits the file as CommonJS (`.cts`, `module: commonjs`, node16+ without `"type": "module"`). */
export function rulesFor({ ts, typeAware, esx: esxRules = [], sourceType, kind = ts ? 'ts' : 'js', cjs = false }) {
  const rules = {};
  for (const r of esxRules) rules[r] = 'warn';
  for (const r of UNICORN) rules[`unicorn/${r}`] = 'warn';
  for (const r of CORE) rules[r] = 'warn';
  if (!ts && sourceType === 'script') {
    for (const r of MODULE_ONLY) if (r !== 'prefer-module') rules[`unicorn/${r}`] = 'off';
  }
  // tsc rejects top-level await and import.meta in CommonJS output (TS1309,
  // TS1343, TS1470), and the module rules ask for a different module kind.
  if (cjs) {
    for (const r of MODULE_ONLY) rules[`unicorn/${r}`] = 'off';
  }
  // A component script is not a module top level: await there makes a Vue
  // component async (it then needs <Suspense>) and is experimental in Svelte.
  if (kind === 'vue' || kind === 'svelte') rules['unicorn/prefer-top-level-await'] = 'off';
  if (ts) {
    for (const r of TS_UNTYPED) rules[`@typescript-eslint/${r}`] = 'warn';
    if (typeAware) {
      for (const r of TS_TYPED) rules[`@typescript-eslint/${r}`] = 'warn';
      rules[SAFE_NULLISH] = ['warn', { ignorePrimitives: true }];
      rules[FALSY_LEFT] = 'warn';
      rules[NO_TYPES] = 'warn';
      // The typed versions know the receiver type; avoid double reports.
      rules['unicorn/prefer-includes'] = 'off';
      rules['unicorn/prefer-string-starts-ends-with'] = 'off';
    }
  }
  return rules;
}

// The parser of each component kind; `<script lang="ts">` (and the Astro
// frontmatter and client scripts) go to typescript-eslint's parser, plain
// scripts to espree. Line and column numbers are the component file's own.
const COMPONENT = {
  vue: { module: 'vue-eslint-parser', parserOptions: () => ({ parser: { ts: tseslint.parser, tsx: tseslint.parser }, ecmaFeatures: { jsx: true } }) },
  svelte: { module: 'svelte-eslint-parser', parserOptions: () => ({ parser: { ts: tseslint.parser, typescript: tseslint.parser } }) },
  astro: { module: 'astro-eslint-parser', parserOptions: () => ({ parser: tseslint.parser }) },
};

// A component may hold `<script lang="ts">`, so its kind needs
// typescript-eslint. es-x runs only on a file whose list of es-x rules (from
// its engines.node floor) is not empty; components and .ts files get none.
const needsTsEslint = (f) => Boolean(f.ts || COMPONENT[f.kind]);
const needsEsx = (f) => f.esx?.length > 0;

/** `plugins` with es-x added when the group runs es-x rules. */
function withEsx(plugins, esxList) {
  return esxList?.length ? { ...plugins, 'es-x': esx } : plugins;
}

/**
 * Imports what the config of `files` needs: typescript-eslint and TypeScript,
 * eslint-plugin-es-x and the parsers of the component kinds, each only when
 * such a file is there. Returns the component parsers for {@link buildConfig}.
 */
export async function loadFor(files) {
  if (!tseslint && files.some(needsTsEslint)) {
    typescript = (await import('typescript')).default;
    tseslint = (await import('typescript-eslint')).default;
    safePlugin = makeSafePlugin();
  }
  if (!esx && files.some(needsEsx)) esx = (await import('eslint-plugin-es-x')).default;
  const parsers = {};
  for (const kind of new Set(files.map((f) => f.kind))) {
    if (COMPONENT[kind]) parsers[kind] = await import(COMPONENT[kind].module);
  }
  return parsers;
}

/**
 * @param files {{path: string, kind?: string, sourceType: string, typeAware: boolean, ts: boolean, cjs?: boolean, esx?: string[]}[]}
 * @param parsers what {@link loadFor} loaded for them
 */
export function buildConfig(root, files, parsers = {}) {
  if (files.some(needsTsEslint) && !tseslint) throw new Error('typescript-eslint was not loaded for these files (loadFor)');
  if (files.some(needsEsx) && !esx) throw new Error('eslint-plugin-es-x was not loaded for these files (loadFor)');
  const groups = new Map();
  for (const f of files) {
    const kind = f.kind ?? (f.ts ? 'ts' : 'js');
    const key = `${kind}|${f.ts}|${f.sourceType}|${f.typeAware}|${Boolean(f.cjs)}|${(f.esx ?? []).join(',')}`;
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push({ ...f, kind });
  }
  const config = [
    {
      // Inline eslint-disable comments never hide a finding: only modern-tara.toml waives.
      linterOptions: { noInlineConfig: true, reportUnusedDisableDirectives: 'off', reportUnusedInlineConfigs: 'off' },
    },
  ];
  for (const group of groups.values()) {
    const { ts, sourceType, typeAware, esx: esxList, kind, cjs } = group[0];
    const component = COMPONENT[kind];
    let languageOptions;
    if (component) {
      if (!parsers[kind]) throw new Error(`${component.module} was not loaded for the ${kind} files`);
      languageOptions = { ecmaVersion: 'latest', sourceType: 'module', parser: parsers[kind], parserOptions: component.parserOptions() };
    } else if (ts) {
      languageOptions = {
        parser: tseslint.parser,
        sourceType: 'module',
        parserOptions: typeAware ? { projectService: true, tsconfigRootDir: root } : {},
      };
    } else {
      languageOptions = {
        ecmaVersion: 'latest',
        sourceType,
        parserOptions: { ecmaFeatures: { jsx: true } },
        ...(sourceType === 'script' ? { globals: COMMONJS_GLOBALS } : {}),
      };
    }
    const rules = rulesFor({ ts, typeAware, esx: esxList, sourceType, kind, cjs });
    const files = matcher(root, group.map((f) => f.path));
    config.push({
      files: [files],
      ...(kind === 'astro' ? { processor: astroProcessor(parsers.astro) } : {}),
      languageOptions,
      plugins: ts ? { unicorn, '@typescript-eslint': tseslint.plugin, [SAFE_NAMESPACE]: safePlugin } : withEsx({ unicorn }, esxList),
      rules,
    });
    if (kind === 'astro') {
      // The client scripts of these files, with the same rules: bundled ones
      // with TypeScript's parser; inline ones as the plain JavaScript they
      // stay, and a classic inline script without the module-only rules.
      const block = (name) => (p) => ASTRO_BLOCK.test(p) && name.test(p) && files(p.replace(/[\\/]\d+_[^\\/]+$/, ''));
      const classicRules = { ...rules };
      for (const r of MODULE_ONLY) classicRules[`unicorn/${r}`] = 'off';
      const plugins = withEsx({ unicorn }, esxList);
      config.push(
        { files: [block(/_script\d+\.ts$/i)], languageOptions: { parser: tseslint.parser, sourceType: 'module' }, plugins, rules },
        { files: [block(/_inline\d+\.mjs$/i)], languageOptions: { ecmaVersion: 'latest', sourceType: 'module' }, plugins, rules },
        { files: [block(/_inline\d+\.js$/i)], languageOptions: { ecmaVersion: 'latest', sourceType: 'script' }, plugins, rules: classicRules },
      );
    }
  }
  return config;
}
