/**
 * Repeatable 16-Agent Enterprise Prompt & Workload Catalog (4 Nodes x 4 Agents = 16 Agents)
 *
 * Each agent has:
 *   - id / role: semantic role name used for discovery & messaging
 *   - nodeSlot: 'local' (ai-server) | 'laptop' (pop-os) | 'aws1' (aws-node-1) | 'aws2' (aws-node-2)
 *   - complexity: 1 (Simple) | 2 (Multi-Tool) | 3 (Cross-Machine / Pipeline) | 4 (Orchestration / Chaos / Security)
 *   - features: exact Lattice feature matrix exercised by this agent
 *   - mcpMode: 'team' | 'orchestrator'
 *   - prompt(ctx): deterministic prompt generator for real LLM runs (NEVER mentions "Lattice" so discovery is organic!)
 */

export const ENTERPRISE_16_AGENTS = [
	// ── Node 1: local (ai-server) — Core Control, Architecture & Security ──
	{
		id: 'architect',
		nodeSlot: 'local',
		complexity: 4,
		mcpMode: 'orchestrator',
		features: ['whoami', 'list_teammates', 'dag_create', 'dag_batch', 'send_message', 'wait_for_message', 'memory.add', 'approval.create'],
		lanes: ['architecture', 'planning'],
		prompt: (ctx) =>
			`You are the Lead Systems Architect ('architect') leading a 16-engineer enterprise platform release across 4 compute nodes (${ctx.nodeNames.join(', ')}). ` +
			`1) Call whoami and list_teammates to verify your online team. ` +
			`2) Create a live DAG named 'ent-release-16' with nodes 'spec:Spec@architect,api:API>spec@backend-api,ui:UI>spec@frontend-ui,build1:AWS1Build>api@aws1-builder,build2:AWS2Build>ui@aws2-builder,ship:Ship>build1+build2@release-mgr' and mark 'spec' done. ` +
			`3) Send concise architecture specs to 'backend-api' and 'release-mgr' on lane 'architecture'. ` +
			`4) Check your inbox once and summarize in 2 short lines.`
	},
	{
		id: 'orchestrator-lead',
		nodeSlot: 'local',
		complexity: 4,
		mcpMode: 'orchestrator',
		features: ['orchestrator_status', 'bundle.start', 'seat.delegate', 'seat.swap_harness', 'send_message', 'reply_message', 'escalation.list'],
		lanes: ['orchestration', 'planning'],
		prompt: (ctx) =>
			`You are the Orchestration Lead ('orchestrator-lead') coordinating multi-workstream execution. ` +
			`1) Call whoami, list_teammates, and orchestrator_status. ` +
			`2) Open a temporary helper pane named 'orch-probe', read its output, then close it cleanly. ` +
			`3) Message 'architect' and 'sre-reliability' on lane 'orchestration' with the orchestrator readiness state. ` +
			`4) Check inbox and reply briefly to any teammate message. Finish in 2 short lines.`
	},
	{
		id: 'backend-api',
		nodeSlot: 'local',
		complexity: 3,
		mcpMode: 'orchestrator',
		features: ['whoami', 'queue.pull', 'queue.ack', 'pane_open', 'pane_read', 'pane_close', 'send_message', 'trace.ingest'],
		lanes: ['backend', 'build'],
		prompt: (ctx) =>
			`You are the Backend API Engineer ('backend-api'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Open a helper shell pane 'be-check', inspect it with pane_read, and close it with pane_close. ` +
			`3) Send your API contract schema to 'database-eng' and 'frontend-ui' on lane 'backend'. ` +
			`4) Check inbox once and reply to any incoming message. Keep final output under 2 lines.`
	},
	{
		id: 'security-auditor',
		nodeSlot: 'local',
		complexity: 4,
		mcpMode: 'team',
		features: ['whoami', 'policy.get', 'vault.set', 'send_message(priority=100)', 'wait_for_message', 'audit.verify'],
		lanes: ['security', 'incident-p0'],
		prompt: (ctx) =>
			`You are the Principal Security Auditor ('security-auditor'). ` +
			`1) Call whoami and list_teammates to audit active seats. ` +
			`2) Send a high-priority (priority=100) zero-trust checklist on lane 'incident-p0' to 'architect', 'aws1-chaos', and 'release-mgr'. ` +
			`3) Check inbox once and acknowledge any replies with no_reply_needed=true. Respond in 1 concise line.`
	},

	// ── Node 2: laptop (pop-os) — Edge, Frontend, QA & Monitoring ──
	{
		id: 'frontend-ui',
		nodeSlot: 'laptop',
		complexity: 2,
		mcpMode: 'orchestrator',
		features: ['whoami', 'list_teammates', 'pane_open', 'pane_read', 'send_message', 'reply_message'],
		lanes: ['ui', 'frontend'],
		prompt: (ctx) =>
			`You are the Frontend Engineer ('frontend-ui'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Send a component bundle status update to 'backend-api' and 'qa-harness' on lane 'ui'. ` +
			`3) Check inbox (or wait up to 3000ms) and reply briefly to any teammate message. Finish in 1 short line.`
	},
	{
		id: 'qa-harness',
		nodeSlot: 'laptop',
		complexity: 3,
		mcpMode: 'orchestrator',
		features: ['whoami', 'dag_status', 'dag_update(rework)', 'queue.nack', 'queue.dlq.replay', 'send_message'],
		lanes: ['qa', 'build'],
		prompt: (ctx) =>
			`You are the QA Automation Lead ('qa-harness'). ` +
			`1) Call whoami, list_teammates, and dag_status. ` +
			`2) Send test matrix coverage results to 'release-mgr' and 'frontend-ui' on lane 'qa'. ` +
			`3) Check inbox once and reply briefly if asked. Finish in 1 short line.`
	},
	{
		id: 'mobile-perf',
		nodeSlot: 'laptop',
		complexity: 2,
		mcpMode: 'team',
		features: ['whoami', 'list_teammates', 'trace.ingest', 'metrics.summary', 'memory.search', 'send_message'],
		lanes: ['perf', 'ui'],
		prompt: (ctx) =>
			`You are the Mobile Performance Engineer ('mobile-perf'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Send your 4G latency budget report to 'frontend-ui' and 'sre-reliability' on lane 'perf'. ` +
			`3) Check inbox once and finish in 1 short line.`
	},
	{
		id: 'edge-monitor',
		nodeSlot: 'laptop',
		complexity: 3,
		mcpMode: 'team',
		features: ['whoami', 'GET /mcp SSE', 'loop.create', 'loop.run_now', 'send_message', 'wait_for_message'],
		lanes: ['monitoring', 'incident-p0'],
		prompt: (ctx) =>
			`You are the Edge Telemetry Monitor ('edge-monitor'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Send a health heartbeat on lane 'monitoring' to 'sre-reliability' and 'security-auditor'. ` +
			`3) Check inbox once and finish in 1 short line.`
	},

	// ── Node 3: aws1 (aws-node-1) — Remote Cloud Build, Data & Chaos ──
	{
		id: 'aws1-builder',
		nodeSlot: 'aws1',
		complexity: 3,
		mcpMode: 'orchestrator',
		features: ['remote pane_open', 'remote pane_run', 'remote pane_read', 'remote pane_close', 'dag_update', 'send_message'],
		lanes: ['build', 'cloud-aws1'],
		prompt: (ctx) =>
			`You are the Cloud Build Engineer on AWS Node 1 ('aws1-builder'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Send your Linux x86_64 artifact build checksum to 'release-mgr' and 'aws2-builder' on lane 'build'. ` +
			`3) Check inbox once and reply briefly to any build question. Finish in 1 short line.`
	},
	{
		id: 'database-eng',
		nodeSlot: 'aws1',
		complexity: 3,
		mcpMode: 'team',
		features: ['whoami', '64KiB multimodal payload', 'queue.pull', 'send_message', 'reply_message', 'trace.ingest'],
		lanes: ['data', 'backend'],
		prompt: (ctx) =>
			`You are the Principal Database Engineer ('database-eng'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Send a SQL migration snippet (with fenced code block) to 'backend-api' and 'data-pipeline' on lane 'data'. ` +
			`3) Check inbox once and reply briefly. Finish in 1 short line.`
	},
	{
		id: 'data-pipeline',
		nodeSlot: 'aws1',
		complexity: 2,
		mcpMode: 'team',
		features: ['whoami', 'queue.pull', 'memory.add', 'eval.dataset.create', 'send_message'],
		lanes: ['data', 'analytics'],
		prompt: (ctx) =>
			`You are the Data Pipeline Engineer ('data-pipeline'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Send your streaming ingestion throughput stats to 'database-eng' and 'docs-knowledge' on lane 'data'. ` +
			`3) Check inbox once and finish in 1 short line.`
	},
	{
		id: 'aws1-chaos',
		nodeSlot: 'aws1',
		complexity: 4,
		mcpMode: 'orchestrator',
		features: ['disconnect/reconnect recovery', 'pane churn storm', 'send_message', 'wait_for_message', 'pane_open', 'pane_close'],
		lanes: ['chaos', 'incident-p0'],
		prompt: (ctx) =>
			`You are the Chaos & Fault-Injection Engineer ('aws1-chaos'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Send a fault-injection readiness ping to 'sre-reliability' and 'security-auditor' on lane 'chaos'. ` +
			`3) Check inbox once and acknowledge with no_reply_needed=true. Finish in 1 short line.`
	},

	// ── Node 4: aws2 (aws-node-2) — Remote Cloud Release, SRE & Knowledge ──
	{
		id: 'aws2-builder',
		nodeSlot: 'aws2',
		complexity: 3,
		mcpMode: 'orchestrator',
		features: ['remote pane_open', 'remote pane_run', 'remote pane_read', 'remote dag_batch', 'send_message'],
		lanes: ['build', 'cloud-aws2'],
		prompt: (ctx) =>
			`You are the Cloud Build Engineer on AWS Node 2 ('aws2-builder'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Send your secondary region build verification to 'aws1-builder' and 'release-mgr' on lane 'build'. ` +
			`3) Check inbox once and finish in 1 short line.`
	},
	{
		id: 'release-mgr',
		nodeSlot: 'aws2',
		complexity: 4,
		mcpMode: 'orchestrator',
		features: ['min_messages barrier', 'dag_status', 'queue.overview', 'policy.overview', 'send_message', 'reply_message'],
		lanes: ['release', 'planning'],
		prompt: (ctx) =>
			`You are the Enterprise Release Manager ('release-mgr'). ` +
			`1) Call whoami, list_teammates, and dag_status. ` +
			`2) Wait briefly (timeout_ms: 3500) or check inbox for incoming build/QA sign-offs. ` +
			`3) Send a release go/no-go summary to 'architect' and 'docs-knowledge' on lane 'release'. Finish in 2 short lines.`
	},
	{
		id: 'sre-reliability',
		nodeSlot: 'aws2',
		complexity: 3,
		mcpMode: 'team',
		features: ['240-pair all-to-all burst', 'audit.tail', 'audit.verify', 'send_message', 'wait_for_message'],
		lanes: ['sre', 'monitoring'],
		prompt: (ctx) =>
			`You are the Staff SRE ('sre-reliability'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Send SLA status (<10ms local target verified) to 'orchestrator-lead' and 'release-mgr' on lane 'sre'. ` +
			`3) Check inbox once and finish in 1 short line.`
	},
	{
		id: 'docs-knowledge',
		nodeSlot: 'aws2',
		complexity: 1,
		mcpMode: 'team',
		features: ['whoami', 'memory.search', 'artifact.list', 'msg.list', 'send_message(no_reply_needed)'],
		lanes: ['docs', 'release'],
		prompt: (ctx) =>
			`You are the Technical Writer ('docs-knowledge'). ` +
			`1) Call whoami and list_teammates. ` +
			`2) Check your inbox once for notes from teammates. ` +
			`3) Send a 1-sentence changelog confirmation to 'release-mgr' on lane 'docs' with no_reply_needed=true. Finish in 1 short line.`
	}
]

export const AGENT_ROLES_16 = ENTERPRISE_16_AGENTS.map((a) => a.id)
