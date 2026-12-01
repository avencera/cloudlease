import { expect, test } from '@playwright/test';
import { SignJWT, type JWK } from 'jose';
import { readFileSync } from 'node:fs';
import { accessAudience, accessEmail, accessTeamDomain } from '../fixtures/access-identity';

// the matching public key ships in the `e2e-access` build only, so a token
// signed here is trusted exactly where Cloudflare Access would sign its own
const signingKey = JSON.parse(
  readFileSync(new URL('../fixtures/access-private.jwk.json', import.meta.url), 'utf8')
) as JWK;

async function accessToken(claims: Record<string, unknown> = {}): Promise<string> {
  const now = Math.floor(Date.now() / 1_000);

  return new SignJWT({
    aud: [accessAudience],
    email: accessEmail,
    exp: now + 60,
    iat: now,
    iss: accessTeamDomain,
    nbf: now - 1,
    type: 'app',
    ...claims
  })
    .setProtectedHeader({ alg: 'RS256', kid: signingKey.kid })
    .sign(signingKey);
}

test('denies a request that carries no Access token', async ({ request }) => {
  const response = await request.get('/');

  expect(response.status()).toBe(403);
  expect(await response.text()).toBe('Access denied');
});

test('denies a token issued for another identity', async ({ request }) => {
  const token = await accessToken({ email: 'someone-else@cloudlease.test' });
  const response = await request.get('/', { headers: { 'cf-access-jwt-assertion': token } });

  expect(response.status()).toBe(403);
  expect(await response.text()).toBe('Access denied');
});

test('denies an expired token', async ({ request }) => {
  const now = Math.floor(Date.now() / 1_000);
  const token = await accessToken({ exp: now - 10, iat: now - 600, nbf: now - 600 });
  const response = await request.get('/', { headers: { 'cf-access-jwt-assertion': token } });

  expect(response.status()).toBe(403);
  expect(await response.text()).toBe('Access denied');
});

test('denies a token that is not an application token', async ({ request }) => {
  const token = await accessToken({ type: 'org' });
  const response = await request.get('/', { headers: { 'cf-access-jwt-assertion': token } });

  expect(response.status()).toBe(403);
  expect(await response.text()).toBe('Access denied');
});

// the control plane binding is dead in this standalone worker, so the page
// behind Access cannot load its data; only the absence of a denial matters
test('admits a validly signed token for the configured identity', async ({ request }) => {
  const response = await request.get('/', {
    headers: { 'cf-access-jwt-assertion': await accessToken() }
  });

  expect(response.status()).not.toBe(403);
  expect(response.status()).not.toBe(503);
  expect(await response.text()).not.toContain('Access denied');
});
