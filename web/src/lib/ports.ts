/** Default Lattice port for the Web UI, the CLI host API, and remote connections (ADR-0022). */
export const DEFAULT_LATTICE_PORT = 3478;

export function isValidPort(value: unknown): boolean {
	const n = Number(value);
	return Number.isInteger(n) && n >= 1 && n <= 65535;
}

export interface NetworkSettings {
	default_port: number;
	active_port: number;
	listen_port: number;
	default_remote_port: number;
	env_override: boolean;
	restart_required: boolean;
	cli_flag: string | null;
}
