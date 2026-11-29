import eslint from '@eslint/js';
import tseslint from 'typescript-eslint';
import pluginVue from 'eslint-plugin-vue';
import eslintConfigPrettier from 'eslint-config-prettier';
import globals from 'globals';

export default tseslint.config(
  {
    ignores: [
      'dist/**',
      'coverage/**',
      'node_modules/**',
      // Generated contract mirror and unplugin manifests (P3-086).
      'src/api/types.generated.ts',
      'src/types/auto-imports.d.ts',
      'src/types/components.d.ts',
    ],
  },
  eslint.configs.recommended,
  ...tseslint.configs.recommended,
  // flat/recommended pulls in the readability/hygiene rules the old
  // flat/essential preset skipped (P3-086). vue/no-v-html stays at error: the
  // four statement/editorial bodies are HTML rendered by the API through
  // ammonia (`problems::markdown::render_safe`), so each site carries its own
  // disable comment instead of a blanket opt-out.
  ...pluginVue.configs['flat/recommended'],
  {
    files: ['**/*.vue'],
    rules: {
      // Escalate the preset's warning: a new v-html must be a conscious
      // decision with its trust boundary spelled out (P3-086).
      'vue/no-v-html': 'error',
    },
  },
  {
    files: ['**/*.{js,mjs,ts,vue}'],
    languageOptions: {
      globals: { ...globals.browser, ...globals.node },
    },
  },
  {
    files: ['**/*.vue'],
    languageOptions: {
      parserOptions: { parser: tseslint.parser },
    },
  },
  {
    files: ['**/*.{ts,vue}'],
    rules: {
      '@typescript-eslint/no-unused-vars': [
        'error',
        { argsIgnorePattern: '^_', varsIgnorePattern: '^_', caughtErrorsIgnorePattern: '^_' },
      ],
    },
  },
  eslintConfigPrettier,
);
