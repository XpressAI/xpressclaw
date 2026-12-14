import type { WorkspaceTabKind } from '$lib/workspace';

export const SETTINGS_SECTIONS: {
	kind: WorkspaceTabKind;
	label: string;
	shortLabel: string;
	href: string;
}[] = [
	{ kind: 'settings', label: 'Profile', shortLabel: 'P', href: '/settings' },
	{ kind: 'settings-harnesses', label: 'Harnesses', shortLabel: 'H', href: '/settings/harnesses' },
	{ kind: 'settings-speech', label: 'Speech', shortLabel: 'S', href: '/settings/speech' },
	{ kind: 'settings-connect', label: 'Xpress AI Connect', shortLabel: 'X', href: '/settings/connect' },
	{ kind: 'settings-mobile', label: 'Mobile App', shortLabel: 'Mo', href: '/settings/mobile' },
	{ kind: 'settings-sync', label: 'Project sync', shortLabel: '↕', href: '/settings/sync' },
	{ kind: 'settings-collaboration', label: 'Local collaboration', shortLabel: 'C', href: '/settings/collaboration' },
	{ kind: 'settings-proxy', label: 'Proxy', shortLabel: 'N', href: '/settings/proxy' },
	{ kind: 'settings-mcp', label: 'MCP servers', shortLabel: 'M', href: '/settings/mcp' },
	{ kind: 'settings-server', label: 'Instance', shortLabel: 'I', href: '/settings/server' },
];
