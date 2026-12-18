// Terminal-first live SPA: disable SSR on `/` so initial HTML shell returns in <2ms
// instead of running 368 kB of server-side component rendering for an empty placeholder.
export const ssr = false;
