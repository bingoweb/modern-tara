// stylelint config owned by modern-tara. Core rules flag old forms (kind
// "modern"); plugin/use-baseline flags features the target browsers may
// lack (kind "baseline"). Logical properties: plain .css gets @eslint/css's
// prefer-logical-properties (in the driver), and scss, less and <style>
// blocks the rule below, which gives the same rule id and messages for the
// same declarations. stylelint's own property-layout-mappings and
// value-keyword-layout-mappings (since 17) have other ids, messages and
// options, so waivers and confidence would differ by file kind; they are not
// used. The rule reports through utils.report and imports no postcss
// (stylelint 18). Style-only rules are left out because they do
// not move code to a newer construct: alpha-value-notation (number vs. percent)
// and shorthand-property-no-redundant-values (redundancy).
// declaration-block-no-redundant-longhand-properties stays: modern-tara keeps
// its findings only for shorthands newer than their longhands (inset, gap,
// place-*, margin-block, ...), with low confidence.

import stylelint from 'stylelint';

export const LOGICAL_RULE = 'css/prefer-logical-properties';

// @eslint/css 2.0.1's prefer-logical-properties replacements (properties and
// first-identifier values); the `properties` option keeps the ones checked.
const PROPERTIES = new Map([
  ['bottom', 'inset-block-end'],
  ['border-bottom', 'border-block-end'],
  ['border-bottom-color', 'border-block-end-color'],
  ['border-bottom-left-radius', 'border-end-start-radius'],
  ['border-bottom-right-radius', 'border-end-end-radius'],
  ['border-bottom-style', 'border-block-end-style'],
  ['border-bottom-width', 'border-block-end-width'],
  ['border-left', 'border-inline-start'],
  ['border-left-color', 'border-inline-start-color'],
  ['border-left-style', 'border-inline-start-style'],
  ['border-left-width', 'border-inline-start-width'],
  ['border-right', 'border-inline-end'],
  ['border-right-color', 'border-inline-end-color'],
  ['border-right-style', 'border-inline-end-style'],
  ['border-right-width', 'border-inline-end-width'],
  ['border-top', 'border-block-start'],
  ['border-top-color', 'border-block-start-color'],
  ['border-top-left-radius', 'border-start-start-radius'],
  ['border-top-right-radius', 'border-start-end-radius'],
  ['border-top-style', 'border-block-start-style'],
  ['border-top-width', 'border-block-start-width'],
  ['height', 'block-size'],
  ['left', 'inset-inline-start'],
  ['margin-bottom', 'margin-block-end'],
  ['margin-left', 'margin-inline-start'],
  ['margin-right', 'margin-inline-end'],
  ['margin-top', 'margin-block-start'],
  ['max-height', 'max-block-size'],
  ['max-width', 'max-inline-size'],
  ['min-height', 'min-block-size'],
  ['min-width', 'min-inline-size'],
  ['padding-bottom', 'padding-block-end'],
  ['padding-left', 'padding-inline-start'],
  ['padding-right', 'padding-inline-end'],
  ['padding-top', 'padding-block-start'],
  ['right', 'inset-inline-end'],
  ['top', 'inset-block-start'],
  ['width', 'inline-size'],
]);
const VALUES = new Map([
  ['text-align', { left: 'start', right: 'end' }],
  ['resize', { horizontal: 'inline', vertical: 'block' }],
  ['caption-side', { left: 'inline-start', right: 'inline-end' }],
  ['box-orient', { horizontal: 'inline-axis', vertical: 'block-axis' }],
  ['float', { left: 'inline-start', right: 'inline-end' }],
  ['clear', { left: 'inline-start', right: 'inline-end' }],
]);
const messages = stylelint.utils.ruleMessages(LOGICAL_RULE, {
  property: (property, replacement) => `Expected logical property '${replacement}' instead of '${property}'.`,
  value: (value, replacement) => `Expected logical value '${replacement}' instead of '${value}'.`,
});

const logical = stylelint.createPlugin(LOGICAL_RULE, (primary, { properties = [] } = {}) => (root, result) => {
  if (!primary) return;
  const keep = new Set(properties);
  root.walkDecls((decl) => {
    const property = decl.prop.toLowerCase();
    const replacement = PROPERTIES.get(property);
    if (replacement && keep.has(property)) {
      stylelint.utils.report({ ruleName: LOGICAL_RULE, result, node: decl, index: 0, endIndex: decl.prop.length, message: messages.property(decl.prop, replacement) });
    }
    const values = VALUES.get(property);
    // Like @eslint/css: only a value whose first token is an identifier.
    const first = /^([a-z_-][\w-]*)(?=$|[\s!,/])/i.exec(decl.value)?.[1];
    const value = first && values?.[first.toLowerCase()];
    if (value) {
      const index = decl.prop.length + (decl.raws.between ?? ':').length;
      stylelint.utils.report({ ruleName: LOGICAL_RULE, result, node: decl, index, endIndex: index + first.length, message: messages.value(first, value) });
    }
  });
});

/** `logical`: run the rule above (files @eslint/css does not parse); `logicalProperties`: the properties it reports. */
export default function config(useBaseline, available = 'widely', { logical: withLogical = false, logicalProperties = [] } = {}) {
  return {
    plugins: withLogical ? [useBaseline, logical] : [useBaseline],
    rules: {
      'color-function-notation': 'modern',
      'media-feature-range-notation': 'context',
      'declaration-block-no-redundant-longhand-properties': true,
      'property-no-vendor-prefix': true,
      'value-no-vendor-prefix': true,
      'selector-no-vendor-prefix': true,
      'at-rule-no-vendor-prefix': true,
      'media-feature-name-no-vendor-prefix': true,
      'plugin/use-baseline': [true, { available }],
      ...(withLogical ? { [LOGICAL_RULE]: [true, { properties: logicalProperties }] } : {}),
    },
  };
}
