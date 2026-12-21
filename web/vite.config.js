import tailwindcss from '@tailwindcss/vite';
import adapter from '@sveltejs/adapter-node';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';

export default defineConfig({
	plugins: [
		tailwindcss(),
		sveltekit({
			adapter: adapter({
				precompress: true,
				out: process.env.LATTICE_BUILD_OUT_DIR || 'build'
			}),
			alias: { $lib: 'src/lib' }
		})
	],
	build: {
		target: 'es2022',
		cssMinify: true
	},
	environments: {
		client: {
			build: {
				rolldownOptions: {
					output: {
						codeSplitting: {
							groups: [
								{
									name: 'xterm',
									test: /[\\/]node_modules[\\/]@xterm[\\/]/,
									priority: 30
								},
								{
									name: 'shared-core',
									test: (id) => {
										if (id.includes('/node_modules/@sveltejs/kit/')) return false;
										if (id.includes('/node_modules/svelte/')) return true;
										if (id.includes('/node_modules/lucide-svelte/')) return true;
										if (id.includes('/src/lib/state/')) return true;
										if (id.includes('/src/lib/terminal/')) return true;
										if (id.includes('/src/lib/explorer/')) return true;
										if (
											id.includes('/src/lib/ports') ||
											id.includes('/src/lib/shortcuts') ||
											id.includes('/src/lib/usage-format') ||
											id.includes('/src/lib/components/menus') ||
											id.includes('/src/lib/components/HarnessIcon')
										) {
											return true;
										}
										return false;
									},
									minShareCount: 2,
									priority: 20
								}
							]
						}
					}
				}
			}
		}
	}
});
