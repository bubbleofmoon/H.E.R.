import js from '@eslint/js';
import jsxA11y from 'eslint-plugin-jsx-a11y';
import reactHooks from 'eslint-plugin-react-hooks';
import globals from 'globals';
import tseslint from 'typescript-eslint';

const ACCESSIBLE_SELECT_ATTRS = new Set(['aria-label', 'aria-labelledby', 'title', 'id']);

function hasNonEmptyAttrValue(attr) {
  const value = attr.value;
  if (!value) return false;
  if (value.type === 'Literal') {
    return typeof value.value === 'string' && value.value.trim().length > 0;
  }
  if (value.type === 'JSXExpressionContainer') {
    const expr = value.expression;
    if (expr.type === 'Literal') {
      return expr.value !== null && expr.value !== '';
    }
    return !(expr.type === 'Identifier' && expr.name === 'undefined');
  }
  return true;
}

function hasEnclosingLabel(node) {
  let current = node.parent;
  while (current) {
    if (
      current.type === 'JSXElement'
      && current.openingElement?.name?.type === 'JSXIdentifier'
      && current.openingElement.name.name === 'label'
    ) {
      return true;
    }
    current = current.parent;
  }
  return false;
}

const selectAccessibleNameRule = {
  meta: {
    type: 'problem',
    docs: {
      description: 'Require every <select> or <Select> element to have an accessible name.',
    },
    schema: [],
  },
  create(context) {
    return {
      JSXOpeningElement(node) {
        if (
          node.name?.type !== 'JSXIdentifier'
          || (node.name.name !== 'select' && node.name.name !== 'Select')
        ) {
          return;
        }
        const hasLabelAttr = node.attributes.some(
          (attr) =>
            attr.type === 'JSXAttribute'
            && attr.name?.type === 'JSXIdentifier'
            && ACCESSIBLE_SELECT_ATTRS.has(attr.name.name)
            && hasNonEmptyAttrValue(attr),
        );
        if (hasLabelAttr || hasEnclosingLabel(node)) {
          return;
        }
        context.report({
          node,
          message:
            '<select>/<Select> must have an accessible name via aria-label, aria-labelledby, id linked to <label htmlFor>, or enclosing <label>.',
        });
      },
    };
  },
};

export default tseslint.config(
  { ignores: ['dist'] },
  {
    files: ['src/**/*.{ts,tsx}'],
    extends: [
      js.configs.recommended,
      ...tseslint.configs.recommended,
      reactHooks.configs.flat.recommended,
      jsxA11y.flatConfigs.recommended,
    ],
    plugins: {
      local: {
        rules: {
          'select-accessible-name': selectAccessibleNameRule,
        },
      },
    },
    rules: {
      'local/select-accessible-name': 'error',
    },
    languageOptions: {
      ecmaVersion: 2022,
      globals: globals.browser,
    },
  },
  {
    files: ['scripts/**/*.mjs'],
    extends: [js.configs.recommended],
    languageOptions: {
      ecmaVersion: 2022,
      sourceType: 'module',
      globals: globals.node,
    },
  },
);
