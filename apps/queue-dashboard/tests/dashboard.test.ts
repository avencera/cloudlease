import { expect, test, type Page, type Route } from '@playwright/test';

const queueId = '018f3f8a-7e4b-7cc8-9d5f-8a7b6c5d4e3f';
const finishedQueueId = '018f3f8a-7e4b-7cc8-9d5f-8a7b6c5d4e40';
const secondQueueId = '018f3f8a-7e4b-7cc8-9d5f-8a7b6c5d4e42';
const now = 1_700_000_000;

type RequeueEligibility =
  | { state: 'open' }
  | { state: 'closed'; reason: 'cancelled' | 'deadline_passed' | 'managed_pool_drained' };

const status = {
  claim_mode: 'open',
  max_active_leases: 12,
  requeue: { state: 'open' } as RequeueEligibility,
  summary: {
    queue_id: queueId,
    state: 'active',
    total_units: 100,
    pending_units: 44,
    leased_units: 6,
    completed_units: 48,
    failed_units: 2,
    cancelled_units: 0,
    reschedule_count: 1,
    attempt_count: 57,
    active_workers: 1,
    stale_workers: 0,
    aggregate_rate: 4.5,
    eta_seconds: 12
  },
  workers: [
    {
      worker_id: 'worker-1',
      state: 'active',
      last_seen_unix_seconds: now,
      active_unit_id: 'unit-running',
      active_lease_id: 'a'.repeat(32),
      progress: { completed_units: 4, total_units: 10, rate: 1.25 }
    }
  ]
};

function overviewStatus(value: {
  claim_mode: string;
  max_active_leases: number;
  summary: unknown;
}) {
  return {
    claim_mode: value.claim_mode,
    max_active_leases: value.max_active_leases,
    summary: value.summary
  };
}

const units = {
  queue_id: queueId,
  units: [
    {
      unit_id: 'unit-failed',
      ordinal: 1,
      attempt_count: 2,
      updated_at_unix_seconds: now,
      status: {
        state: 'failed',
        failure: { category: 'handler_failed', reason: 'process exited' }
      }
    }
  ],
  next_after_ordinal: null
};

const catalogEntry = {
  queue_id: queueId,
  label: 'Nightly export',
  registered_at_unix_seconds: now,
  updated_at_unix_seconds: now,
  operations: {
    result_export: {
      state: 'running',
      completed_items: 708,
      total_items: 2_250,
      updated_at_unix_seconds: now
    },
    provider_cleanup: null
  }
};

const secondCatalogEntry = {
  ...catalogEntry,
  queue_id: secondQueueId,
  label: 'Hourly index'
};

type MockHandlers = {
  requeue?: (route: Route) => Promise<void>;
  leaseLimit?: (route: Route) => Promise<void>;
  claimMode?: (route: Route) => Promise<void>;
  status?: typeof status;
  overviewEntries?: Array<typeof catalogEntry>;
  onOverview?: () => void;
  onStatus?: () => void;
  statusFailure?: () => boolean;
};

async function mockApi(page: Page, handlers: MockHandlers = {}): Promise<void> {
  const statusValue = handlers.status ?? status;
  await page.route('**/api/**', async (route) => {
    const url = new URL(route.request().url());
    if (url.pathname === '/api/queue-overviews' && route.request().method() === 'GET') {
      handlers.onOverview?.();
      await route.fulfill({
        json: {
          queues: (handlers.overviewEntries ?? [catalogEntry]).map((entry) => ({
            entry,
            status: overviewStatus(statusValue),
            status_error: null
          })),
          next_before_queue_id: null
        }
      });
      return;
    }
    if (url.pathname === '/api/queues' && route.request().method() === 'GET') {
      await route.fulfill({
        json: {
          queues: [catalogEntry],
          next_before_queue_id: null
        }
      });
      return;
    }
    if (url.pathname === `/api/queues/${queueId}` && route.request().method() === 'GET') {
      await route.fulfill({ json: catalogEntry });
      return;
    }
    if (url.pathname.endsWith('/status')) {
      handlers.onStatus?.();
      if (handlers.statusFailure?.()) {
        await route.fulfill({
          status: 502,
          json: {
            error: 'upstream_unavailable',
            message: 'The queue service is not available.',
            retryable: true,
            outcome: 'settled'
          }
        });
        return;
      }
      await route.fulfill({ json: statusValue });
      return;
    }
    if (url.pathname.endsWith('/units')) {
      await route.fulfill({ json: units });
      return;
    }
    if (url.pathname.endsWith('/requeue') && handlers.requeue) {
      await handlers.requeue(route);
      return;
    }
    if (url.pathname.endsWith('/max-active-leases') && handlers.leaseLimit) {
      await handlers.leaseLimit(route);
      return;
    }
    if (url.pathname.endsWith('/claim-mode') && handlers.claimMode) {
      await handlers.claimMode(route);
      return;
    }
    await route.fulfill({ status: 404, json: { error: 'not_found', message: 'Not found' } });
  });
}

test('shows registered queue health', async ({ page }) => {
  let overviewRequests = 0;
  let statusRequests = 0;
  await mockApi(page, {
    overviewEntries: [catalogEntry, secondCatalogEntry],
    onOverview: () => overviewRequests++,
    onStatus: () => statusRequests++
  });
  const response = await page.goto('/');

  expect(response?.headers()['cache-control']).toBe('no-store');
  expect(response?.headers()['x-frame-options']).toBe('DENY');
  await expect(page.getByRole('heading', { name: 'Cloudlease Queue' })).toBeVisible();
  await expect(page.getByRole('link', { name: 'Nightly export' })).toBeVisible();
  await expect(page.getByRole('link', { name: 'Hourly index' })).toBeVisible();
  await expect(page.getByText('48 of 100 units').first()).toBeVisible();
  await expect(page.getByText('4.5/s').first()).toBeVisible();
  await expect(page.getByText('Result export').first()).toBeVisible();
  await expect(page.getByText('708 processed').first()).toBeVisible();
  await expect(page.getByText('Stale', { exact: true }).first()).toBeVisible();
  await expect(page.getByText(/No progress update for/).first()).toBeVisible();
  // claim mode is a control on the queue page, not a second state on the list
  await expect(page.getByText('Claims open')).toBeHidden();
  expect(overviewRequests).toBe(1);
  expect(statusRequests).toBe(0);
});

test('rejects unsafe API requests without same-origin proof', async ({ request }) => {
  const response = await request.post(`/api/queues/${queueId}/cancel`, {
    data: { mutation_id: '01912345-6789-7abc-8def-0123456789ac' }
  });

  expect(response.status()).toBe(403);
  expect(await response.text()).toBe('Request rejected');
  expect(response.headers()['cache-control']).toBe('no-store');
});

test('opens on the active queues and clears only finished registrations', async ({ page }) => {
  const finishedEntry = {
    ...catalogEntry,
    queue_id: finishedQueueId,
    label: 'Old export',
    operations: { result_export: null, provider_cleanup: null }
  };
  const finishedStatus = {
    claim_mode: 'open',
    max_active_leases: 12,
    summary: {
      ...status.summary,
      queue_id: finishedQueueId,
      state: 'completed',
      pending_units: 0,
      leased_units: 0,
      completed_units: 100,
      failed_units: 0,
      active_workers: 0,
      aggregate_rate: null,
      eta_seconds: null
    },
    workers: []
  };
  let entries = [catalogEntry, finishedEntry];
  let removedQueueId: string | null = null;

  await page.route('**/api/**', async (route) => {
    const url = new URL(route.request().url());
    if (url.pathname === '/api/queue-overviews' && route.request().method() === 'GET') {
      await route.fulfill({
        json: {
          queues: entries.map((entry) => ({
            entry,
            status: overviewStatus(entry.queue_id === finishedQueueId ? finishedStatus : status),
            status_error: null
          })),
          next_before_queue_id: null
        }
      });
      return;
    }
    if (
      url.pathname === `/api/queues/${finishedQueueId}` &&
      route.request().method() === 'DELETE'
    ) {
      removedQueueId = finishedQueueId;
      entries = [catalogEntry];
      await route.fulfill({ json: { queue_id: finishedQueueId, removed: true } });
      return;
    }
    await route.fulfill({ status: 404, json: { error: 'not_found', message: 'Not found' } });
  });
  await page.goto('/');

  // the plain address keeps finished work out of the way
  await expect(page.getByRole('link', { name: 'Nightly export' })).toBeVisible();
  await expect(page.getByText('Old export')).toBeHidden();

  await page.getByRole('link', { name: /All queues/ }).click();
  await expect(page).toHaveURL(/filter=all/);
  await expect(page.getByRole('link', { name: 'Old export' })).toBeVisible();

  await page.getByRole('button', { name: 'Clear finished (1)' }).click();
  await expect(page.getByText('Queue results remain in storage.')).toBeVisible();
  await page.getByRole('button', { name: 'Clear 1 queue' }).click();

  await expect.poll(() => removedQueueId).toBe(finishedQueueId);
  await expect(page.getByText('Old export')).toBeHidden();
});

test('offers a bulk clear that follows the selected filter', async ({ page }) => {
  const failedQueueId = '018f3f8a-7e4b-7cc8-9d5f-8a7b6c5d4e41';
  const entryFor = (id: string, label: string) => ({
    ...catalogEntry,
    queue_id: id,
    label,
    operations: { result_export: null, provider_cleanup: null }
  });
  const statusFor = (id: string, state: string) => ({
    claim_mode: 'open',
    max_active_leases: 12,
    summary: {
      ...status.summary,
      queue_id: id,
      state,
      pending_units: 0,
      leased_units: 0,
      completed_units: 100,
      failed_units: state === 'failed' ? 4 : 0,
      active_workers: 0,
      stale_workers: 0,
      aggregate_rate: null,
      eta_seconds: null
    },
    workers: []
  });
  // the running queue has failed units, so it needs an operator and still runs
  let entries = [
    catalogEntry,
    entryFor(failedQueueId, 'Import backfill'),
    entryFor(finishedQueueId, 'Old export')
  ];
  const removedQueueIds: string[] = [];

  await page.route('**/api/**', async (route) => {
    const url = new URL(route.request().url());
    const method = route.request().method();
    if (url.pathname === '/api/queue-overviews' && method === 'GET') {
      await route.fulfill({
        json: {
          queues: entries.map((entry) => ({
            entry,
            status:
              entry.queue_id === failedQueueId
                ? overviewStatus(statusFor(failedQueueId, 'failed'))
                : entry.queue_id === finishedQueueId
                  ? overviewStatus(statusFor(finishedQueueId, 'completed'))
                  : overviewStatus(status),
            status_error: null
          })),
          next_before_queue_id: null
        }
      });
      return;
    }
    const removal = /^\/api\/queues\/([0-9a-f-]+)$/.exec(url.pathname);
    if (removal && method === 'DELETE') {
      const removedId = removal[1];
      removedQueueIds.push(removedId);
      entries = entries.filter((entry) => entry.queue_id !== removedId);
      await route.fulfill({ json: { queue_id: removedId, removed: true } });
      return;
    }
    await route.fulfill({ status: 404, json: { error: 'not_found', message: 'Not found' } });
  });
  await page.goto('/');

  // a running queue cannot be cleared, so the active view offers no bulk action
  await expect(page.getByRole('link', { name: 'Nightly export' })).toBeVisible();
  await expect(page.getByRole('button', { name: /^Clear/ })).toHaveCount(0);

  await page.getByRole('link', { name: /Needs attention/ }).click();
  await expect(page.getByRole('link', { name: 'Import backfill' })).toBeVisible();
  await page.getByRole('button', { name: 'Clear ended (1)' }).click();
  await expect(page.getByText('1 ended queue registration')).toBeVisible();
  await page.getByRole('button', { name: 'Clear 1 queue' }).click();

  // the failed queue goes; the running queue beside it stays
  await expect.poll(() => removedQueueIds).toEqual([failedQueueId]);
  await expect(page.getByRole('button', { name: /^Clear/ })).toHaveCount(0);
  await expect(page.getByRole('link', { name: 'Nightly export' })).toBeVisible();

  await page.getByRole('link', { name: /Finished/ }).click();
  await expect(page.getByRole('button', { name: 'Clear finished (1)' })).toBeVisible();
});

test('does not classify a queue from a stale status', async ({ page }) => {
  const healthyStatus = { ...status, summary: { ...status.summary, failed_units: 0 } };
  let overviewRequests = 0;
  let statusRequests = 0;
  await page.route('**/api/**', async (route) => {
    const url = new URL(route.request().url());
    if (url.pathname === '/api/queue-overviews') {
      overviewRequests += 1;
      await route.fulfill({
        json: {
          queues: [
            overviewRequests === 1
              ? { entry: catalogEntry, status: overviewStatus(healthyStatus), status_error: null }
              : {
                  entry: catalogEntry,
                  status: null,
                  status_error: 'Queue status is not available.'
                }
          ],
          next_before_queue_id: null
        }
      });
      return;
    }
    if (url.pathname.endsWith('/status')) statusRequests += 1;
    await route.fulfill({ status: 404, json: { error: 'not_found', message: 'Not found' } });
  });
  await page.goto('/');
  await expect(page.getByRole('heading', { name: 'Active', exact: true })).toBeVisible();

  await page.getByRole('button', { name: 'Refresh' }).click();

  // a queue whose state nobody can confirm belongs with the operator work
  await expect(page.getByText('Status unavailable')).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Needs attention' })).toBeVisible();
  await page.getByRole('link', { name: /Finished/ }).click();
  await expect(page.getByText('Nightly export')).toBeHidden();
  expect(overviewRequests).toBe(2);
  expect(statusRequests).toBe(0);
});

test('shows when new claims are paused', async ({ page }) => {
  await mockApi(page, { status: { ...status, claim_mode: 'paused' } });
  await page.goto(`/queues/${queueId}`);

  await expect(page.getByText('Claims paused')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Resume claims' })).toBeEnabled();
});

test('pauses new claims without touching the leases in progress', async ({ page }) => {
  const currentStatus = { ...status, claim_mode: 'open' };
  let requestBody: unknown;
  await mockApi(page, {
    status: currentStatus,
    claimMode: async (route) => {
      requestBody = route.request().postDataJSON();
      currentStatus.claim_mode = 'paused';
      await route.fulfill({
        json: {
          mutation_id: (requestBody as { mutation_id: string }).mutation_id,
          claim_mode: 'paused'
        }
      });
    }
  });
  await page.goto(`/queues/${queueId}`);

  await page.getByRole('button', { name: 'Pause claims' }).click();

  await expect.poll(() => requestBody).not.toBeUndefined();
  expect(requestBody).toMatchObject({ claim_mode: 'paused' });
  expect((requestBody as { mutation_id: string }).mutation_id).toMatch(
    /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
  );
  await expect(page.getByRole('button', { name: 'Resume claims' })).toBeVisible();
});

test('omits the claim control on a queue that no requeue can revive', async ({ page }) => {
  await mockApi(page, {
    status: {
      ...status,
      summary: { ...status.summary, state: 'completed', pending_units: 0, leased_units: 0 }
    }
  });
  await page.goto(`/queues/${queueId}`);

  await expect(page.getByRole('button', { name: 'Refresh' })).toBeVisible();
  await expect(page.getByRole('button', { name: /claims/i })).toHaveCount(0);
  await expect(page.getByText('Claims open')).toHaveCount(0);
});

test('selects and requeues a failed unit', async ({ page }) => {
  let requestBody: unknown;
  await mockApi(page, {
    requeue: async (route) => {
      requestBody = route.request().postDataJSON();
      await route.fulfill({
        json: {
          mutation_id: (requestBody as { mutation_id: string }).mutation_id,
          requeued_units: 1
        }
      });
    }
  });
  await page.goto(`/queues/${queueId}`);

  await expect(page.getByText('Work units', { exact: true })).toBeVisible();
  await page.getByRole('checkbox', { name: 'Select unit-failed' }).click();
  await page.getByRole('button', { name: 'Requeue selected' }).click();

  await expect.poll(() => requestBody).not.toBeUndefined();
  expect(requestBody).toMatchObject({ unit_ids: ['unit-failed'] });
  expect((requestBody as { mutation_id: string }).mutation_id).toMatch(
    /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
  );
});

test('offers no requeue on a queue that would answer queue_closed', async ({ page }) => {
  await mockApi(page, {
    status: {
      ...status,
      summary: { ...status.summary, state: 'failed', pending_units: 0, leased_units: 0 },
      requeue: { state: 'closed', reason: 'managed_pool_drained' }
    }
  });
  await page.goto(`/queues/${queueId}`);

  await expect(page.getByTestId('requeue-hint')).toHaveText(
    'Filter and inspect units. Its managed pool has stopped for good, so no worker could claim requeued units.'
  );
  await expect(page.getByRole('checkbox', { name: 'Select unit-failed' })).toBeDisabled();
  await expect(page.getByRole('button', { name: 'Requeue selected' })).toHaveCount(0);
});

test('stops offering requeue while the queue status cannot be read', async ({ page }) => {
  let failing = false;
  await mockApi(page, { statusFailure: () => failing });
  await page.goto(`/queues/${queueId}`);
  const checkbox = page.getByRole('checkbox', { name: 'Select unit-failed' });
  await expect(checkbox).toBeEnabled();

  failing = true;
  await page.getByRole('button', { name: 'Refresh' }).click();
  await expect(page.getByTestId('requeue-hint')).toHaveText(
    'Filter and inspect units. Requeue waits for a current queue status.'
  );
  await expect(checkbox).toBeDisabled();
});

test('starts another operation after a requeue that never reached the queue', async ({ page }) => {
  let requeueAttempts = 0;
  let claimModeBody: unknown;
  await mockApi(page, {
    requeue: async (route) => {
      requeueAttempts += 1;
      await route.fulfill({
        status: 502,
        json: {
          error: 'upstream_unavailable',
          message: 'The queue service is not available.',
          retryable: true,
          outcome: 'not_sent'
        }
      });
    },
    claimMode: async (route) => {
      claimModeBody = route.request().postDataJSON();
      await route.fulfill({
        json: {
          mutation_id: (claimModeBody as { mutation_id: string }).mutation_id,
          claim_mode: 'paused'
        }
      });
    }
  });
  await page.goto(`/queues/${queueId}`);

  await page.getByRole('checkbox', { name: 'Select unit-failed' }).click();
  await page.getByRole('button', { name: 'Requeue selected' }).click();
  await expect(page.getByText('The queue service is not available.')).toBeVisible();
  expect(requeueAttempts).toBe(1);
  await expect(page.getByRole('button', { name: 'Retry operation' })).toHaveCount(0);

  // nothing was sent, so the page does not insist on retrying the requeue first
  await page.getByRole('button', { name: 'Pause claims' }).click();
  await expect.poll(() => claimModeBody).toMatchObject({ claim_mode: 'paused' });
});

test('keeps a requeue with a lost answer ahead of any other operation', async ({ page }) => {
  let claimModeRequests = 0;
  await mockApi(page, {
    requeue: async (route) => {
      await route.fulfill({
        status: 502,
        json: {
          error: 'upstream_unavailable',
          message: 'The queue service is not available.',
          retryable: true,
          outcome: 'unknown'
        }
      });
    },
    claimMode: async (route) => {
      claimModeRequests += 1;
      await route.fulfill({ status: 500, json: { error: 'unexpected', message: 'unexpected' } });
    }
  });
  await page.goto(`/queues/${queueId}`);

  await page.getByRole('checkbox', { name: 'Select unit-failed' }).click();
  await page.getByRole('button', { name: 'Requeue selected' }).click();
  await expect(page.getByText('The queue service is not available.')).toBeVisible();

  await page.getByRole('button', { name: 'Pause claims' }).click();
  await expect(
    page.getByText(
      'Another operation has an unknown outcome. Retry that operation before you start a new one.'
    )
  ).toBeVisible();
  expect(claimModeRequests).toBe(0);
});

test('changes the active lease limit for a running queue', async ({ page }) => {
  const currentStatus = { ...status, max_active_leases: 4 };
  let requestBody: unknown;
  await mockApi(page, {
    status: currentStatus,
    leaseLimit: async (route) => {
      requestBody = route.request().postDataJSON();
      currentStatus.max_active_leases = 8;
      await route.fulfill({
        json: {
          mutation_id: (requestBody as { mutation_id: string }).mutation_id,
          max_active_leases: 8
        }
      });
    }
  });
  await page.goto(`/queues/${queueId}`);

  await page.getByRole('button', { name: 'Lease limit: 4' }).click();
  await expect(page.getByText('A lower limit does not stop current leases.')).toBeVisible();
  await page.getByLabel('Maximum active leases').fill('8');
  await page.getByRole('button', { name: 'Save limit' }).click();

  await expect.poll(() => requestBody).not.toBeUndefined();
  expect(requestBody).toMatchObject({ max_active_leases: 8 });
  expect((requestBody as { mutation_id: string }).mutation_id).toMatch(
    /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
  );
  await expect(page.getByRole('button', { name: 'Lease limit: 8' })).toBeVisible();
});
