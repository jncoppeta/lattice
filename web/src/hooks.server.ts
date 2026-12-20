import type { Handle } from '@sveltejs/kit';

/**
 * Prevent browsers and intermediate proxies (Cloudflare, Nginx, mobile browsers)
 * from caching the SPA HTML shell (`/`). Immutable JS/CSS assets under
 * `/_app/immutable/*` are served separately with long-lived immutable caching,
 * so ensuring HTML is always revalidated guarantees fresh chunk hashes after
 * every Web UI update and eliminates stale-chunk reload loops.
 */
export const handle: Handle = async ({ event, resolve }) => {
	const response = await resolve(event);
	const contentType = response.headers.get('content-type') || '';
	if (contentType.includes('text/html')) {
		response.headers.set('cache-control', 'no-store, no-cache, must-revalidate');
		response.headers.set('pragma', 'no-cache');
		response.headers.set('expires', '0');
	}
	return response;
};
