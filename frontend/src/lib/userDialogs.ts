import { invoke, isTauri } from '@tauri-apps/api/core';

let confirmationPending = false;

export async function confirmAction(message: string): Promise<boolean> {
	if (!isTauri()) return window.confirm(message);
	if (confirmationPending) return false;
	confirmationPending = true;
	try {
		return (await invoke<boolean>('show_desktop_message', { message, confirm: true })) === true;
	} catch (error) {
		console.error('Could not show the desktop confirmation', error);
		return false;
	} finally {
		confirmationPending = false;
	}
}

export async function showMessage(message: string): Promise<void> {
	if (isTauri()) {
		await invoke('show_desktop_message', { message, confirm: false });
	} else {
		window.alert(message);
	}
}
