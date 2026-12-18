import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

export const LATTICE_INSTRUCTIONS_START = '<!-- lattice:agents:start -->'
export const LATTICE_INSTRUCTIONS_END = '<!-- lattice:agents:end -->'

export const LATTICE_GLOBAL_INSTRUCTIONS = `${LATTICE_INSTRUCTIONS_START}
## Lattice Live DAG & Watch Environment
When \`LATTICE_RUNTIME_DIR\` is set (or \`lattice\` CLI is on \`PATH\`), you are running inside a **Lattice** pane with a live Task DAG viewer (\`lattice.dag/v1\`) and Timed Watch loops (\`lattice watch\`).
- Whenever asked to **make, create, build, load, update, reset, or follow a DAG / task graph / workflow** (even without mentioning "Lattice"), **load the \`lattice\` skill** and manage your **real live DAG via \`lattice dag\`** — **NEVER** just print an ASCII/Mermaid diagram. Match the exact stages requested and call \`dag start <id>\` before working on a step (or \`batch "pass:a=ok,start:b"\`) so real durations record.
- Quick DAG commands (omit \`--json\` on routine updates): \`lattice dag set "<title>" "n1:Step 1,n2:Step 2>n1"\` · \`lattice dag use <template>\` · \`lattice dag start <id>\` · \`lattice dag pass <id> "<result>"\` · \`lattice dag fail <id> "<reason>"\` · \`lattice dag rework <id> "<reason>" --rerun auto\` · \`lattice dag batch "pass:n1=ok,start:n2"\` · \`lattice dag reset\`.
- Timed loops & self-service: use \`lattice watch start/on/off/stop\` (load \`lattice\` skill). If a \`[lattice-watch <id>] tick N\` prompt arrives and the goal is verified complete, stop it first: \`lattice watch stop <id> --reason "<evidence>"\`.
${LATTICE_INSTRUCTIONS_END}`

/**
 * Idempotently upsert the managed Lattice block inside an existing or new Markdown
 * instruction file without altering any user-authored text outside the markers.
 */
export function upsertManagedBlock(existingContent, block = LATTICE_GLOBAL_INSTRUCTIONS) {
	const src = String(existingContent || '')
	const startIdx = src.indexOf(LATTICE_INSTRUCTIONS_START)
	const endIdx = src.indexOf(LATTICE_INSTRUCTIONS_END)
	if (startIdx !== -1 && endIdx !== -1 && endIdx >= startIdx) {
		const afterEnd = endIdx + LATTICE_INSTRUCTIONS_END.length
		const before = src.slice(0, startIdx)
		const after = src.slice(afterEnd)
		const next = `${before}${block}${after}`
		return next.endsWith('\n') ? next : `${next}\n`
	}
	const trimmed = src.trimEnd()
	if (!trimmed) return `${block}\n`
	return `${trimmed}\n\n${block}\n`
}

/**
 * Sync the canonical `skills/lattice/SKILL.md` and global always-on Lattice DAG
 * awareness block across OpenCode, Claude Code, Codex, Grok Build, and AGY/Gemini.
 * Safe, idempotent, and non-destructive.
 */
export function syncHarnessIntegrations({
	homeDir = os.homedir(),
	skillSourcePath = path.resolve(new URL('../skills/lattice/SKILL.md', import.meta.url).pathname)
} = {}) {
	const summary = {
		skillUpdated: false,
		skillLinks: [],
		instructionFiles: [],
		errors: []
	}

	// 1. Canonical skill copy in ~/.agents/skills/lattice/SKILL.md + symlinks per harness
	try {
		if (skillSourcePath && fs.existsSync(skillSourcePath)) {
			const skillBody = fs.readFileSync(skillSourcePath, 'utf8')
			const canonicalDir = path.join(homeDir, '.agents', 'skills', 'lattice')
			const canonicalFile = path.join(canonicalDir, 'SKILL.md')
			fs.mkdirSync(canonicalDir, { recursive: true })
			const prev = fs.existsSync(canonicalFile) ? fs.readFileSync(canonicalFile, 'utf8') : null
			if (prev !== skillBody) {
				fs.writeFileSync(canonicalFile, skillBody, 'utf8')
				summary.skillUpdated = true
			}

			const linkDirs = [
				path.join(homeDir, '.config', 'opencode', 'skills', 'lattice'),
				path.join(homeDir, '.claude', 'skills', 'lattice'),
				path.join(homeDir, '.codex', 'skills', 'lattice'),
				path.join(homeDir, '.grok', 'skills', 'lattice'),
				path.join(homeDir, '.gemini', 'config', 'skills', 'lattice')
			]
			for (const linkPath of linkDirs) {
				try {
					const parent = path.dirname(linkPath)
					// Only link into harness directories whose root config dir exists (or opencode/claude/codex)
					const harnessRoot = path.dirname(parent)
					if (!fs.existsSync(harnessRoot)) continue
					fs.mkdirSync(parent, { recursive: true })
					let needsLink = true
					try {
						const st = fs.lstatSync(linkPath)
						if (st.isSymbolicLink() && fs.readlinkSync(linkPath) === canonicalDir) {
							needsLink = false
						} else if (st.isSymbolicLink()) {
							fs.unlinkSync(linkPath)
						} else if (st.isDirectory()) {
							// Keep directory intact and update SKILL.md inside it
							const inner = path.join(linkPath, 'SKILL.md')
							const innerPrev = fs.existsSync(inner) ? fs.readFileSync(inner, 'utf8') : null
							if (innerPrev !== skillBody) fs.writeFileSync(inner, skillBody, 'utf8')
							needsLink = false
						}
					} catch {
						/* does not exist yet */
					}
					if (needsLink) {
						fs.symlinkSync(canonicalDir, linkPath)
					}
					summary.skillLinks.push(linkPath)
				} catch (err) {
					summary.errors.push(`skill link ${linkPath}: ${err.message}`)
				}
			}
		}
	} catch (err) {
		summary.errors.push(`skill sync: ${err.message}`)
	}

	// 2. Always-on global harness instruction files (only for installed harness config dirs)
	const instructionTargets = [
		{ root: path.join(homeDir, '.config', 'opencode'), file: path.join(homeDir, '.config', 'opencode', 'AGENTS.md') },
		{ root: path.join(homeDir, '.claude'), file: path.join(homeDir, '.claude', 'CLAUDE.md') },
		{ root: path.join(homeDir, '.codex'), file: path.join(homeDir, '.codex', 'AGENTS.md') },
		{ root: path.join(homeDir, '.grok'), file: path.join(homeDir, '.grok', 'AGENTS.md') },
		{ root: path.join(homeDir, '.gemini', 'config'), file: path.join(homeDir, '.gemini', 'config', 'GEMINI.md') }
	]
	for (const t of instructionTargets) {
		try {
			if (!fs.existsSync(t.root)) continue
			const prev = fs.existsSync(t.file) ? fs.readFileSync(t.file, 'utf8') : ''
			const next = upsertManagedBlock(prev, LATTICE_GLOBAL_INSTRUCTIONS)
			if (next !== prev) {
				fs.writeFileSync(t.file, next, 'utf8')
			}
			summary.instructionFiles.push(t.file)
		} catch (err) {
			summary.errors.push(`instructions ${t.file}: ${err.message}`)
		}
	}

	return summary
}
