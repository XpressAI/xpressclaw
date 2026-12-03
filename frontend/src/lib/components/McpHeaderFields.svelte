<script lang="ts">
	import { tick } from 'svelte';
	import { cleanBearerToken, type McpHeaderDraft } from '$lib/mcpHeaders';

	let { draft = $bindable(), error }: { draft: McpHeaderDraft; error?: string } = $props();
	const id = $props.id();
	let showValues = $state(false);
	const labelClass = 'mb-1 block text-xs font-medium text-muted-foreground';
	const inputClass = 'w-full min-w-0 rounded-md border border-input bg-background px-3 py-2 text-sm';

	function pasteToken(event: ClipboardEvent & { currentTarget: HTMLInputElement }) {
		const pasted = event.clipboardData?.getData('text/plain');
		if (!pasted || !/[\r\n]/.test(pasted)) return;
		// Single-line inputs discard newlines. Keep an internal break detectable by validation.
		event.preventDefault();
		const input = event.currentTarget;
		input.setRangeText(pasted.replace(/\r\n|[\r\n]/g, ' '), input.selectionStart ?? 0, input.selectionEnd ?? 0, 'end');
		draft.token = input.value;
	}

	async function addHeader() {
		draft.rows.push({ name: '', value: '' });
		const index = draft.rows.length - 1;
		await tick();
		document.getElementById(`${id}-name-${index}`)?.focus();
	}
</script>

<fieldset class="min-w-0 space-y-3" aria-label="Request credentials and headers" aria-describedby={error ? `${id}-error` : undefined}>
	<div class="flex flex-wrap items-end justify-between gap-2">
		<label class="block min-w-40">
			<span class={labelClass}>Authentication</span>
			<select class={inputClass} bind:value={draft.auth}>
				<option value="none">None / custom headers</option>
				<option value="bearer">Bearer token</option>
				<option value="basic">Basic auth</option>
			</select>
		</label>
		{#if draft.auth !== 'none' || draft.rows.length}
			<label class="mb-2 inline-flex cursor-pointer items-center gap-2 text-xs text-muted-foreground">
				<input type="checkbox" bind:checked={showValues} /> Show values
			</label>
		{/if}
	</div>
	{#if draft.auth === 'bearer'}
		<label class="block">
			<span class={labelClass}>Bearer token</span>
			<input class={inputClass} type={showValues ? 'text' : 'password'} bind:value={draft.token} onpaste={pasteToken} onblur={() => draft.token = cleanBearerToken(draft.token)}
				placeholder="Paste token" autocomplete="off" autocapitalize="none" spellcheck="false" />
		</label>
	{:else if draft.auth === 'basic'}
		<div class="grid gap-3 sm:grid-cols-2">
			<label><span class={labelClass}>Username</span><input class={inputClass} type="text" bind:value={draft.username} autocomplete="off" autocapitalize="none" spellcheck="false" /></label>
			<label><span class={labelClass}>Password</span><input class={inputClass} type={showValues ? 'text' : 'password'} bind:value={draft.password} autocomplete="new-password" autocapitalize="none" spellcheck="false" /></label>
		</div>
		{#if draft.username.trim() !== draft.username || draft.password.trim() !== draft.password}
			<p class="text-xs text-muted-foreground">The {draft.username.trim() !== draft.username ? 'username' : 'password'} starts or ends with whitespace. Those characters will be sent.</p>
		{/if}
	{/if}

	<div class="flex items-center justify-between gap-2">
		<h3 class="text-xs font-medium">HTTP headers</h3>
		<button type="button" onclick={addHeader} class="rounded-md border border-border px-2.5 py-1 text-xs hover:bg-accent">Add header</button>
	</div>
	{#each draft.rows as row, i (row)}
		<div class="grid grid-cols-[minmax(0,1fr)_auto] items-end gap-2 sm:grid-cols-[minmax(0,2fr)_minmax(0,3fr)_auto]">
			<label class="col-span-2 sm:col-span-1"><span class={labelClass}>Header name</span><input class={inputClass} type="text" id={`${id}-name-${i}`} bind:value={row.name} onblur={() => row.name = row.name.trim()}
				aria-label={`Header ${i + 1} name`} placeholder="X-API-Key" autocomplete="off" autocapitalize="none" spellcheck="false" /></label>
			<label><span class={labelClass}>Value</span><input class={inputClass} type={showValues ? 'text' : 'password'} bind:value={row.value} onblur={() => row.value = row.value.trim()}
				aria-label={`Header ${i + 1} value`} autocomplete="off" autocapitalize="none" spellcheck="false" /></label>
			<button type="button" aria-label={`Remove header ${i + 1}`} onclick={() => draft.rows.splice(i, 1)} class="rounded-md px-2 py-2 text-xs text-muted-foreground hover:bg-accent hover:text-foreground">Remove</button>
		</div>
	{/each}
	{#if error}<p id={`${id}-error`} aria-live="polite" class="text-xs text-destructive">{error}</p>{/if}
</fieldset>
