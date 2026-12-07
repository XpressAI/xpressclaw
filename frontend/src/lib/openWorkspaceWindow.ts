import { invoke, isTauri } from '@tauri-apps/api/core';

export const WORKSPACE_WINDOW_PARAM = '_xpressclaw_window';

let windowCounter = 0;

function nextWindowLabel(): string {
	windowCounter += 1;
	return `workspace-${Date.now()}-${windowCounter}`;
}

export async function openWorkspaceWindow(path: string, title = 'xpressclaw'): Promise<void> {
	const url = new URL(path, window.location.href);
	url.searchParams.delete(WORKSPACE_WINDOW_PARAM);
	if (isTauri()) {
		await invoke('open_workspace_window', { url: url.href, title });
		return;
	}
	url.searchParams.set(WORKSPACE_WINDOW_PARAM, nextWindowLabel());
	window.open(url.href, '_blank', 'popup,width=1200,height=800');
}
