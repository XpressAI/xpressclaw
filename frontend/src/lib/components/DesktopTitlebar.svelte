<script lang="ts">
	import { invoke } from '@tauri-apps/api/core';
	import { Minus, Square, X } from '@lucide/svelte';

	let error = $state('');
	function control(action: 'drag' | 'minimize' | 'toggleMaximize' | 'close') {
		error = '';
		void invoke('desktop_window_action', { action }).catch((cause) => { error = String(cause); });
	}
</script>

<div role="group" aria-label="Window controls" class="flex min-w-0 flex-1 select-none self-stretch items-center text-muted-foreground">
	<!-- svelte-ignore a11y_no_static_element_interactions -->
	<div class="h-7 min-w-4 flex-1 cursor-move" title="Drag to move window"
		onmousedown={(event) => { if (event.button === 0) control(event.detail === 2 ? 'toggleMaximize' : 'drag'); }}></div>
	<button type="button" title="Minimize window" aria-label="Minimize window" onclick={() => control('minimize')}><Minus size={13} /></button>
	<button type="button" title="Maximize or restore window" aria-label="Maximize or restore window" onclick={() => control('toggleMaximize')}><Square size={11} /></button>
	<button type="button" title="Close window" aria-label="Close window" onclick={() => control('close')} class="hover:!bg-destructive hover:!text-white"><X size={14} /></button>
</div>

{#if error}
	<div role="alert" class="fixed left-2 top-8 z-[200] rounded bg-card p-2 text-sm text-destructive">{error}</div>
{/if}

<style>
	button { display: grid; place-items: center; width: 1.75rem; min-height: 1.75rem; align-self: stretch; border-radius: .25rem; }
	button:hover { background: hsl(var(--accent)); color: hsl(var(--foreground)); }
</style>
