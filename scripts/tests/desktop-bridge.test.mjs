// Run after building the desktop crate so the manifest describes Tauri's resolved ACL.
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import vm from 'node:vm';

const root = fileURLToPath(new URL('../../', import.meta.url));
const frontend = createRequire(join(root, 'frontend/package.json'));
const ts = frontend('typescript');
const { parse } = frontend('svelte/compiler');
const read = path => readFileSync(path, 'utf8');

function* scripts(directory) {
	for (const entry of readdirSync(directory, { withFileTypes: true })) {
		const path = join(directory, entry.name);
		if (entry.isDirectory()) yield* scripts(path);
		else if (entry.name.endsWith('.ts')) yield [path, read(path)];
		else if (entry.name.endsWith('.svelte')) {
			const source = read(path);
			const component = parse(source, { modern: true });
			for (const script of [component.module, component.instance]) {
				if (script) yield [path, source.slice(script.content.start, script.content.end)];
			}
		}
	}
}

test('frontend Desktop commands are registered and available to both selected profile types', () => {
	const desktop = join(root, 'crates/xpressclaw-tauri');
	const acl = JSON.parse(read(join(desktop, 'gen/schemas/acl-manifests.json')))['__app-acl__'].permissions;
	const handlers = read(join(desktop, 'src/main.rs')).match(/tauri::generate_handler!\[([^\]]+)\]/)[1];
	const registered = new Set(Array.from(handlers.matchAll(/(?:\w+::)+(\w+)/g), match => match[1]));
	// These legacy status commands are deliberately local-only.
	const localOnly = new Set(['get_health', 'get_server_port', 'get_status', 'open_browser']);
	const used = new Set();
	for (const [path, code] of scripts(join(root, 'frontend/src'))) {
		const visit = node => {
			const module = ts.isImportDeclaration(node) ? node.moduleSpecifier
				: ts.isCallExpression(node) && node.expression.kind === ts.SyntaxKind.ImportKeyword ? node.arguments[0] : null;
			if (module && ts.isStringLiteral(module) && module.text.startsWith('@tauri-apps/')) {
				assert.equal(module.text, '@tauri-apps/api/core', `Audit the native permissions and profile scope for ${module.text} in ${path}`);
			}
			if (ts.isCallExpression(node) && !path.endsWith('userDialogs.ts')) {
				const target = node.expression;
				const name = ts.isIdentifier(target) ? target.text
					: ts.isPropertyAccessExpression(target) && ts.isIdentifier(target.expression) && target.expression.text === 'window' ? target.name.text : '';
				assert.ok(name !== 'confirm' && name !== 'alert', `Use the browser/Desktop dialog helper in ${path}`);
			}
			if (ts.isCallExpression(node) && ts.isIdentifier(node.expression) && node.expression.text === 'invoke') {
				assert.ok(node.arguments[0] && ts.isStringLiteral(node.arguments[0]), `Classify the Desktop call in ${path}`);
				used.add(node.arguments[0].text);
			}
			ts.forEachChild(node, visit);
		};
		visit(ts.createSourceFile(path, code, ts.ScriptTarget.Latest, false, ts.ScriptKind.TS));
	}
	assert.ok(used.has('open_workspace_window'));
	for (const command of used) {
		assert.ok(registered.has(command), `Unregistered Desktop command: ${command}`);
		assert.ok(acl['desktop-local-commands'].commands.allow.includes(command), `Missing local grant: ${command}`);
		assert.equal(acl['desktop-profile-commands'].commands.allow.includes(command), !localOnly.has(command),
			`Review which profiles expose ${command} and grant it only in those profiles`);
	}
	for (const id of ['desktop-local-commands', 'desktop-profile-commands']) {
		for (const name of acl[id].commands.allow) assert.ok(registered.has(name), `Stale permission for ${name}`);
	}
});

test('the PCM worklet flushes a partial block in sample order before stopping', () => {
	let Processor;
	const output = [];
	class Worklet {
		port = { postMessage: value => output.push(value) };
	}
	vm.runInNewContext(read(join(root, 'frontend/static/dictation-processor.js')), {
		AudioWorkletProcessor: Worklet, registerProcessor: (_, type) => { Processor = type; },
	});
	const recorder = new Processor();
	const block = new Float32Array(2048).fill(0.5);
	recorder.process([[block]]);
	recorder.process([[Float32Array.of(-2, 0, 2)]]);
	recorder.port.onmessage();
	assert.equal(output[0].length, 2048);
	assert.equal(output[0][0], 16384);
	assert.deepEqual(Array.from(output[1]), [-32768, 0, 32767]);
	assert.equal(output[2], null);
	assert.equal(recorder.process([[block]]), false);
});
