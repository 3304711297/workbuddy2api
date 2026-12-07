import { defineConfig } from 'vitest/config';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import { svelteTesting } from '@testing-library/svelte/vite';
import fs from 'fs';

const pkg = JSON.parse(fs.readFileSync('./package.json', 'utf-8'));

export default defineConfig({
  plugins: [svelte(), svelteTesting()],
  define: {
    __APP_VERSION__: JSON.stringify(pkg.version),
    __GIT_HASH__: JSON.stringify('testsha'),
    __BUILD_FINGERPRINT__: JSON.stringify(`v${pkg.version} testsha`),
  },
  test: {
    environment: 'jsdom',
    passWithNoTests: true,
    setupFiles: ['./tests/setup/vitest-setup.ts'],
    include: ['tests/**/*.test.ts', 'tests/**/*.svelte.test.ts'],
    restoreMocks: true,
    clearMocks: true,
  },
});
