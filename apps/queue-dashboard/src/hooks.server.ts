import type { Handle } from '@sveltejs/kit';
import { authorizeDashboardRequest } from '$lib/server/access';
import { e2eAccessKeySet } from '$lib/server/access-e2e-jwks';

const SAFE_METHODS = new Set(['GET', 'HEAD', 'OPTIONS']);

// the end-to-end Access suite signs its own tokens, so a build made with
// `--mode e2e-access` trusts a local key set instead of Cloudflare's. Every
// other mode folds this to `undefined` at build time, which keeps the default
// remote key set and drops the test module from the bundle
const jwksFactory = import.meta.env.MODE === 'e2e-access' ? e2eAccessKeySet : undefined;

function secure(response: Response): Response {
  response.headers.set('cache-control', 'no-store');
  response.headers.set('x-content-type-options', 'nosniff');
  response.headers.set('referrer-policy', 'no-referrer');
  response.headers.set('x-frame-options', 'DENY');
  response.headers.set(
    'content-security-policy',
    "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'"
  );
  return response;
}

export const handle: Handle = async ({ event, resolve }) => {
  const denied = await authorizeDashboardRequest(event, jwksFactory);
  if (denied) return secure(denied);

  if (!SAFE_METHODS.has(event.request.method)) {
    const origin = event.request.headers.get('origin');
    if (origin !== event.url.origin) {
      return secure(new Response('Request rejected', { status: 403 }));
    }
  }

  return secure(await resolve(event));
};
