import eslint from '@eslint/js';
import prettier from 'eslint-config-prettier';
import svelte from 'eslint-plugin-svelte';
import globals from 'globals';
import ts from 'typescript-eslint';

export default ts.config(
  eslint.configs.recommended,
  ...ts.configs.recommended,
  ...svelte.configs.recommended,
  prettier,
  ...svelte.configs.prettier,
  {
    files: ['**/*.svelte', '**/*.svelte.ts'],
    languageOptions: { parserOptions: { parser: ts.parser } }
  },
  {
    languageOptions: { globals: { ...globals.browser, ...globals.node } },
    rules: { '@typescript-eslint/no-explicit-any': 'error' }
  },
  {
    files: ['src/lib/components/ui/button/button.svelte'],
    rules: { 'svelte/no-navigation-without-resolve': 'off' }
  },
  {
    // the queue list keeps its filter state in the query string, which
    // resolve() cannot express; viewHref() resolves the route itself
    files: ['src/routes/+page.svelte'],
    rules: { 'svelte/no-navigation-without-resolve': 'off' }
  },
  {
    ignores: [
      '.svelte-kit/',
      '.wrangler/',
      'build/',
      'coverage/',
      'playwright-report/',
      'test-results/',
      'worker-configuration.d.ts'
    ]
  }
);
