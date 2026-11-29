<script lang="ts">
	import { onMount } from 'svelte';
	import { invoke, isTauri } from '@tauri-apps/api/core';
	import { openExternal } from '$lib/utils';

	let error = $state('');

	function handleLinkClick(event: MouseEvent) {
		if (event.defaultPrevented || event.button !== (event.type === 'auxclick' ? 1 : 0)) return;
		const link = event.composedPath().find((element): element is HTMLAnchorElement => element instanceof HTMLAnchorElement);
		if (!link?.href) return;

		let url: URL;
		try {
			url = new URL(link.href);
		} catch {
			return;
		}
		if (!['http:', 'https:'].includes(url.protocol)) return;
		const desktop = isTauri();
		const sameOrigin = url.origin === window.location.origin;
		const download = link.hasAttribute('download');
		// These API routes return an attachment even when linked from plain Markdown.
		const attachmentResponse = /^\/api\/(?:environments\/[^/]+\/download|conversations\/[^/]+\/attachments\/[^/]+)$/.test(url.pathname);
		if (desktop && sameOrigin && (download || attachmentResponse)) {
			event.preventDefault();
			error = '';
			void invoke('save_instance_download', { url: url.href, filename: link.download || link.dataset.attachmentName || '' }).catch((cause) => {
				error = `Could not download file: ${cause instanceof Error ? cause.message : String(cause)}`;
			});
			return;
		}
		const newWindow = link.target === '_blank' || event.ctrlKey || event.metaKey || event.shiftKey || event.button === 1;
		if (sameOrigin && (!desktop || !newWindow)) return;
		if (download && !desktop) return;

		event.preventDefault();
		error = '';
		void openExternal(url.href).catch((cause) => {
			error = `Could not open link: ${cause instanceof Error ? cause.message : String(cause)}`;
		});
	}

	onMount(() => {
		// Canvas preview choices get the first chance to consume a click.
		document.addEventListener('click', handleLinkClick);
		document.addEventListener('auxclick', handleLinkClick);
		return () => {
			document.removeEventListener('click', handleLinkClick);
			document.removeEventListener('auxclick', handleLinkClick);
		};
	});
</script>

{#if error}
	<div role="alert" class="fixed bottom-4 left-1/2 z-[100] flex w-[calc(100%-2rem)] max-w-lg -translate-x-1/2 items-center gap-3 rounded-lg border border-destructive/30 bg-card p-3 text-sm text-destructive shadow-lg">
		<span class="min-w-0 flex-1 break-words">{error}</span>
		<button type="button" onclick={() => error = ''} aria-label="Dismiss link error" class="shrink-0 rounded px-2 py-1 hover:bg-accent">Dismiss</button>
	</div>
{/if}
