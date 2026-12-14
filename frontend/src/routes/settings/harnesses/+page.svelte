<script lang="ts">
	import { onMount } from 'svelte';
	import { harnesses, type HarnessRuntimeStatus } from '$lib/api';

	let items = $state<HarnessRuntimeStatus[]>([]);
	let autoUpdateHarnesses = $state(true);
	let loading = $state(true);
	let refreshing = $state(false);
	let savingAutoUpdate = $state(false);
	let error = $state<string | null>(null);
	let busyKinds = $state<Record<string, boolean>>({});
	let feedback = $state<Record<string, { message: string; error: boolean }>>({});

	let sortedHarnesses = $derived(
		[...items].sort((a, b) => {
			const mismatchDiff = Number(b.host_mismatch) - Number(a.host_mismatch);
			if (mismatchDiff !== 0) return mismatchDiff;
			const countDiff = (b.agent_count ?? 0) - (a.agent_count ?? 0);
			if (countDiff !== 0) return countDiff;
			return a.name.localeCompare(b.name);
		})
	);

	async function load(refresh = false) {
		if (refresh) refreshing = true;
		else loading = true;
		error = null;
		try {
			const response = await harnesses.list({ refresh, checkUpstream: true });
			autoUpdateHarnesses = response.auto_update_harnesses;
			items = response.harnesses;
		} catch (cause) {
			error = cause instanceof Error ? cause.message : String(cause);
		} finally {
			loading = false;
			refreshing = false;
		}
	}

	async function toggleAutoUpdate(next: boolean) {
		savingAutoUpdate = true;
		error = null;
		try {
			const res = await harnesses.updateSettings({ auto_update_harnesses: next });
			autoUpdateHarnesses = res.auto_update_harnesses;
		} catch (cause) {
			error = cause instanceof Error ? cause.message : String(cause);
		} finally {
			savingAutoUpdate = false;
		}
	}

	async function updateKind(kind: string) {
		busyKinds = { ...busyKinds, [kind]: true };
		feedback = { ...feedback, [kind]: { message: 'Installing and smoke-testing latest release…', error: false } };
		try {
			const result = await harnesses.update(kind);
			const cliNote = result.bundled_cli_version ? ` (CLI ${result.bundled_cli_version})` : '';
			const busyNote = result.busy_agents.length > 0
				? ` Active turns on ${result.busy_agents.join(', ')} will switch automatically on their next turn.`
				: '';
			feedback = {
				...feedback,
				[kind]: {
					message: `Active ${kind} harness is now ${result.version}${cliNote}. All agent containers and installed tools were preserved.${busyNote}`,
					error: false,
				},
			};
			await load(false);
		} catch (cause) {
			feedback = {
				...feedback,
				[kind]: {
					message: cause instanceof Error ? cause.message : String(cause),
					error: true,
				},
			};
		} finally {
			busyKinds = { ...busyKinds, [kind]: false };
		}
	}

	async function rollbackKind(kind: string, version: string) {
		if (!version) return;
		busyKinds = { ...busyKinds, [kind]: true };
		feedback = { ...feedback, [kind]: { message: `Switching ${kind} to ${version}…`, error: false } };
		try {
			const result = await harnesses.rollback(kind, version);
			feedback = {
				...feedback,
				[kind]: {
					message: `Switched ${kind} to ${result.version}. All agent containers and installed tools were preserved.`,
					error: false,
				},
			};
			await load(false);
		} catch (cause) {
			feedback = {
				...feedback,
				[kind]: {
					message: cause instanceof Error ? cause.message : String(cause),
					error: true,
				},
			};
		} finally {
			busyKinds = { ...busyKinds, [kind]: false };
		}
	}

	onMount(() => {
		void load(false);
	});
</script>

<div class="p-6 space-y-6">
	<div class="flex flex-wrap items-start justify-between gap-4">
		<div>
			<h1 class="text-2xl font-bold">Harnesses</h1>
			<p class="text-sm text-muted-foreground mt-1">
				Harness CLIs live in a shared runtime volume mounted read-only into agent containers, so updating or rolling back never erases installed tools or requires a container rebuild.
			</p>
		</div>
		<button
			type="button"
			onclick={() => load(true)}
			disabled={loading || refreshing}
			class="rounded-md border border-border px-3 py-1.5 text-xs font-medium hover:bg-accent disabled:opacity-50"
		>
			{refreshing ? 'Checking…' : 'Check for updates'}
		</button>
	</div>

	<div class="rounded-lg border border-border bg-card p-4 flex items-start justify-between gap-4">
		<div>
			<h2 class="text-sm font-semibold">Auto-update on host CLI mismatch</h2>
			<p class="text-xs text-muted-foreground mt-1">
				When an agent mounts host credentials/config (like <code>~/.codex</code>) and the host CLI is newer than the container harness, automatically install the matching upstream harness before the next turn.
			</p>
		</div>
		<label class="inline-flex items-center gap-2 shrink-0 cursor-pointer text-xs">
			<input
				type="checkbox"
				checked={autoUpdateHarnesses}
				disabled={savingAutoUpdate}
				onchange={(event) => toggleAutoUpdate((event.currentTarget as HTMLInputElement).checked)}
				class="h-4 w-4 accent-primary"
			/>
			<span>{autoUpdateHarnesses ? 'Enabled' : 'Disabled'}</span>
		</label>
	</div>

	{#if error}
		<div role="alert" class="rounded-lg border border-destructive/30 bg-destructive/5 px-4 py-3 text-xs text-destructive">
			{error}
		</div>
	{/if}

	{#if loading}
		<div class="rounded-lg border border-border bg-card p-6 text-xs text-muted-foreground">
			Checking installed harnesses and upstream versions…
		</div>
	{:else}
		<div class="space-y-3">
			{#each sortedHarnesses as item (item.kind)}
				{@const isBusy = Boolean(busyKinds[item.kind])}
				{@const statusNote = feedback[item.kind]}
				{@const rollbackChoices = item.installed_versions.filter((v) => v.version !== item.active_version)}
				<div class="rounded-lg border {item.host_mismatch ? 'border-amber-500/40 bg-amber-500/5' : 'border-border bg-card'} p-4 space-y-2.5">
					<div class="flex flex-wrap items-start justify-between gap-3">
						<div class="min-w-0 space-y-1">
							<div class="flex flex-wrap items-center gap-2">
								<span class="text-sm font-semibold">{item.name}</span>
								<span class="rounded bg-secondary px-1.5 py-0.5 font-mono text-[11px] text-muted-foreground">{item.kind}</span>
								{#if (item.agent_count ?? 0) > 0}
									<span class="rounded bg-primary/10 px-1.5 py-0.5 text-[11px] text-primary">
										{item.agent_count} {item.agent_count === 1 ? 'agent' : 'agents'}
									</span>
								{/if}
								{#if item.host_mismatch}
									<span class="rounded bg-amber-500/15 px-1.5 py-0.5 text-[11px] font-medium text-amber-600 dark:text-amber-400">
										Host mismatch
									</span>
								{:else if item.update_available && item.latest_version}
									<span class="rounded bg-emerald-500/15 px-1.5 py-0.5 text-[11px] font-medium text-emerald-600 dark:text-emerald-400">
										Update {item.latest_version} available
									</span>
								{/if}
							</div>
							<div class="flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted-foreground">
								<span>
									Active: <code class="text-foreground">{item.effective_version ?? item.manifest_version}</code>
									{#if item.active_version}
										<span class="text-[11px] text-emerald-600 dark:text-emerald-400">(live)</span>
									{:else}
										<span class="text-[11px]">(base image)</span>
									{/if}
								</span>
								{#if item.bundled_cli_version}
									<span>Bundled CLI: <code class="text-foreground">{item.bundled_cli_version}</code></span>
								{/if}
								{#if item.host_version}
									<span>Host CLI: <code class="text-foreground">{item.host_version}</code></span>
								{/if}
								{#if item.latest_version}
									<span>Latest upstream: <code class="text-foreground">{item.latest_version}</code></span>
								{/if}
							</div>
							{#if item.mismatch_reason}
								<p class="text-xs text-amber-700 dark:text-amber-300">{item.mismatch_reason}</p>
							{/if}
							{#if item.pin_reason}
								<p class="text-[11px] text-muted-foreground">Pinned: {item.pin_reason}</p>
							{/if}
						</div>

						{#if item.supports_live_update}
							<div class="flex flex-wrap items-center gap-2 shrink-0">
								{#if rollbackChoices.length > 0}
									<select
										aria-label="Roll back {item.name}"
										disabled={isBusy}
										onchange={(event) => {
											const select = event.currentTarget as HTMLSelectElement;
											const value = select.value;
											select.value = '';
											if (value) void rollbackKind(item.kind, value);
										}}
										class="rounded-md border border-border bg-background px-2 py-1.5 text-xs outline-none disabled:opacity-50"
									>
										<option value="">Roll back…</option>
										{#each rollbackChoices as prev}
											<option value={prev.version}>{prev.version}{prev.bundled_cli_version ? ` (CLI ${prev.bundled_cli_version})` : ''}</option>
										{/each}
									</select>
								{/if}
								<button
									type="button"
									onclick={() => updateKind(item.kind)}
									disabled={isBusy}
									class="rounded-md {item.host_mismatch || item.update_available ? 'bg-primary text-primary-foreground' : 'border border-border hover:bg-accent'} px-3 py-1.5 text-xs font-medium disabled:opacity-50"
								>
									{isBusy ? 'Updating…' : item.update_available && item.latest_version ? `Update to ${item.latest_version}` : 'Update now'}
								</button>
							</div>
						{:else}
							<span class="text-[11px] text-muted-foreground">Image-managed</span>
						{/if}
					</div>

					{#if statusNote}
						<p role={statusNote.error ? 'alert' : 'status'} class="text-xs {statusNote.error ? 'text-destructive' : 'text-emerald-600 dark:text-emerald-400'}">
							{statusNote.message}
						</p>
					{/if}
				</div>
			{/each}
		</div>
	{/if}
</div>
