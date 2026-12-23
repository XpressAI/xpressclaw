<script lang="ts">
	import { page } from '$app/stores';
	import TaskView from './TaskView.svelte';

	let taskId = $derived($page.params.id!);
	let route = $derived(`${$page.url.pathname}${$page.url.search}`);
</script>

{#key taskId}
	<TaskView {taskId} {route} />
{/key}
