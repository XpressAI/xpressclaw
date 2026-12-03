export interface McpHeaderDraft {
	auth: 'none' | 'bearer' | 'basic';
	token: string;
	username: string;
	password: string;
	rows: { name: string; value: string }[];
}

const controlCharacter = /[\x00-\x1f\x7f]/;
const invalidHeaderValue = /[\x00-\x08\x0a-\x1f\x7f]/;
const bearerScheme = /^Bearer(?:\s+(.*))?$/is;
const invalidNameCharacter = /[^!#$%&'*+.^_`|~0-9a-z-]/i;

export function editMcpHeaders(headers?: Record<string, string> | null): McpHeaderDraft {
	const draft: McpHeaderDraft = { auth: 'none', token: '', username: '', password: '', rows: [] };
	for (const [name, value] of Object.entries(headers ?? {})) {
		if (name.trim().toLowerCase() !== 'authorization' || draft.auth !== 'none') {
			draft.rows.push({ name, value });
			continue;
		}
		const authorization = value.trim();
		const bearer = bearerScheme.exec(authorization);
		if (bearer) {
			draft.auth = 'bearer';
			draft.token = bearer[1] ?? '';
			continue;
		}
		const basic = /^Basic\s+(\S+)$/i.exec(authorization);
		if (basic) {
			try {
				const bytes = Uint8Array.from(atob(basic[1]), c => c.charCodeAt(0));
				const credentials = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(bytes);
				const colon = credentials.indexOf(':');
				if (colon >= 0 && credentials !== ':' && !controlCharacter.test(credentials)) {
					draft.auth = 'basic';
					draft.username = credentials.slice(0, colon);
					draft.password = credentials.slice(colon + 1);
					continue;
				}
			} catch {
				// Keep credentials with another encoding editable in their original form.
			}
		}
		draft.rows.push({ name, value });
	}
	return draft;
}

export function cleanBearerToken(input: string): string {
	return input.trimStart().replace(/^Bearer\s+/i, '').trimEnd();
}

type HeaderResult = { headers: Record<string, string>; error?: never } | { error: string; headers?: never };

export function buildMcpHeaders(draft: McpHeaderDraft): HeaderResult {
	const entries: [string, string][] = [];
	if (draft.auth === 'bearer') {
		entries.push(['Authorization', `Bearer ${cleanBearerToken(draft.token)}`]);
	} else if (draft.auth === 'basic') {
		if (!draft.username && !draft.password) return { error: 'Enter a username or password for Basic auth.' };
		if (draft.username.includes(':')) return { error: 'A Basic auth username cannot contain a colon.' };
		if (controlCharacter.test(draft.username) || controlCharacter.test(draft.password)) {
			return { error: 'Remove control characters from the Basic auth username or password.' };
		}
		const bytes = new TextEncoder().encode(`${draft.username}:${draft.password}`);
		const encoded = btoa(Array.from(bytes, byte => String.fromCharCode(byte)).join(''));
		entries.push(['Authorization', `Basic ${encoded}`]);
	}

	const names = new Set<string>();
	for (const [index, row] of draft.rows.entries()) {
		const name = row.name.trim();
		const value = row.value.trim();
		if (!name && !value) continue;
		const label = `Header ${index + 1}`;
		if (!name) return { error: `${label} needs a name.` };
		const invalidAt = name.search(invalidNameCharacter);
		if (invalidAt >= 0) return { error: `${label} has an invalid name character at position ${invalidAt + 1}.` };
		const lower = name.toLowerCase();
		if (lower === 'authorization' && draft.auth !== 'none') return { error: `${label} duplicates the Authorization header supplied by the selected authentication method.` };
		if (names.has(lower)) return { error: `${label} repeats an earlier header name. Rename or remove it.` };
		if (invalidHeaderValue.test(value)) return { error: `Remove line breaks and control characters from the value of header ${index + 1}.` };
		names.add(lower);
		entries.push([name, value]);
	}
	// Apply the same token checks to users entering Authorization as a custom row.
	const authorization = entries.find(([name]) => name.toLowerCase() === 'authorization');
	const bearer = authorization && bearerScheme.exec(authorization[1]);
	if (authorization && bearer) {
		const token = (bearer[1] ?? '').trim();
		if (!token) return { error: 'Enter a bearer token.' };
		const gap = token.search(/[\s\p{Cc}\p{Cf}]/u);
		if (gap >= 0) return { error: `Remove the whitespace or invisible character at position ${gap + 1} in the bearer token.` };
		authorization[1] = `Bearer ${token}`;
	}
	return { headers: Object.fromEntries(entries) };
}
