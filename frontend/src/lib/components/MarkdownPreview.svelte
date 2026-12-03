<script lang="ts">
	import { environments, workspaces } from '$lib/api';
	import { isImageFilePath } from '$lib/canvas';
	import { renderMarkdownDocument } from '$lib/formatMessage';

	let { value, path, agentId, container }: { value: string; path: string; agentId: string; container: boolean } = $props();

	// Resolve references beside the open file, including names containing # or %.
	let base = $derived(new URL(path.split('/').map(encodeURIComponent).join('/').replace(/^\/+/, ''), 'https://file.invalid/'));
	function resolveUrl(href: string, kind: 'image' | 'link'): string {
		if (!href || /^(?:[a-z][a-z\d+.-]*:|\/\/|#)/i.test(href)) return href;
		try {
			const url = new URL(href, base);
			const absolutePath = decodeURIComponent(url.pathname);
			if (container) {
				if (kind === 'image' && !isImageFilePath(url.pathname)) return '';
				return environments.downloadUrl(agentId, absolutePath) + url.hash;
			}
			const relativePath = absolutePath.slice(1);
			if (kind === 'image') return workspaces.rawUrl(agentId, relativePath) + url.hash;
			return `/agents/${encodeURIComponent(agentId)}?${new URLSearchParams({ tab: 'files', path: relativePath })}`;
		} catch {
			return '';
		}
	}
	let html = $derived(renderMarkdownDocument(value, resolveUrl));
</script>

<article aria-label="Markdown preview" class="prose-chat h-full select-text overflow-auto break-words px-4 py-3 text-sm">
	{@html html}
</article>
