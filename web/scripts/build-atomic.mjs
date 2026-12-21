#!/usr/bin/env node
import { spawnSync } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const scriptDir = path.dirname(fileURLToPath(import.meta.url))
const webDir = path.resolve(scriptDir, '..')
const stagingName = 'build.staging'
const stagingDir = path.join(webDir, stagingName)
const buildDir = path.join(webDir, 'build')
const prevDir = path.join(webDir, 'build.prev')

function rmQuiet(dir) {
	try {
		fs.rmSync(dir, { recursive: true, force: true })
	} catch {
		/* ignore */
	}
}

rmQuiet(stagingDir)
rmQuiet(prevDir)

const viteBin = path.join(
	webDir,
	'node_modules',
	'.bin',
	process.platform === 'win32' ? 'vite.cmd' : 'vite'
)

const cmd = fs.existsSync(viteBin) ? viteBin : 'npx'
const args = fs.existsSync(viteBin) ? ['build'] : ['vite', 'build']

const res = spawnSync(cmd, args, {
	cwd: webDir,
	stdio: 'inherit',
	env: {
		...process.env,
		LATTICE_BUILD_OUT_DIR: stagingName
	}
})

if (res.error) {
	rmQuiet(stagingDir)
	console.error(`build-atomic: failed to launch vite: ${res.error.message}`)
	process.exit(1)
}
if (res.status !== 0) {
	rmQuiet(stagingDir)
	process.exit(res.status ?? 1)
}

const handlerPath = path.join(stagingDir, 'handler.js')
const immutableDir = path.join(stagingDir, 'client', '_app', 'immutable')
if (!fs.existsSync(handlerPath) || !fs.existsSync(immutableDir)) {
	rmQuiet(stagingDir)
	console.error('build-atomic: staged build missing handler.js or client/_app/immutable')
	process.exit(1)
}

const buildId = `${Date.now().toString(36)}-${crypto.randomBytes(4).toString('hex')}`
fs.writeFileSync(path.join(stagingDir, '.lattice-build-id'), `${buildId}\n`, 'utf8')

const hadPrev = fs.existsSync(buildDir)
try {
	if (hadPrev) {
		fs.renameSync(buildDir, prevDir)
	}
	fs.renameSync(stagingDir, buildDir)
} catch (err) {
	// Roll back to previous working build if swap failed
	if (hadPrev && fs.existsSync(prevDir) && !fs.existsSync(buildDir)) {
		try {
			fs.renameSync(prevDir, buildDir)
		} catch {
			/* ignore */
		}
	}
	rmQuiet(stagingDir)
	console.error(`build-atomic: atomic swap failed: ${err instanceof Error ? err.message : err}`)
	process.exit(1)
}

rmQuiet(prevDir)
console.log(`build-atomic: swapped build/ atomically (build_id=${buildId})`)
