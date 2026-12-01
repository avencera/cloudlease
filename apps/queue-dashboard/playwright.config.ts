import { defineConfig, devices } from '@playwright/test';
import {
  accessAudience,
  accessEmail,
  accessOrigin,
  accessPort,
  accessTeamDomain
} from './tests/fixtures/access-identity';

const accessVars = [
  `--var CLOUDLEASE_ACCESS_AUD:${accessAudience}`,
  `--var CLOUDLEASE_ACCESS_EMAIL:${accessEmail}`,
  `--var CLOUDLEASE_ACCESS_TEAM_DOMAIN:${accessTeamDomain}`
].join(' ');

export default defineConfig({
  testDir: './tests',
  fullyParallel: true,
  retries: process.env.CI ? 2 : 0,
  reporter: 'list',
  use: { baseURL: 'http://127.0.0.1:4173', trace: 'on-first-retry' },
  webServer: [
    {
      // Access is only enforced outside development, so this suite needs the
      // built worker. The build runs before the dev server below starts, which
      // keeps two Vite processes out of the same .svelte-kit directory
      command: `pnpm build:e2e-access && wrangler dev --ip 127.0.0.1 --port ${accessPort} ${accessVars}`,
      url: accessOrigin,
      reuseExistingServer: false,
      timeout: 180_000
    },
    {
      command: 'pnpm dev --host 127.0.0.1 --port 4173',
      url: 'http://127.0.0.1:4173',
      reuseExistingServer: !process.env.CI
    }
  ],
  projects: [
    { name: 'chromium', testIgnore: 'access/**', use: { ...devices['Desktop Chrome'] } },
    {
      name: 'access',
      testMatch: 'access/**',
      use: { ...devices['Desktop Chrome'], baseURL: accessOrigin }
    }
  ]
});
