import katex from 'katex';
import type { MarkedExtension, Token, TokensList } from 'marked';

export interface MathToken {
	type: 'mathBlock' | 'mathInline';
	raw: string;
	text: string;
	displayMode: boolean;
}

export interface MathMarkdownOptions {
	preprocessTex?: (tex: string) => string;
}

const MAX_KATEX_SIZE = 500;
const MAX_KATEX_EXPAND = 1000;

function isBackslashEscaped(value: string, index: number): boolean {
	let backslashes = 0;
	for (let cursor = index - 1; cursor >= 0 && value[cursor] === '\\'; cursor -= 1) {
		backslashes += 1;
	}
	return backslashes % 2 === 1;
}

function findUnescaped(value: string, needle: string, fromIndex: number): number {
	let cursor = fromIndex;
	while (cursor < value.length) {
		const idx = value.indexOf(needle, cursor);
		if (idx < 0) return -1;
		if (!isBackslashEscaped(value, idx)) return idx;
		cursor = idx + 1;
	}
	return -1;
}

function matchBlockMath(src: string): MathToken | undefined {
	const opener = /^[ ]{0,3}(\$\$|\\\[)/.exec(src);
	if (!opener) return undefined;

	const delimiter = opener[1];
	const closer = delimiter === '$$' ? '$$' : '\\]';
	const bodyStart = opener[0].length;
	const closeIdx = findUnescaped(src, closer, bodyStart);
	if (closeIdx < 0) return undefined;

	const afterClose = closeIdx + closer.length;
	const trailing = /^[ \t]*(?:\r?\n|$)/.exec(src.slice(afterClose));
	if (!trailing) return undefined;

	const tex = src.slice(bodyStart, closeIdx).trim();
	if (!tex) return undefined;

	return {
		type: 'mathBlock',
		raw: src.slice(0, afterClose + trailing[0].length),
		text: tex,
		displayMode: true,
	};
}

function matchInlineDollar(src: string, prevChar: string): MathToken | undefined {
	if (!src.startsWith('$') || src.startsWith('$$')) return undefined;
	if (prevChar && /[A-Za-z0-9\\$]/.test(prevChar)) return undefined;
	if (src.length < 3 || /[\s$]/.test(src[1])) return undefined;

	const lineEnd = src.indexOf('\n');
	const limit = lineEnd < 0 ? src.length : lineEnd;

	for (let idx = 1; idx < limit; idx += 1) {
		if (src[idx] !== '$') continue;
		if (isBackslashEscaped(src, idx)) continue;

		// The first unescaped `$` on the line is the only valid closing candidate;
		// literal dollar signs inside math must be escaped as `\$`.
		if (src[idx + 1] === '$') return undefined;
		if (/\s/.test(src[idx - 1])) return undefined;
		if (idx + 1 < src.length && /[0-9]/.test(src[idx + 1])) return undefined;

		const tex = src.slice(1, idx);
		if (!tex.trim()) return undefined;

		return {
			type: 'mathInline',
			raw: src.slice(0, idx + 1),
			text: tex,
			displayMode: false,
		};
	}

	return undefined;
}

function matchInlineDelimited(src: string, opener: string, closer: string, displayMode: boolean, prevChar: string): MathToken | undefined {
	if (!src.startsWith(opener)) return undefined;
	if (opener.startsWith('\\') && prevChar === '\\') return undefined;
	if (opener === '$$' && prevChar === '$') return undefined;

	const closeIdx = findUnescaped(src, closer, opener.length);
	if (closeIdx < 0) return undefined;

	const body = src.slice(opener.length, closeIdx);
	if (/\r?\n[ \t]*\r?\n/.test(body)) return undefined;

	const tex = body.trim();
	if (!tex) return undefined;

	return {
		type: 'mathInline',
		raw: src.slice(0, closeIdx + closer.length),
		text: tex,
		displayMode,
	};
}

function matchInlineMath(src: string, tokens?: Token[] | TokensList): MathToken | undefined {
	const lastToken = tokens && tokens.length > 0 ? tokens[tokens.length - 1] : undefined;
	const prevChar = lastToken?.type === 'escape'
		? (lastToken.text === '\\' ? '' : lastToken.text)
		: (lastToken?.raw ? lastToken.raw.slice(-1) : '');

	if (src.startsWith('$$')) {
		return matchInlineDelimited(src, '$$', '$$', true, prevChar);
	}
	if (src.startsWith('$')) {
		return matchInlineDollar(src, prevChar);
	}
	if (src.startsWith('\\(')) {
		return matchInlineDelimited(src, '\\(', '\\)', false, prevChar);
	}
	if (src.startsWith('\\[')) {
		return matchInlineDelimited(src, '\\[', '\\]', true, prevChar);
	}
	return undefined;
}

/**
 * Mask `$...$` and `$$...$$` spans with equal-length placeholders so Marked's
 * emphasis scanner never pairs `*` or `_` inside math with outer delimiters.
 */
function maskDollarMathForEmStrong(src: string): string {
	let result = '';
	let cursor = 0;

	while (cursor < src.length) {
		const nextDollar = src.indexOf('$', cursor);
		if (nextDollar < 0) {
			result += src.slice(cursor);
			break;
		}

		result += src.slice(cursor, nextDollar);
		const prevChar = nextDollar > 0 ? src[nextDollar - 1] : '';
		const slice = src.slice(nextDollar);
		const token = slice.startsWith('$$')
			? matchInlineDelimited(slice, '$$', '$$', true, prevChar)
			: matchInlineDollar(slice, prevChar);

		if (token && token.raw.length >= 2) {
			result += `[${'a'.repeat(token.raw.length - 2)}]`;
			cursor = nextDollar + token.raw.length;
		} else {
			result += '$';
			cursor = nextDollar + 1;
		}
	}

	return result;
}

function renderKatex(tex: string, displayMode: boolean, preprocessTex?: (tex: string) => string): string {
	const prepared = preprocessTex ? preprocessTex(tex) : tex;
	const html = katex.renderToString(prepared, {
		displayMode,
		throwOnError: false,
		strict: 'ignore',
		trust: false,
		maxSize: MAX_KATEX_SIZE,
		maxExpand: MAX_KATEX_EXPAND,
	});
	// DOMPurify removes MathML <annotation> tags while preserving their text
	// content, which would leak raw TeX source into <math> for screen readers
	// and copy/paste. Strip KaTeX's TeX annotation leaf before sanitization.
	return html.replace(/<annotation encoding="application\/x-tex">[^<]*<\/annotation>/g, '');
}

export function createMathExtension(options: MathMarkdownOptions = {}): MarkedExtension {
	return {
		hooks: {
			emStrongMask(src: string) {
				return maskDollarMathForEmStrong(src);
			},
		},
		extensions: [
			{
				name: 'mathBlock',
				level: 'block',
				start(src: string) {
					const match = /\r?\n[ ]{0,3}(?:\$\$|\\\[)/.exec(src);
					if (!match) return undefined;
					const newlineLen = match[0].startsWith('\r\n') ? 2 : 1;
					return match.index + newlineLen;
				},
				tokenizer(src: string) {
					return matchBlockMath(src);
				},
				renderer(token) {
					const math = token as unknown as MathToken;
					return `${renderKatex(math.text, true, options.preprocessTex)}\n`;
				},
			},
			{
				name: 'mathInline',
				level: 'inline',
				start(src: string) {
					const match = /\$|\\\(|\\\[/.exec(src);
					return match ? match.index : undefined;
				},
				tokenizer(src: string, tokens) {
					return matchInlineMath(src, tokens);
				},
				renderer(token) {
					const math = token as unknown as MathToken;
					return renderKatex(math.text, math.displayMode, options.preprocessTex);
				},
			},
		],
	};
}
