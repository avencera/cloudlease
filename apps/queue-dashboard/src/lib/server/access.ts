import { env } from '$env/dynamic/private';
import { createRemoteJWKSet, errors, jwtVerify, type JWTVerifyGetKey } from 'jose';

type AccessBindings = {
  CLOUDLEASE_ACCESS_AUD?: string;
  CLOUDLEASE_ACCESS_EMAIL?: string;
  CLOUDLEASE_ACCESS_TEAM_DOMAIN?: string;
};

type AccessEvent = {
  platform?: { env?: AccessBindings };
  request: Request;
  url: URL;
};

type LocalConfiguration = { kind: 'local' };

type EnforcedConfiguration = {
  kind: 'enforced';
  audience: string;
  email: string;
  issuer: string;
  jwksUrl: URL;
};

type InvalidConfiguration = { kind: 'invalid' };

type AccessConfiguration = LocalConfiguration | EnforcedConfiguration | InvalidConfiguration;

type JwksFactory = (url: URL) => JWTVerifyGetKey;

const remoteKeySets = new Map<string, JWTVerifyGetKey>();
const LOOPBACK_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]']);
const AUDIENCE_PATTERN = /^[0-9a-f]{64}$/i;
const EMAIL_PATTERN = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;
const INVALID_CREDENTIAL_CODES = new Set([
  'ERR_JOSE_ALG_NOT_ALLOWED',
  'ERR_JWS_INVALID',
  'ERR_JWS_SIGNATURE_VERIFICATION_FAILED',
  'ERR_JWT_CLAIM_VALIDATION_FAILED',
  'ERR_JWT_EXPIRED',
  'ERR_JWT_INVALID',
  'ERR_JWKS_NO_MATCHING_KEY'
]);

function isPrivateIpv4(hostname: string): boolean {
  const segments = hostname.split('.');
  if (
    segments.length !== 4 ||
    segments.some((segment) => !/^\d{1,3}$/.test(segment) || Number(segment) > 255)
  ) {
    return false;
  }

  const octets = segments.map(Number);
  const [first, second] = octets;
  return (
    first === 10 ||
    (first === 100 && second >= 64 && second <= 127) ||
    (first === 169 && second === 254) ||
    (first === 172 && second >= 16 && second <= 31) ||
    (first === 192 && second === 168)
  );
}

function isPrivateIpv6(hostname: string): boolean {
  const address = hostname.replace(/^\[|\]$/g, '').toLowerCase();
  return /^f[cd]/.test(address) || /^fe[89ab]/.test(address);
}

function isInsecureDevelopmentUrl(url: URL): boolean {
  if (!import.meta.env.DEV || url.protocol !== 'http:') return false;
  if (LOOPBACK_HOSTS.has(url.hostname)) return true;

  return isPrivateIpv4(url.hostname) || isPrivateIpv6(url.hostname);
}

function bindings(event: AccessEvent): AccessBindings {
  return {
    CLOUDLEASE_ACCESS_AUD: event.platform?.env?.CLOUDLEASE_ACCESS_AUD ?? env.CLOUDLEASE_ACCESS_AUD,
    CLOUDLEASE_ACCESS_EMAIL:
      event.platform?.env?.CLOUDLEASE_ACCESS_EMAIL ?? env.CLOUDLEASE_ACCESS_EMAIL,
    CLOUDLEASE_ACCESS_TEAM_DOMAIN:
      event.platform?.env?.CLOUDLEASE_ACCESS_TEAM_DOMAIN ?? env.CLOUDLEASE_ACCESS_TEAM_DOMAIN
  };
}

function configuration(event: AccessEvent): AccessConfiguration {
  if (isInsecureDevelopmentUrl(event.url)) return { kind: 'local' };

  const access = bindings(event);
  const audience = access.CLOUDLEASE_ACCESS_AUD?.trim();
  const email = access.CLOUDLEASE_ACCESS_EMAIL?.trim().toLowerCase();
  const teamDomain = access.CLOUDLEASE_ACCESS_TEAM_DOMAIN?.trim();
  if (!audience || !email || !teamDomain) return { kind: 'invalid' };
  if (!AUDIENCE_PATTERN.test(audience) || !EMAIL_PATTERN.test(email)) {
    return { kind: 'invalid' };
  }

  let issuer: URL;
  try {
    issuer = new URL(teamDomain);
  } catch {
    return { kind: 'invalid' };
  }
  if (
    issuer.protocol !== 'https:' ||
    !issuer.hostname.endsWith('.cloudflareaccess.com') ||
    issuer.username ||
    issuer.password ||
    issuer.pathname !== '/' ||
    issuer.search ||
    issuer.hash
  ) {
    return { kind: 'invalid' };
  }

  const normalizedIssuer = issuer.origin;
  return {
    kind: 'enforced',
    audience,
    email,
    issuer: normalizedIssuer,
    jwksUrl: new URL('/cdn-cgi/access/certs', normalizedIssuer)
  };
}

function remoteKeySet(url: URL): JWTVerifyGetKey {
  const existing = remoteKeySets.get(url.href);
  if (existing) return existing;

  const created = createRemoteJWKSet(url, {
    cacheMaxAge: 10 * 60 * 1_000,
    cooldownDuration: 30_000,
    timeoutDuration: 5_000
  });
  remoteKeySets.set(url.href, created);
  return created;
}

function denial(status: 403 | 503): Response {
  return new Response(status === 403 ? 'Access denied' : 'Dashboard unavailable', { status });
}

function isInvalidCredential(error: unknown): boolean {
  if (!(error instanceof errors.JOSEError)) return false;

  return INVALID_CREDENTIAL_CODES.has(error.code);
}

/** Authorizes one dashboard page or API request */
export async function authorizeDashboardRequest(
  event: AccessEvent,
  jwksFactory: JwksFactory = remoteKeySet
): Promise<Response | null> {
  const access = configuration(event);
  if (access.kind === 'local') return null;
  if (access.kind === 'invalid') {
    console.error('Access configuration is invalid');
    return denial(503);
  }

  const token = event.request.headers.get('cf-access-jwt-assertion');
  if (!token) {
    console.error('Access token header is missing');
    return denial(403);
  }

  try {
    const { payload } = await jwtVerify(token, jwksFactory(access.jwksUrl), {
      algorithms: ['RS256'],
      audience: access.audience,
      issuer: access.issuer,
      requiredClaims: ['email', 'exp', 'iat', 'nbf', 'type']
    });
    if (payload.type !== 'app') {
      console.error('Access token has an invalid type');
      return denial(403);
    }
    if (typeof payload.email !== 'string' || payload.email.toLowerCase() !== access.email) {
      console.error('Access token email is not authorized');
      return denial(403);
    }

    return null;
  } catch (error) {
    const code = error instanceof errors.JOSEError ? error.code : 'unknown';
    const reason = error instanceof Error ? error.message : 'unknown';
    console.error(`Access token verification failed code=${code} reason=${reason}`);
    return denial(isInvalidCredential(error) ? 403 : 503);
  }
}
