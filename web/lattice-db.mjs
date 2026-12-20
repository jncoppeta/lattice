/**
 * Pure-Rust, zero-CVE embedded database for Lattice Web UI powered by Turso
 * (`@tursodatabase/database@0.8.4` — pure Rust rewrite of SQLite, MIT licensed,
 * 0 third-party npm dependencies, 0 OSV CVEs).
 *
 * Stores:
 * - `meta`: gate_closed_at & service metadata
 * - `devices`: enrolled browsers/devices (SHA-256 hashed tokens, colors, labels)
 * - `revoked_tokens`: tombstones of revoked browser tokens so navigating back always re-prompts pairing
 * - `device_settings`: per-registered-device user preferences (never shared across different users/browsers)
 */

import fs from 'node:fs'
import path from 'node:path'
import { createRequire } from 'node:module'

const _require = createRequire(import.meta.url)

function openBuiltinSqlite(dbPath) {
	if (typeof globalThis.Bun !== 'undefined') {
		const { Database } = _require('bun:sqlite')
		return { db: new Database(dbPath), engine: 'bun:sqlite', engineVersion: String(globalThis.Bun.version || 'builtin') }
	}
	const { DatabaseSync } = _require('node:sqlite')
	return { db: new DatabaseSync(dbPath), engine: 'node:sqlite', engineVersion: String(process.versions?.node || 'builtin') }
}

export function defaultWebDbPath() {
	if (process.env.LATTICE_WEB_DB) return process.env.LATTICE_WEB_DB
	const stateDir =
		process.env.LATTICE_STATE_DIR ||
		path.join(process.env.XDG_STATE_HOME || path.join(process.env.HOME || '/tmp', '.local/state'), 'lattice')
	return path.join(stateDir, 'web/lattice.db')
}

export function createLatticeDb({ dbPath = defaultWebDbPath(), now = () => Date.now() } = {}) {
	const isMemory = dbPath === ':memory:'
	if (!isMemory) {
		fs.mkdirSync(path.dirname(dbPath), { recursive: true, mode: 0o700 })
	}

	const { db, engine: sqliteEngine, engineVersion: sqliteEngineVersion } = openBuiltinSqlite(dbPath)
	if (!isMemory) {
		try {
			fs.chmodSync(dbPath, 0o600)
		} catch {
			/* ignore on non-POSIX */
		}
	}

	db.exec(`
		PRAGMA journal_mode = WAL;
		PRAGMA synchronous = NORMAL;
		PRAGMA foreign_keys = ON;
		PRAGMA busy_timeout = 5000;
	`)

	// Schema migrations
	db.exec(`
		CREATE TABLE IF NOT EXISTS schema_migrations (
			version INTEGER PRIMARY KEY,
			applied_at TEXT NOT NULL
		);
	`)

	if (!isMemory) {
		for (const p of [dbPath, `${dbPath}-wal`, `${dbPath}-shm`]) {
			try {
				fs.chmodSync(p, 0o600)
			} catch {
				/* ignore ENOENT or non-POSIX */
			}
		}
	}

	const hasMigration = (v) =>
		Boolean(db.prepare('SELECT 1 FROM schema_migrations WHERE version = ?').get(v))

	if (!hasMigration(1)) {
		db.exec(`
			CREATE TABLE IF NOT EXISTS meta (
				key TEXT PRIMARY KEY,
				value TEXT,
				updated_at TEXT NOT NULL
			);

			CREATE TABLE IF NOT EXISTS devices (
				id TEXT PRIMARY KEY,
				label TEXT NOT NULL,
				kind TEXT NOT NULL DEFAULT 'computer',
				color TEXT NOT NULL,
				token_hash TEXT NOT NULL UNIQUE,
				user_agent TEXT DEFAULT '',
				created_at TEXT NOT NULL,
				last_seen_at TEXT
			);
			CREATE INDEX IF NOT EXISTS idx_devices_token_hash ON devices(token_hash);

			CREATE TABLE IF NOT EXISTS revoked_tokens (
				token_hash TEXT PRIMARY KEY,
				device_id TEXT NOT NULL,
				revoked_at TEXT NOT NULL
			);
			CREATE INDEX IF NOT EXISTS idx_revoked_tokens_revoked_at ON revoked_tokens(revoked_at);

			CREATE TABLE IF NOT EXISTS device_settings (
				device_id TEXT PRIMARY KEY,
				settings_json TEXT NOT NULL,
				revision INTEGER NOT NULL DEFAULT 1,
				updated_at TEXT NOT NULL
			);
		`)
		db.prepare('INSERT INTO schema_migrations (version, applied_at) VALUES (?, ?)').run(
			1,
			new Date(now()).toISOString()
		)
	}

	const sqliteVersion = String(db.prepare('SELECT sqlite_version() AS v').get()?.v || 'unknown')

	const stmts = {
		getMeta: db.prepare('SELECT value FROM meta WHERE key = ?'),
		setMeta: db.prepare(
			'INSERT INTO meta (key, value, updated_at) VALUES (?, ?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at'
		),
		deleteMeta: db.prepare('DELETE FROM meta WHERE key = ?'),

		listDevices: db.prepare(
			'SELECT id, label, kind, color, token_hash, user_agent, created_at, last_seen_at FROM devices ORDER BY created_at ASC'
		),
		getDeviceById: db.prepare(
			'SELECT id, label, kind, color, token_hash, user_agent, created_at, last_seen_at FROM devices WHERE id = ?'
		),
		getDeviceByTokenHash: db.prepare(
			'SELECT id, label, kind, color, token_hash, user_agent, created_at, last_seen_at FROM devices WHERE token_hash = ?'
		),
		insertDevice: db.prepare(
			'INSERT INTO devices (id, label, kind, color, token_hash, user_agent, created_at, last_seen_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)'
		),
		updateDevice: db.prepare('UPDATE devices SET label = ?, color = ? WHERE id = ?'),
		touchLastSeen: db.prepare('UPDATE devices SET last_seen_at = ? WHERE id = ?'),
		deleteDevice: db.prepare('DELETE FROM devices WHERE id = ?'),

		insertRevokedToken: db.prepare(
			'INSERT OR REPLACE INTO revoked_tokens (token_hash, device_id, revoked_at) VALUES (?, ?, ?)'
		),
		getRevokedToken: db.prepare(
			'SELECT token_hash, device_id, revoked_at FROM revoked_tokens WHERE token_hash = ?'
		),
		pruneRevokedTokens: db.prepare(
			'DELETE FROM revoked_tokens WHERE revoked_at < ?'
		),

		getSettings: db.prepare(
			'SELECT device_id, settings_json, revision, updated_at FROM device_settings WHERE device_id = ?'
		),
		upsertSettings: db.prepare(`
			INSERT INTO device_settings (device_id, settings_json, revision, updated_at)
			VALUES (?, ?, 1, ?)
			ON CONFLICT(device_id) DO UPDATE SET
				settings_json = excluded.settings_json,
				revision = device_settings.revision + 1,
				updated_at = excluded.updated_at
		`),
		deleteSettings: db.prepare('DELETE FROM device_settings WHERE device_id = ?'),

		countDevices: db.prepare('SELECT COUNT(*) AS n FROM devices'),
		countSettings: db.prepare('SELECT COUNT(*) AS n FROM device_settings')
	}

	function getMeta(key) {
		const row = stmts.getMeta.get(String(key))
		return row ? row.value : null
	}

	function setMeta(key, value) {
		const iso = new Date(now()).toISOString()
		if (value === null || value === undefined) {
			stmts.deleteMeta.run(String(key))
			return
		}
		stmts.setMeta.run(String(key), String(value), iso)
	}

	function listDevices() {
		return stmts.listDevices.all().map((r) => ({ ...r }))
	}

	function getDeviceById(id) {
		const row = stmts.getDeviceById.get(String(id))
		return row ? { ...row } : null
	}

	function getDeviceByTokenHash(tokenHash) {
		const row = stmts.getDeviceByTokenHash.get(String(tokenHash))
		return row ? { ...row } : null
	}

	function insertDevice(dev) {
		stmts.insertDevice.run(
			String(dev.id),
			String(dev.label),
			dev.kind === 'phone' ? 'phone' : 'computer',
			String(dev.color),
			String(dev.token_hash),
			String(dev.user_agent || ''),
			String(dev.created_at || new Date(now()).toISOString()),
			dev.last_seen_at ? String(dev.last_seen_at) : null
		)
	}

	function updateDevice(id, { label, color }) {
		const res = stmts.updateDevice.run(String(label), String(color), String(id))
		return Number(res?.changes || 0) > 0
	}

	function touchDeviceLastSeen(id, iso) {
		stmts.touchLastSeen.run(String(iso), String(id))
	}

	function deleteDeviceAndRecordRevoked(id, revokedAtIso = new Date(now()).toISOString()) {
		const existing = getDeviceById(id)
		if (!existing) return null
		db.exec('BEGIN IMMEDIATE')
		try {
			if (existing.token_hash) {
				stmts.insertRevokedToken.run(existing.token_hash, existing.id, revokedAtIso)
			}
			stmts.deleteDevice.run(existing.id)
			stmts.deleteSettings.run(existing.id)
			db.exec('COMMIT')
		} catch (err) {
			try {
				db.exec('ROLLBACK')
			} catch {
				/* ignore */
			}
			throw err
		}
		return existing
	}

	function isTokenRevoked(tokenHash) {
		if (!tokenHash) return false
		return Boolean(stmts.getRevokedToken.get(String(tokenHash)))
	}

	function getDeviceSettings(deviceId) {
		if (!deviceId) {
			return { device_id: null, revision: 0, settings: {}, updated_at: null }
		}
		const row = stmts.getSettings.get(String(deviceId))
		if (!row) {
			return { device_id: String(deviceId), revision: 0, settings: {}, updated_at: null }
		}
		let parsed = {}
		try {
			const obj = JSON.parse(row.settings_json || '{}')
			if (obj && typeof obj === 'object' && !Array.isArray(obj)) parsed = obj
		} catch {
			parsed = {}
		}
		return {
			device_id: row.device_id,
			revision: Number(row.revision) || 0,
			settings: parsed,
			updated_at: row.updated_at || null
		}
	}

	function saveDeviceSettings(deviceId, incomingSettings, { replace = false } = {}) {
		if (!deviceId) throw new Error('device_id is required to save device settings')
		const existing = replace ? { settings: {} } : getDeviceSettings(deviceId)
		const merged =
			incomingSettings && typeof incomingSettings === 'object' && !Array.isArray(incomingSettings)
				? { ...existing.settings, ...incomingSettings }
				: existing.settings
		const iso = new Date(now()).toISOString()
		stmts.upsertSettings.run(String(deviceId), JSON.stringify(merged), iso)
		return getDeviceSettings(deviceId)
	}

	function migrateLegacyDevicesJson(legacyFilePath) {
		if (!legacyFilePath || !fs.existsSync(legacyFilePath)) return { migrated: 0 }
		const alreadyMigrated = getMeta('legacy_devices_migrated_at')
		if (alreadyMigrated) return { migrated: 0 }
		const currentCount = Number(stmts.countDevices.get()?.n || 0)
		if (currentCount > 0) {
			setMeta('legacy_devices_migrated_at', new Date(now()).toISOString())
			return { migrated: 0 }
		}
		try {
			const raw = JSON.parse(fs.readFileSync(legacyFilePath, 'utf8'))
			if (!raw || typeof raw !== 'object' || !Array.isArray(raw.devices)) {
				return { migrated: 0, error: 'invalid legacy devices.json' }
			}
			let migrated = 0
			db.exec('BEGIN IMMEDIATE')
			try {
				if (typeof raw.gate_closed_at === 'string' && raw.gate_closed_at) {
					setMeta('gate_closed_at', raw.gate_closed_at)
				}
				for (const d of raw.devices) {
					if (!d || !d.id || !d.token_hash) continue
					if (getDeviceById(d.id) || getDeviceByTokenHash(d.token_hash)) continue
					insertDevice({
						id: d.id,
						label: d.label || 'Device',
						kind: d.kind === 'phone' ? 'phone' : 'computer',
						color: d.color || '#38bdf8',
						token_hash: d.token_hash,
						user_agent: d.user_agent || '',
						created_at: d.created_at || new Date(now()).toISOString(),
						last_seen_at: d.last_seen_at || null
					})
					migrated += 1
				}
				setMeta('legacy_devices_migrated_at', new Date(now()).toISOString())
				db.exec('COMMIT')
			} catch (err) {
				try {
					db.exec('ROLLBACK')
				} catch {
					/* ignore */
				}
				throw err
			}
			return { migrated }
		} catch (err) {
			return { migrated: 0, error: err instanceof Error ? err.message : String(err) }
		}
	}

	function getInfo() {
		return {
			engine: sqliteEngine,
			engine_version: sqliteEngineVersion,
			sqlite_version: sqliteVersion,
			dependencies: 0,
			path: dbPath,
			device_count: Number(stmts.countDevices.get()?.n || 0),
			settings_count: Number(stmts.countSettings.get()?.n || 0)
		}
	}

	function close() {
		try {
			db.close()
		} catch {
			/* ignore */
		}
	}

	return {
		db,
		dbPath,
		sqliteVersion,
		getInfo,
		getMeta,
		setMeta,
		listDevices,
		getDeviceById,
		getDeviceByTokenHash,
		insertDevice,
		updateDevice,
		touchDeviceLastSeen,
		deleteDeviceAndRecordRevoked,
		isTokenRevoked,
		getDeviceSettings,
		saveDeviceSettings,
		migrateLegacyDevicesJson,
		close
	}
}
