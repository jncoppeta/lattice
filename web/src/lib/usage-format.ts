import type { ProviderUsage, UsageCredits, UsageWindow } from '$lib/types';

export type UsageDisplayMode = 'used' | 'left';

export const HIGH_USAGE_PERCENT = 80;

export const WINDOW_LABELS: Record<UsageWindow['kind'], string> = {
	session: 'Session',
	day: 'Daily',
	week: 'Weekly',
	month: 'Monthly'
};

export function windowLabel(w: UsageWindow): string {
	const base = WINDOW_LABELS[w.kind] ?? w.kind;
	return w.scope ? `${base} · ${w.scope}` : base;
}

export function startedOver(w: UsageWindow, nowMs: number): boolean {
	if (!w.resets_at) return false;
	const t = Date.parse(w.resets_at);
	return Number.isFinite(t) && t <= nowMs;
}

export function formatPct(value: number): string {
	return value > 0 && value < 1 ? `${value.toFixed(1)}%` : `${Math.round(value)}%`;
}

export function shownPercent(w: UsageWindow, mode: UsageDisplayMode, nowMs: number): number {
	if (startedOver(w, nowMs)) return 0;
	return mode === 'left'
		? Math.round(Math.max(0, 100 - w.used_percent) * 10) / 10
		: w.used_percent;
}

export function shownText(w: UsageWindow, mode: UsageDisplayMode, nowMs: number): string {
	if (startedOver(w, nowMs)) return '—';
	const val = formatPct(shownPercent(w, mode, nowMs));
	return mode === 'left' ? `${val} left` : val;
}

export function pickGlanceWindow(
	windows: UsageWindow[] | undefined | null,
	glance: 'session' | 'week'
): UsageWindow | null {
	if (!windows || windows.length === 0) return null;
	const unscoped = windows.find((w) => w.kind === glance && !w.scope);
	if (unscoped) return unscoped;
	const anyKind = windows.find((w) => w.kind === glance);
	if (anyKind) return anyKind;
	return windows.find((w) => !w.scope) ?? windows[0];
}

export function formatResetIn(resetsAt: string | null, nowMs: number): string | null {
	if (!resetsAt) return null;
	const mins = Math.ceil((Date.parse(resetsAt) - nowMs) / 60_000);
	if (!Number.isFinite(mins) || mins <= 0) return null;
	if (mins < 60) return `${mins}m`;
	const hrs = Math.floor(mins / 60);
	if (hrs < 24) return `${hrs}h ${mins % 60}m`;
	return `${Math.floor(hrs / 24)}d ${hrs % 24}h`;
}

export function formatResetAt(resetsAt: string | null): string | undefined {
	if (!resetsAt) return undefined;
	const t = Date.parse(resetsAt);
	if (!Number.isFinite(t)) return undefined;
	try {
		return new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' }).format(t);
	} catch {
		return resetsAt;
	}
}

export function formatCredits(credits: UsageCredits): string {
	const fmtMoney = (amt: number, currency: string) => {
		try {
			return new Intl.NumberFormat(undefined, { style: 'currency', currency }).format(amt);
		} catch {
			return `${amt} ${currency}`;
		}
	};
	if (credits.kind === 'balance') {
		if (credits.unlimited) return 'Unlimited';
		if (credits.balance == null) return 'Available';
		return credits.currency
			? fmtMoney(credits.balance, credits.currency)
			: `${Math.round(credits.balance)} credits`;
	}
	const cur = credits.currency || 'USD';
	if (credits.limit != null) {
		return `${credits.used == null ? '—' : fmtMoney(credits.used, cur)} / ${fmtMoney(credits.limit, cur)}`;
	}
	return credits.used == null ? 'Unlimited' : `${fmtMoney(credits.used, cur)} spent`;
}

export function problemMessage(p: ProviderUsage): string | null {
	if (!p.problem) return null;
	if (p.problem === 'expired') return `Sign-in expired. Open ${p.name} to renew.`;
	if (p.problem === 'rate_limited') return `${p.name} rate-limited. Showing last numbers.`;
	if (p.problem === 'locked') return 'Keychain holding this sign-in is locked.';
	if (p.failure === 'timeout') return `${p.name} took too long to answer.`;
	if (p.failure === 'network') return `Could not connect to ${p.name}.`;
	if (p.failure === 'upstream') return `${p.name} is temporarily unavailable.`;
	return `Could not read ${p.name} usage.`;
}

export function formatUpdatedAgo(serverTime: string | null | undefined, nowMs: number): string {
	const ts = serverTime ? Date.parse(serverTime) : 0;
	if (!Number.isFinite(ts) || ts <= 0) return '';
	const secs = Math.max(0, Math.floor((nowMs - ts) / 1000));
	if (secs < 10) return 'Live';
	if (secs < 60) return `${secs}s ago`;
	const mins = Math.floor(secs / 60);
	return `${mins}m ago`;
}
