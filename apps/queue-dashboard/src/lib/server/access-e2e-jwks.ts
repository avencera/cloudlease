import { createLocalJWKSet, type JSONWebKeySet, type JWTVerifyGetKey } from 'jose';
import testKeys from '../../../tests/fixtures/access-public.jwk.json';

// Test-only signing keys for the Access end-to-end suite. `hooks.server.ts`
// reaches this module only under `import.meta.env.MODE === 'e2e-access'`, so
// every other build folds that branch away and tree-shakes the module out.
// Only the public half lives here; the spec holds the private half.
let keySet: JWTVerifyGetKey | undefined;

/** Resolves Access tokens against the checked-in end-to-end test key */
export function e2eAccessKeySet(): JWTVerifyGetKey {
  keySet ??= createLocalJWKSet(testKeys as JSONWebKeySet);
  return keySet;
}
