import { Lexer, Marked } from 'marked';
import DOMPurify from 'dompurify';
import { environments } from '$lib/api';
import { createMathExtension } from '$lib/mathMarkdown';

interface RenderContentOptions {
	openLinksInNewWindow?: boolean;
	renderStructuredAgentMarkup?: boolean;
	downloadAgentId?: string | null;
}

// Root-relative application links are URLs, even inside an Agent reply.
const appRoots = new Set(['api', 'agents', 'automations', 'conversations', 'dashboard', 'login', 'projects', 'schedules', 'settings', 'setup', 'tasks', 'workflows', '_app']);

function fileDownloadUrl(href: string, agentId: string): string | null {
	const explicitFile = href.startsWith('file:///') || href.startsWith('sandbox:/');
	const path = href.startsWith('file:///') ? href.slice(7) : href.startsWith('sandbox:/') ? href.slice(8) : href;
	if (!path.startsWith('/') || path.startsWith('//')) return null;
	try {
		// Agent source links can end in :line or :line:column. Strip these before
		// decoding so percent-encoded colons still represent literal filenames.
		const filePath = path.split(/[?#]/, 1)[0].replace(/:\d+(?::\d+)?$/, '');
		// Decode once so encoded #, ?, %, spaces and Unicode survive the request.
		const decoded = decodeURIComponent(filePath);
		if (decoded === '/' || decoded.startsWith('//') || /[\x00-\x1f\x7f]/.test(decoded)) return null;
		if (!explicitFile && appRoots.has(decoded.split('/')[1])) return null;
		return environments.downloadUrl(agentId, decoded);
	} catch {
		return null;
	}
}

function escapeHtml(value: string): string {
	return value
		.replaceAll('&', '&amp;')
		.replaceAll('<', '&lt;')
		.replaceAll('>', '&gt;')
		.replaceAll('"', '&quot;')
		.replaceAll("'", '&#039;');
}

const rawInlineHtml = Lexer.rules.inline.gfm.tag;
const rawBlockHtml = Lexer.rules.block.gfm.html;

function isBackslashEscaped(value: string, index: number): boolean {
	let backslashes = 0;
	for (let cursor = index - 1; cursor >= 0 && value[cursor] === '\\'; cursor -= 1) backslashes += 1;
	return backslashes % 2 === 1;
}

function protectRawHtmlTags(value: string): { content: string; marker: string; rawTags: string[] } {
	let marker = '\uE000';
	while (value.includes(marker)) marker += '\uE000';

	let content = '';
	let cursor = 0;
	const rawTags: string[] = [];
	const pushTag = (rawTag: string) => {
		const index = rawTags.length;
		rawTags.push(rawTag);
		return `${marker}${index}${marker}`;
	};
	while (cursor < value.length) {
		const tagStart = value.indexOf('<', cursor);
		if (tagStart < 0) {
			content += value.slice(cursor);
			break;
		}

		content += value.slice(cursor, tagStart);
		const remainder = value.slice(tagStart);
		const inlineMatch = !isBackslashEscaped(value, tagStart)
			? rawInlineHtml.exec(remainder)
			: null;
		if (inlineMatch?.index === 0) {
			content += pushTag(inlineMatch[0]);
			cursor = tagStart + inlineMatch[0].length;
			continue;
		}

		// Marked's block rule recognizes a few constructs outside its inline
		// rule. Neutralizing their opener prevents it from swallowing adjacent
		// Markdown; the HTML renderer below remains a defense-in-depth fallback.
		if (!isBackslashEscaped(value, tagStart) && rawBlockHtml.test(remainder)) {
			content += pushTag('<');
		} else {
			content += '<';
		}
		cursor = tagStart + 1;
	}
	return { content, marker, rawTags };
}

function restoreProtectedRawTags(value: string, marker: string, rawTags: string[], escape: boolean): string {
	if (rawTags.length === 0) return value;
	const pattern = new RegExp(`${marker}(\\d+)${marker}`, 'g');
	return value.replace(pattern, (match, indexText: string) => {
		const rawTag = rawTags[Number(indexText)];
		if (rawTag === undefined) return match;
		return escape ? escapeHtml(rawTag) : rawTag;
	});
}

let activeTexPreprocessor: ((tex: string) => string) | null = null;

// The pre-parser pass below handles raw HTML one tag at a time. This
// renderer remains a safe fallback if Marked recognizes a construct its exposed
// HTML rules did not identify.
const markdown = new Marked({
	breaks: true,
	gfm: true,
	renderer: {
		html({ text }) {
			return escapeHtml(text);
		},
		text(token) {
			// Tight list items wrap their inline content in a text token.
			if ('tokens' in token && token.tokens) {
				return this.parser.parseInline(token.tokens);
			}
			// Preserve entity spellings from the stored source instead of letting
			// the browser decode them as HTML character references.
			return escapeHtml(token.text);
		},
	},
});
markdown.use(createMathExtension({
	preprocessTex: (tex) => activeTexPreprocessor ? activeTexPreprocessor(tex) : tex,
}));

function renderMarkdown(content: string, allowDetails = false, downloadAgentId?: string | null): string {
	// Protect individual HTML tags before block tokenization. Escaping a completed
	// HTML block token would also capture adjacent Markdown through the next blank
	// line, while protecting only "<" would let URLs in attributes become links.
	const protectedHtml = protectRawHtmlTags(content);
	let html: string;
	activeTexPreprocessor = protectedHtml.rawTags.length > 0
		? (tex) => restoreProtectedRawTags(tex, protectedHtml.marker, protectedHtml.rawTags, false)
		: null;
	try {
		html = markdown.parse(protectedHtml.content, {
			walkTokens(token) {
				if (downloadAgentId && token.type === 'link') {
					token.href = fileDownloadUrl(token.href, downloadAgentId) ?? token.href;
				}
			},
		}) as string;
	} finally {
		activeTexPreprocessor = null;
	}
	const sanitized = DOMPurify.sanitize(html, allowDetails ? {
		ADD_TAGS: ['details', 'summary'],
		ADD_ATTR: ['open'],
	} : undefined);
	return restoreProtectedRawTags(sanitized.trimEnd(), protectedHtml.marker, protectedHtml.rawTags, true);
}

// File previews use ordinary GFM paragraphs and entities. Raw HTML in a file
// stays visible as source, and generated Markdown is sanitized before display.
const documentMarkdown = new Marked({ renderer: { html: ({ text }) => escapeHtml(text) } });
documentMarkdown.use(createMathExtension());

export function renderMarkdownDocument(content: string, resolveUrl: (href: string, kind: 'link' | 'image') => string): string {
	const html = documentMarkdown.parse(content, {
		async: false,
		walkTokens(token) {
			if (token.type === 'link' || token.type === 'image') token.href = resolveUrl(token.href, token.type);
		},
	});
	return DOMPurify.sanitize(html);
}

function formatLinks(html: string, options: RenderContentOptions): string {
	const template = document.createElement('template');
	template.innerHTML = html;
	const downloadPrefix = options.downloadAgentId ? environments.downloadUrl(options.downloadAgentId, '') : null;
	for (const link of template.content.querySelectorAll<HTMLAnchorElement>('a[href]')) {
		if (downloadPrefix && link.getAttribute('href')?.startsWith(downloadPrefix)) {
			link.download = '';
		} else if (options.openLinksInNewWindow) {
			link.target = '_blank';
			link.rel = 'noopener noreferrer';
		}
	}
	return template.innerHTML;
}

const MAX_RENDER_CACHE_ENTRIES = 500;
const MAX_RENDER_CACHE_CHARS = 3_000_000;
const MAX_SINGLE_CACHE_ENTRY_CHARS = 50_000;
const renderCache = new Map<string, string>();
let renderCacheChars = 0;

function readCachedRender(key: string): string | undefined {
	const cached = renderCache.get(key);
	if (cached === undefined) return undefined;
	// Refresh LRU recency.
	renderCache.delete(key);
	renderCache.set(key, cached);
	return cached;
}

function writeCachedRender(key: string, value: string): void {
	const entrySize = key.length + value.length;
	if (entrySize > MAX_SINGLE_CACHE_ENTRY_CHARS) return;
	const existing = renderCache.get(key);
	if (existing !== undefined) {
		renderCacheChars -= key.length + existing.length;
		renderCache.delete(key);
	}
	renderCache.set(key, value);
	renderCacheChars += entrySize;
	while (renderCache.size > MAX_RENDER_CACHE_ENTRIES || renderCacheChars > MAX_RENDER_CACHE_CHARS) {
		const oldest = renderCache.entries().next().value;
		if (!oldest) break;
		renderCache.delete(oldest[0]);
		renderCacheChars -= oldest[0].length + oldest[1].length;
	}
}

/**
 * Render stored message content to safe HTML without treating raw HTML as DOM.
 * Optionally handles the reserved Agent streaming tags, plus @mentions and Markdown.
 */
export function renderContent(content: string, options: RenderContentOptions = {}): string {
	const cacheKey = content.length <= MAX_SINGLE_CACHE_ENTRY_CHARS
		? `${options.openLinksInNewWindow ? 1 : 0}|${options.renderStructuredAgentMarkup ? 1 : 0}|${options.downloadAgentId ?? ''}|${content}`
		: null;
	if (cacheKey !== null) {
		const cached = readCachedRender(cacheKey);
		if (cached !== undefined) return cached;
	}

	let result = content;

	const thinkingBlocks: string[] = [];
	const toolCallBlocks: { name: string; args: string }[] = [];
	if (options.renderStructuredAgentMarkup) {
		// These exact tags are a reserved streaming protocol emitted by the
		// Claude SDK harness. User-authored content never enables this mode.
		result = result.replace(/<think>([\s\S]*?)<\/think>/g, (_match: string, thinking: string) => {
			const trimmed = thinking.trim();
			if (!trimmed) return '';
			const idx = thinkingBlocks.length;
			thinkingBlocks.push(trimmed);
			return `%%THINK_${idx}%%`;
		});

		result = result.replace(/<think>([\s\S]*)$/g, (_match: string, thinking: string) => {
			const trimmed = thinking.trim();
			const idx = thinkingBlocks.length;
			thinkingBlocks.push(trimmed || '');
			return `%%THINKSTREAM_${idx}%%`;
		});

		result = result.replace(/<tool_call name="([^"]*)">([\s\S]*?)<\/tool_call>/g, (_match: string, name: string, args: string) => {
			const idx = toolCallBlocks.length;
			toolCallBlocks.push({ name, args: args.trim() });
			return `%%TOOL_${idx}%%`;
		});
	}

	// Agent @mentions
	result = result.replace(/@\[AGENT:([^:]+):([^\]]+)\]/g, '**@$2**');

	// Markdown-generated HTML is sanitized after raw HTML tokens have become text.
	result = renderMarkdown(result, true, options.downloadAgentId);

	// Re-insert thinking blocks
	for (let i = 0; i < thinkingBlocks.length; i++) {
		const thinking = thinkingBlocks[i];
		const escaped = renderMarkdown(thinking, false, options.downloadAgentId);

		result = result.replace(
			`%%THINK_${i}%%`,
			`<details class="ai-inline-trace not-prose"><summary><span aria-hidden="true">✦</span><span>Thinking</span></summary><div class="ai-inline-trace-content">${escaped}</div></details>`
		);

		const streamHtml = thinking
			? `<div class="ai-inline-trace ai-inline-trace-streaming not-prose"><div class="ai-inline-trace-label"><span aria-hidden="true">✦</span><span class="ai-shimmer-text">Thinking</span></div><div class="ai-inline-trace-content">${escaped}</div></div>`
			: '<span class="ai-shimmer-text text-xs font-medium">Thinking</span>';
		result = result.replace(`%%THINKSTREAM_${i}%%`, streamHtml);
	}

	// Re-insert tool call blocks as collapsible details
	for (let i = 0; i < toolCallBlocks.length; i++) {
		const { name, args } = toolCallBlocks[i];
		let prettyArgs = args;
		try { prettyArgs = JSON.stringify(JSON.parse(args), null, 2); } catch {}
		const escapedArgs = escapeHtml(prettyArgs);
		result = result.replace(
			`%%TOOL_${i}%%`,
			`<details class="ai-inline-tool not-prose"><summary><span aria-hidden="true">⌘</span><span>${escapeHtml(name)}</span></summary><pre>${escapedArgs}</pre></details>`
		);
	}

	// Sanitize again after adding XpressClaw's own trace/tool markup. All dynamic
	// values inserted above were already escaped; this is defense in depth.
	result = DOMPurify.sanitize(result, {
		ADD_TAGS: ['details', 'summary'],
		ADD_ATTR: ['open'],
	});

	const formatted = options.openLinksInNewWindow || options.downloadAgentId ? formatLinks(result, options) : result;
	if (cacheKey !== null) writeCachedRender(cacheKey, formatted);
	return formatted;
}
