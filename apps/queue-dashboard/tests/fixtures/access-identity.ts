// The Cloudflare Access identity the end-to-end suite pretends to be. The
// values only have to satisfy the shape checks in `src/lib/server/access.ts`:
// a 64-character hexadecimal audience, an email address, and a team domain on
// cloudflareaccess.com. Playwright passes them to `wrangler dev`, and the spec
// signs tokens that carry them.
export const accessAudience = 'e2eacce55e2eacce55e2eacce55e2eacce55e2eacce55e2eacce55e2eacce550';
export const accessEmail = 'e2e@cloudlease.test';
export const accessTeamDomain = 'https://cloudlease-e2e.cloudflareaccess.com';
export const accessPort = 4174;
export const accessOrigin = `http://127.0.0.1:${accessPort}`;
