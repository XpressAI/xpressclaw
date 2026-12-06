<script lang="ts">
	import { onMount } from 'svelte';
	import { request } from '$lib/api';
	import { serverTimestampMs } from '$lib/serverTime';

	type NotificationPreferences = {
		needs_input: boolean;
		blocked: boolean;
		review: boolean;
		completed: boolean;
		failed: boolean;
		conversation_reply: boolean;
		workflow_finished: boolean;
	};

	type MobileSettings = {
		base_url: string;
		name: string;
		instance_id: string | null;
		enabled: boolean;
		paired: boolean;
		pairing: null | {
			verification_url: string;
			user_code: string;
			expires_at: string;
			interval: number;
		};
		notifications: NotificationPreferences;
		connected: boolean;
		last_sync_at: string | null;
		last_error: string | null;
	};

	const NOTIFICATION_ITEMS: {
		key: keyof NotificationPreferences;
		label: string;
		description: string;
	}[] = [
		{
			key: 'needs_input',
			label: 'Input needed',
			description: 'Notify when an Agent asks a question or waits for your reply.'
		},
		{
			key: 'blocked',
			label: 'Task blocked',
			description: 'Notify when a task becomes blocked and needs intervention.'
		},
		{
			key: 'review',
			label: 'Ready for review',
			description: 'Notify when a task or pull request is ready for review.'
		},
		{
			key: 'completed',
			label: 'Task completed',
			description: 'Notify when an assigned task finishes.'
		},
		{
			key: 'failed',
			label: 'Task failed',
			description: 'Notify when a task attempt fails.'
		},
		{
			key: 'conversation_reply',
			label: 'Conversation replies',
			description: 'Notify when an Agent posts a reply in a Conversation.'
		},
		{
			key: 'workflow_finished',
			label: 'Workflow finished',
			description: 'Notify when a workflow run completes or fails.'
		}
	];

	const endpoint = '/api/settings/mobile';

	let config = $state<MobileSettings | null>(null);
	let baseUrl = $state('');
	let name = $state('My XpressClaw');
	let prefs = $state<NotificationPreferences>({
		needs_input: true,
		blocked: true,
		review: true,
		completed: true,
		failed: true,
		conversation_reply: true,
		workflow_finished: true
	});
	let busy = $state(false);
	let prefsDirty = $state(false);
	let error = $state('');
	let notice = $state('');
	let confirmDisconnect = $state(false);
	let stopped = false;
	let loadGeneration = 0;

	function applyConfig(value: MobileSettings, options?: { preservePrefs?: boolean }) {
		config = value;
		if (!options?.preservePrefs) {
			if (value.base_url) baseUrl = value.base_url;
			if (value.name) name = value.name;
			if (value.notifications && !prefsDirty) {
				prefs = { ...value.notifications };
			}
		}
	}

	async function load(options?: { background?: boolean }) {
		const generation = options?.background ? loadGeneration : ++loadGeneration;
		const value = await request<MobileSettings>(endpoint);
		if (stopped || generation !== loadGeneration) return;
		applyConfig(value, { preservePrefs: options?.background || prefsDirty });
	}

	async function action(work: () => Promise<void>) {
		if (busy) return;
		loadGeneration += 1;
		busy = true;
		error = '';
		notice = '';
		try {
			await work();
		} catch (e) {
			error = e instanceof Error ? e.message : 'Mobile relay request failed';
		} finally {
			busy = false;
		}
	}

	async function startPairing() {
		await action(async () => {
			const updated = await request<MobileSettings>(`${endpoint}/pair`, {
				method: 'POST',
				body: JSON.stringify({ base_url: baseUrl, name })
			});
			applyConfig(updated);
		});
	}

	async function checkPairing() {
		await action(async () => {
			const updated = await request<MobileSettings>(`${endpoint}/pair/poll`, {
				method: 'POST',
				body: '{}'
			});
			applyConfig(updated);
			if (updated.enabled && updated.paired) {
				notice = 'Mobile App connected. This instance will begin syncing automatically.';
			} else {
				notice = 'Still waiting for approval in the XpressClaw Mobile portal.';
			}
		});
	}

	async function savePreferences() {
		await action(async () => {
			const updated = await request<MobileSettings>(`${endpoint}/preferences`, {
				method: 'PUT',
				body: JSON.stringify(prefs)
			});
			prefsDirty = false;
			applyConfig(updated);
			notice = 'Notification preferences saved.';
		});
	}

	async function disconnect() {
		await action(async () => {
			const result = await request<{ remote_revoked: boolean }>(endpoint, {
				method: 'DELETE'
			});
			prefsDirty = false;
			await load();
			confirmDisconnect = false;
			notice = result.remote_revoked
				? 'Disconnected from XpressClaw Mobile.'
				: 'Disconnected locally. Revoke this instance in the XpressClaw Mobile portal when reachable.';
		});
	}

	function formatSyncTime(ts: string | null): string {
		const ms = serverTimestampMs(ts);
		if (ms === null) return 'Not synced yet';
		return new Date(ms).toLocaleString();
	}

	onMount(() => {
		void action(async () => {
			await load();
		});
		const timer = setInterval(() => {
			if (!busy && !stopped && config?.paired) {
				void load({ background: true }).catch(() => {});
			}
		}, 10_000);
		return () => {
			stopped = true;
			clearInterval(timer);
		};
	});
</script>

<div class="p-6 space-y-6 max-w-3xl">
	<div>
		<h1 class="text-2xl font-bold">Mobile App</h1>
		<p class="text-sm text-muted-foreground mt-1">
			Pair this instance with XpressClaw Mobile to monitor tasks, reply to Agents, run workflows,
			and receive push notifications from your phone.
		</p>
	</div>

	{#if error}
		<p role="alert" class="text-sm text-destructive">{error}</p>
	{/if}
	{#if notice}
		<p role="status" class="text-sm">{notice}</p>
	{/if}

	{#if !config}
		<p class="text-muted-foreground">Loading mobile relay settings…</p>
	{:else if !config.paired}
		<form
			onsubmit={(event) => {
				event.preventDefault();
				void startPairing();
			}}
			class="rounded-lg border border-border bg-card p-4 space-y-4"
		>
			<label class="block text-sm">
				Mobile Backend URL
				<input
					bind:value={baseUrl}
					type="url"
					placeholder="https://mobile.example.com"
					required
					disabled={busy}
					class="mt-1 w-full rounded border border-input bg-background p-2"
				/>
			</label>
			<label class="block text-sm">
				Instance name
				<input
					bind:value={name}
					maxlength="128"
					required
					disabled={busy}
					class="mt-1 w-full rounded border border-input bg-background p-2"
				/>
			</label>
			<button
				type="submit"
				disabled={busy}
				class="rounded bg-primary px-4 py-2 text-primary-foreground disabled:opacity-50"
			>
				{config.pairing ? 'Start new pairing' : 'Connect'}
			</button>
		</form>

		{#if config.pairing}
			<div class="rounded-lg border border-border bg-card p-4 space-y-3">
				<p class="text-sm">
					Open the XpressClaw Mobile web portal, sign in, and confirm the pairing code below.
				</p>
				<p class="font-mono text-lg font-semibold tracking-wider break-all">
					{config.pairing.user_code}
				</p>
				<div>
					<a
						href={config.pairing.verification_url}
						target="_blank"
						rel="noopener noreferrer"
						class="text-primary underline text-sm"
					>
						Open web portal to approve
					</a>
				</div>
				<div>
					<button
						type="button"
						onclick={checkPairing}
						disabled={busy}
						class="rounded border border-input px-4 py-2 text-sm disabled:opacity-50"
					>
						I’ve approved the connection
					</button>
				</div>
			</div>
		{/if}
	{:else}
		<div class="rounded-lg border border-border bg-card p-4 space-y-3">
			<div class="flex items-start justify-between gap-4">
				<div class="space-y-1">
					<p class="font-medium">{config.name}</p>
					<p class="text-sm text-muted-foreground break-all">
						Paired with {config.base_url}
					</p>
					{#if config.instance_id}
						<p class="text-xs text-muted-foreground font-mono">
							Instance ID: {config.instance_id}
						</p>
					{/if}
				</div>
				<span
					class="inline-flex items-center gap-1.5 rounded-full px-2.5 py-0.5 text-xs font-medium {config.connected
						? 'bg-emerald-500/15 text-emerald-600 dark:text-emerald-400'
						: 'bg-amber-500/15 text-amber-600 dark:text-amber-400'}"
				>
					<span
						class="h-1.5 w-1.5 rounded-full {config.connected
							? 'bg-emerald-500'
							: 'bg-amber-500'}"
					></span>
					{config.connected ? 'Connected' : 'Connecting…'}
				</span>
			</div>

			<div class="text-xs text-muted-foreground space-y-1">
				<p>Last activity: {formatSyncTime(config.last_sync_at)}</p>
				{#if config.last_error}
					<p class="text-destructive">Last error: {config.last_error}</p>
				{/if}
			</div>

			<p class="text-sm text-muted-foreground">
				Workspace files and credentials remain on this machine. Files are only read on demand when
				requested from your paired mobile device.
			</p>

			<div class="pt-1">
				<button
					type="button"
					onclick={() => (confirmDisconnect = true)}
					disabled={busy}
					class="rounded border border-input px-3 py-2 text-sm disabled:opacity-50"
				>
					Disconnect instance
				</button>
			</div>

			{#if confirmDisconnect}
				<div class="rounded border border-border p-3 space-y-2">
					<p class="text-sm">
						Stop syncing with XpressClaw Mobile and revoke this instance’s relay credential?
					</p>
					<div>
						<button
							type="button"
							onclick={disconnect}
							disabled={busy}
							class="rounded bg-destructive px-3 py-2 text-sm text-destructive-foreground disabled:opacity-50"
						>
							Disconnect
						</button>
						<button
							type="button"
							onclick={() => (confirmDisconnect = false)}
							disabled={busy}
							class="ml-2 rounded border border-input px-3 py-2 text-sm disabled:opacity-50"
						>
							Keep connected
						</button>
					</div>
				</div>
			{/if}
		</div>

		<form
			onsubmit={(event) => {
				event.preventDefault();
				void savePreferences();
			}}
			class="rounded-lg border border-border bg-card p-4 space-y-4"
		>
			<div>
				<h2 class="font-semibold">Push Notification Events</h2>
				<p class="text-sm text-muted-foreground mt-0.5">
					Choose which events this instance forwards to your mobile devices.
				</p>
			</div>

			<div class="space-y-3">
				{#each NOTIFICATION_ITEMS as item (item.key)}
					<label class="flex items-start gap-3 cursor-pointer">
						<input
							type="checkbox"
							bind:checked={prefs[item.key]}
							onchange={() => (prefsDirty = true)}
							disabled={busy}
							class="mt-1 h-4 w-4 rounded border-input"
						/>
						<span class="text-sm">
							<span class="font-medium block">{item.label}</span>
							<span class="text-muted-foreground text-xs">{item.description}</span>
						</span>
					</label>
				{/each}
			</div>

			<button
				type="submit"
				disabled={busy}
				class="rounded bg-primary px-4 py-2 text-sm text-primary-foreground disabled:opacity-50"
			>
				Save notification preferences
			</button>
		</form>
	{/if}
</div>
