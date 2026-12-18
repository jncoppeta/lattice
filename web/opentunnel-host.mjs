/**
 * Host OpenTunnel manager powered by `@opentunnel/client`.
 *
 * Enables generating and establishing a real OpenTunnel handshake from the Lattice
 * machine modal (creating a tunnel identity, requesting TLS cert, and attaching the
 * WSS bridge to `127.0.0.1:7330`) as well as inspecting live status or disconnecting.
 */

import { create as createOpenTunnelClient } from '@opentunnel/client'

const DEFAULT_PROFILE = process.env.LATTICE_OPENTUNNEL_PROFILE || 'lattice'

let clientInstance = null
let activeConnection = null
let connectingPromise = null
let state = {
	profile: DEFAULT_PROFILE,
	status: 'idle', // 'idle' | 'connecting' | 'connected' | 'error'
	stage: null,
	hostname: null,
	url: null,
	tunnelId: null,
	error: null,
	updatedAt: null
}

function getClient() {
	if (!clientInstance) {
		clientInstance = createOpenTunnelClient()
	}
	return clientInstance
}

export async function getHostOpenTunnelStatus() {
	try {
		const client = getClient()
		const stored = await client.tunnel.get({ profile: state.profile }).catch(() => undefined)
		const connStatus = activeConnection ? activeConnection.status() : null
		const hostname =
			activeConnection?.tunnel?.hostname || stored?.hostname || state.hostname || null
		const url = activeConnection?.urls?.['@'] || (hostname ? `https://${hostname}` : state.url)
		const tunnelId = activeConnection?.tunnel?.id || stored?.id || state.tunnelId || null
		return {
			profile: state.profile,
			status: activeConnection ? 'connected' : state.status,
			stage: state.stage,
			connected: Boolean(activeConnection),
			has_identity: Boolean(stored || activeConnection),
			tunnel_id: tunnelId,
			hostname,
			url,
			bridge_state: connStatus || null,
			error: state.error,
			updated_at: state.updatedAt
		}
	} catch (err) {
		return {
			profile: state.profile,
			status: 'error',
			stage: state.stage,
			connected: false,
			has_identity: false,
			tunnel_id: state.tunnelId,
			hostname: state.hostname,
			url: state.url,
			bridge_state: null,
			error: err instanceof Error ? err.message : String(err),
			updated_at: state.updatedAt
		}
	}
}

export async function establishHostOpenTunnel({ targetPort = 7330, regenerate = false } = {}) {
	if (connectingPromise && !regenerate) {
		return connectingPromise
	}
	const run = (async () => {
		const client = getClient()
		state = {
			...state,
			status: 'connecting',
			stage: 'starting',
			error: null,
			updatedAt: Date.now()
		}

		if (activeConnection) {
			try {
				await activeConnection.close()
			} catch {
				/* ignore */
			}
			activeConnection = null
		}

		if (regenerate) {
			state.stage = 'removing-old-identity'
			try {
				await client.tunnel.remove({ profile: state.profile })
			} catch {
				/* ignore if none existed */
			}
		}

		try {
			const identity = await client.tunnel.ensure({
				profile: state.profile,
				onProgress: (stage) => {
					state.stage = String(stage)
					state.updatedAt = Date.now()
				}
			})
			state.hostname = identity.hostname
			state.tunnelId = identity.id
			state.url = `https://${identity.hostname}`
			state.stage = 'attaching-bridge'

			const conn = await client.tunnel.connect({
				profile: state.profile,
				routes: { '@': `127.0.0.1:${targetPort}` },
				onEvent: (ev) => {
					if (ev && typeof ev === 'object' && 'type' in ev) {
						state.stage = String(ev.type)
						state.updatedAt = Date.now()
						if (ev.type === 'connected') state.status = 'connected'
						else if (ev.type === 'disconnected' || ev.type === 'reconnecting') {
							state.status = 'connecting'
						} else if (ev.type === 'stopped') {
							if (activeConnection === conn) activeConnection = null
							state.status = 'idle'
						}
					}
				}
			})

			activeConnection = conn
			state = {
				...state,
				status: 'connected',
				stage: 'connected',
				hostname: conn.tunnel.hostname,
				tunnelId: conn.tunnel.id,
				url: conn.urls['@'] || `https://${conn.tunnel.hostname}`,
				error: null,
				updatedAt: Date.now()
			}

			conn.closed.catch(() => {}).finally(() => {
				if (activeConnection === conn) {
					activeConnection = null
					if (state.status === 'connected') state.status = 'idle'
				}
			})

			return getHostOpenTunnelStatus()
		} catch (err) {
			const msg = err instanceof Error ? err.message : String(err)
			state = {
				...state,
				status: 'error',
				error: msg,
				updatedAt: Date.now()
			}
			throw new Error(msg)
		}
	})()

	connectingPromise = run
	try {
		return await run
	} finally {
		if (connectingPromise === run) connectingPromise = null
	}
}

export async function disconnectHostOpenTunnel({ removeIdentity = false } = {}) {
	if (activeConnection) {
		try {
			await activeConnection.close()
		} catch {
			/* ignore */
		}
		activeConnection = null
	}
	if (removeIdentity) {
		try {
			await getClient().tunnel.remove({ profile: state.profile })
			state.hostname = null
			state.tunnelId = null
			state.url = null
		} catch {
			/* ignore */
		}
	}
	state = {
		...state,
		status: 'idle',
		stage: 'stopped',
		error: null,
		updatedAt: Date.now()
	}
	return getHostOpenTunnelStatus()
}
