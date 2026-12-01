import {
  SignJWT,
  createLocalJWKSet,
  errors,
  exportJWK,
  generateKeyPair,
  type CryptoKey,
  type JSONWebKeySet,
  type JWTVerifyGetKey
} from 'jose';
import { afterEach, beforeAll, describe, expect, test, vi } from 'vitest';
import { authorizeDashboardRequest } from './access';

const audience = 'a'.repeat(64);
const issuer = 'https://cloudlease.cloudflareaccess.com';
const email = 'operator@example.com';
const keyId = 'access-test-key';

let privateKey: CryptoKey;
let trustedKeys: JWTVerifyGetKey;

afterEach(() => vi.unstubAllEnvs());

beforeAll(async () => {
  const generated = await generateKeyPair('RS256');
  privateKey = generated.privateKey;
  const publicKey = await exportJWK(generated.publicKey);
  const keySet: JSONWebKeySet = {
    keys: [{ ...publicKey, alg: 'RS256', kid: keyId, use: 'sig' }]
  };
  trustedKeys = createLocalJWKSet(keySet);
});

function event(
  token?: string,
  overrides: Partial<NonNullable<App.Platform['env']>> = {},
  url = 'https://dashboard.example.com/'
) {
  const headers = new Headers();
  if (token) headers.set('cf-access-jwt-assertion', token);

  return {
    platform: {
      env: {
        CLOUDLEASE_ACCESS_AUD: audience,
        CLOUDLEASE_ACCESS_EMAIL: email,
        CLOUDLEASE_ACCESS_TEAM_DOMAIN: issuer,
        ...overrides
      }
    },
    request: new Request(url, { headers }),
    url: new URL(url)
  };
}

async function token(
  claims: Record<string, unknown> = {},
  signingKey: CryptoKey = privateKey
): Promise<string> {
  const now = Math.floor(Date.now() / 1_000);

  return new SignJWT({
    aud: [audience],
    email,
    exp: now + 60,
    iat: now,
    iss: issuer,
    nbf: now - 1,
    type: 'app',
    ...claims
  })
    .setProtectedHeader({ alg: 'RS256', kid: keyId })
    .sign(signingKey);
}

describe('dashboard Access authorization', () => {
  test('accepts the configured GitHub identity', async () => {
    const response = await authorizeDashboardRequest(
      event(await token({ email: 'OPERATOR@example.com' })),
      () => trustedKeys
    );

    expect(response).toBeNull();
  });

  test.each(['/', '/api/queues'])('rejects a missing token for %s', async (path) => {
    const response = await authorizeDashboardRequest(
      event(undefined, {}, `https://dashboard.example.com${path}`),
      () => trustedKeys
    );

    expect(response?.status).toBe(403);
    await expect(response?.text()).resolves.toBe('Access denied');
  });

  test.each([
    ['issuer', { iss: 'https://other.cloudflareaccess.com' }],
    ['audience', { aud: ['b'.repeat(64)] }],
    ['email', { email: 'someone@example.com' }],
    ['token type', { type: 'org' }],
    ['expiry', { exp: 1 }],
    ['not-before time', { nbf: Math.floor(Date.now() / 1_000) + 600 }]
  ])('rejects a token with the wrong %s', async (_label, claims) => {
    const response = await authorizeDashboardRequest(event(await token(claims)), () => trustedKeys);

    expect(response?.status).toBe(403);
  });

  test('rejects a token with an untrusted signature', async () => {
    const untrusted = await generateKeyPair('RS256');
    const response = await authorizeDashboardRequest(
      event(await token({}, untrusted.privateKey)),
      () => trustedKeys
    );

    expect(response?.status).toBe(403);
  });

  test.each([
    ['missing audience', { CLOUDLEASE_ACCESS_AUD: undefined }],
    ['invalid audience', { CLOUDLEASE_ACCESS_AUD: 'not-an-audience' }],
    ['invalid email', { CLOUDLEASE_ACCESS_EMAIL: 'not-an-email' }],
    ['non-Cloudflare issuer', { CLOUDLEASE_ACCESS_TEAM_DOMAIN: 'https://example.com' }],
    ['insecure issuer', { CLOUDLEASE_ACCESS_TEAM_DOMAIN: 'http://cloudlease.cloudflareaccess.com' }]
  ])('fails closed for %s', async (_label, overrides) => {
    const response = await authorizeDashboardRequest(
      event(await token(), overrides),
      () => trustedKeys
    );

    expect(response?.status).toBe(503);
    await expect(response?.text()).resolves.toBe('Dashboard unavailable');
  });

  test('reports an unavailable signing-key service', async () => {
    const unavailable: JWTVerifyGetKey = async () => {
      throw new errors.JWKSTimeout();
    };
    const response = await authorizeDashboardRequest(event(await token()), () => unavailable);

    expect(response?.status).toBe(503);
  });

  test.each(['http://localhost:5173/', 'http://127.0.0.1:4173/', 'http://[::1]:5173/'])(
    'allows local development at %s without Access configuration',
    async (url) => {
      const response = await authorizeDashboardRequest(
        event(
          undefined,
          {
            CLOUDLEASE_ACCESS_AUD: undefined,
            CLOUDLEASE_ACCESS_EMAIL: undefined,
            CLOUDLEASE_ACCESS_TEAM_DOMAIN: undefined
          },
          url
        ),
        () => trustedKeys
      );

      expect(response).toBeNull();
    }
  );

  test.each([
    'http://10.0.0.2:5173/',
    'http://100.64.0.2:5173/',
    'http://172.16.0.2:5173/',
    'http://192.168.1.2:5173/',
    'http://[fd00::2]:5173/',
    'http://[fe80::2]:5173/'
  ])('allows Vite development from the private network at %s', async (url) => {
    const response = await authorizeDashboardRequest(
      event(
        undefined,
        {
          CLOUDLEASE_ACCESS_AUD: undefined,
          CLOUDLEASE_ACCESS_EMAIL: undefined,
          CLOUDLEASE_ACCESS_TEAM_DOMAIN: undefined
        },
        url
      ),
      () => trustedKeys
    );

    expect(response).toBeNull();
  });

  test('does not allow insecure Vite development from a public address', async () => {
    const response = await authorizeDashboardRequest(
      event(
        undefined,
        {
          CLOUDLEASE_ACCESS_AUD: undefined,
          CLOUDLEASE_ACCESS_EMAIL: undefined,
          CLOUDLEASE_ACCESS_TEAM_DOMAIN: undefined
        },
        'http://203.0.113.2:5173/'
      ),
      () => trustedKeys
    );

    expect(response?.status).toBe(503);
  });

  test.each(['http://127.0.0.1:4173/', 'http://192.168.1.2:5173/'])(
    'does not include the insecure development exception in production at %s',
    async (url) => {
      vi.stubEnv('DEV', false);
      const response = await authorizeDashboardRequest(
        event(
          undefined,
          {
            CLOUDLEASE_ACCESS_AUD: undefined,
            CLOUDLEASE_ACCESS_EMAIL: undefined,
            CLOUDLEASE_ACCESS_TEAM_DOMAIN: undefined
          },
          url
        ),
        () => trustedKeys
      );

      expect(response?.status).toBe(503);
    }
  );

  test('does not treat HTTPS on a loopback hostname as local development', async () => {
    const response = await authorizeDashboardRequest(
      event(
        undefined,
        {
          CLOUDLEASE_ACCESS_AUD: undefined,
          CLOUDLEASE_ACCESS_EMAIL: undefined,
          CLOUDLEASE_ACCESS_TEAM_DOMAIN: undefined
        },
        'https://localhost/'
      ),
      () => trustedKeys
    );

    expect(response?.status).toBe(503);
  });
});
