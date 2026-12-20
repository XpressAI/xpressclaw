import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';

import {
  expectedRunnerIds,
  runnerMatrix,
  updateRunnerVersions,
  validateRunnerVersions,
} from './runner-versions.mjs';

const manifestUrl = new URL('../harnesses/runner-versions.json', import.meta.url);
const harnessWorkflowUrl = new URL('../.github/workflows/harnesses.yml', import.meta.url);
const releaseWorkflowUrl = new URL('../.github/workflows/release.yml', import.meta.url);
const nativeHarnessUrl = new URL('../harnesses/native/', import.meta.url);
const dockerBakeUrl = new URL('../harnesses/docker-bake.hcl', import.meta.url);

const expectedAcpCommands = {
  codex: ['codex-acp'],
  claude: ['claude-agent-acp'],
  antigravity: ['agy', 'acp', '--process-per-session'],
  'deepseek-harness': ['dsh-acp'],
  'github-copilot': ['copilot', '--acp'],
  junie: ['junie', '--acp=true'],
  kimi: ['kimi', 'acp'],
  opencode: ['opencode', 'acp'],
  jouzu: ['jouzu', 'acp'],
  pi: ['pi-acp'],
  qwen: ['qwen', '--acp', '--experimental-skills'],
  cline: ['cline', '--acp'],
  cursor: ['cursor-agent', 'acp'],
  glm: ['glm-acp-agent'],
  grok: ['grok', 'agent', 'stdio'],
  kilo: ['kilo', 'acp'],
  'mistral-vibe': ['vibe-acp'],
  muse: ['muse', 'acp'],
};

async function manifest() {
  return JSON.parse(await readFile(manifestUrl, 'utf8'));
}

function packageName(spec) {
  return spec.slice(0, spec.lastIndexOf('@'));
}

function antigravityRelease() {
  return {
    tag_name: '1.6.0', draft: false, prerelease: false,
    assets: ['x64', 'arm64'].map((architecture, index) => ({
      name: `agy_cli_linux_${architecture}.tar.gz`,
      browser_download_url: `https://github.com/google-antigravity/antigravity-cli/releases/download/1.6.0/agy_cli_linux_${architecture}.tar.gz`,
      digest: `sha256:${(index ? 'b' : 'a').repeat(64)}`,
    })),
  };
}

test('the checked-in runner manifest is complete and produces exact build arguments', async () => {
  const input = await manifest();
  validateRunnerVersions(input);
  const matrix = runnerMatrix(input);

  assert.deepEqual(matrix.map((runner) => runner.id), expectedRunnerIds);
  for (const runner of matrix) {
    const buildArgs = Object.fromEntries(
      runner.build_args.split('\n').map((line) => line.split(/=(.*)/s, 2)),
    );
    assert.match(runner.build_args, new RegExp(`(^|\\n)RUNNER_VERSION=${runner.version}$`));
    assert.match(buildArgs.ACP_SMOKE_COMMAND_B64, /^[A-Za-z0-9+/]+={0,2}$/);
    assert.deepEqual(
      JSON.parse(Buffer.from(buildArgs.ACP_SMOKE_COMMAND_B64, 'base64').toString('utf8')),
      expectedAcpCommands[runner.id],
    );
    assert.doesNotMatch(runner.build_args, /(^|[=@])latest($|\n)/);
  }
  assert.deepEqual(
    Object.fromEntries(Object.entries(input.runners).map(([id, runner]) => [id, runner.acp_command])),
    expectedAcpCommands,
  );
});

test('convenience native builds retain usable ACP smoke defaults', async () => {
  for (const id of ['codex', 'claude']) {
    const dockerfile = await readFile(new URL(`${id}/Dockerfile`, nativeHarnessUrl), 'utf8');
    const encoded = dockerfile.match(/^ARG ACP_SMOKE_COMMAND_B64=(\S+)$/m)?.[1];
    assert.ok(encoded, `${id} Dockerfile must provide a direct-build smoke command`);
    assert.deepEqual(
      JSON.parse(Buffer.from(encoded, 'base64').toString('utf8')),
      expectedAcpCommands[id],
    );
  }

  const dockerBake = await readFile(dockerBakeUrl, 'utf8');
  assert.doesNotMatch(dockerBake, /target "native-deepseek-harness(?:-docker)?"/);
});

test('only Muse opts into raw binaries and both downloads require a digest', async () => {
  const input = await manifest();
  const runners = runnerMatrix(input).filter(({ build_args }) => /^AGENT_FORMAT=raw$/m.test(build_args));
  assert.deepEqual(runners.map(({ id }) => id), ['muse']);
  for (const arch of ['AMD64', 'ARM64']) {
    const invalid = structuredClone(input);
    invalid.runners.muse.build_args[`AGENT_SHA256_${arch}`] = '';
    assert.throws(() => validateRunnerVersions(invalid), /required for raw binaries/);
  }
});

test('Pi and Jouzu image startup exercise their production MCP wrappers', async () => {
  const dockerfile = await readFile(new URL('npm/Dockerfile', nativeHarnessUrl), 'utf8');
  assert.match(dockerfile, /if \[ "\$\{AGENT_KIND\}" = "pi" \]; then/);
  assert.match(
    dockerfile,
    /XPRESSCLAW_PI_MCP_CONFIG=\/tmp\/pi-mcp-smoke\.json \\\n\s+timeout 30 \/opt\/xpressclaw\/pi-with-mcp --mode rpc --offline --no-session/,
  );
  assert.match(dockerfile, /if \[ "\$\{AGENT_KIND\}" = "jouzu" \]; then/);
  assert.match(
    dockerfile,
    /XPRESSCLAW_JOUZU_MCP_CONFIG=\/tmp\/jouzu-mcp-smoke\.json \\\n\s+timeout 30 \/opt\/xpressclaw\/jouzu-with-mcp --mode rpc --offline --no-session/,
  );
});

test('image and release workflows resolve the same immutable runner revision', async () => {
  const [harnessWorkflow, releaseWorkflow] = await Promise.all([
    readFile(harnessWorkflowUrl, 'utf8'),
    readFile(releaseWorkflowUrl, 'utf8'),
  ]);

  assert.match(harnessWorkflow, /runner_tag=\$\(bash scripts\/runner-revision\.sh\)/);
  assert.match(
    harnessWorkflow,
    /group: harness-images-\$\{\{ github\.event_name == 'pull_request' && github\.ref \|\| github\.sha \}\}/,
  );
  assert.match(
    harnessWorkflow,
    /cancel-in-progress: \$\{\{ github\.event_name == 'pull_request' \}\}/,
  );
  assert.match(
    harnessWorkflow,
    /xpressclaw-runner-\$\{\{ matrix\.runner\.id \}\}\$\{\{ matrix\.variant\.suffix \}\}:\$\{\{ needs\.runner-matrix\.outputs\.runner_tag \}\}/,
  );
  assert.doesNotMatch(harnessWorkflow, /xpressclaw-runner-.*:\$\{\{ github\.sha \}\}/);
  assert.match(releaseWorkflow, /node scripts\/release-plan\.mjs/);
  assert.match(
    releaseWorkflow,
    /XPRESSCLAW_RUNNER_TAG: \$\{\{ needs\.release-metadata\.outputs\.runner_tag \}\}/,
  );
});

test('updates tracked registry and npm sources while leaving a pinned runner unchanged', async () => {
  const input = await manifest();
  const pinnedClaude = structuredClone(input.runners.claude);
  input.runners.claude.auto_update = false;
  input.runners.claude.pin_reason = 'test pin';
  input.runners['deepseek-harness'].auto_update = true;
  delete input.runners['deepseek-harness'].pin_reason;

  const agents = [];
  for (const runner of Object.values(input.runners)) {
    for (const source of runner.sources) {
      if (source.kind !== 'acp-registry' || agents.some((agent) => agent.id === source.id)) continue;
      const agent = {
        id: source.id,
        version: '9.9.9',
        distribution: {},
      };
      if (source.target === 'package') {
        agent.distribution.npx = {
          package: `${packageName(runner.build_args[source.arg])}@9.9.9`,
        };
      }
      if (source.target === 'binary') {
        const path = runner.build_args.AGENT_PATH;
        const archive = (arch) => source.id === 'muse-code'
          ? `https://example.test/download/?version=9.9.9&file=muse-${arch}-linux`
          : `https://example.test/${source.id}-${arch}.tgz`;
        agent.distribution.binary = {
          'linux-x86_64': {
            archive: archive('amd64'),
            cmd: `./${path}`,
            sha256: 'a'.repeat(64),
          },
          'linux-aarch64': {
            archive: archive('arm64'),
            cmd: `./${path}`,
            sha256: 'b'.repeat(64),
          },
        };
      }
      agents.push(agent);
    }
  }

  const updated = await updateRunnerVersions(input, {
    registry: { agents },
    npmVersion: async () => '8.8.8',
    githubRelease: async () => antigravityRelease(),
  });

  assert.equal(updated.runners.codex.version, '9.9.9');
  assert.equal(updated.runners.codex.build_args.CODEX_ACP_VERSION, '9.9.9');
  const restoredClaude = { ...updated.runners.claude, auto_update: true };
  delete restoredClaude.pin_reason;
  assert.deepEqual(restoredClaude, pinnedClaude);
  assert.equal(
    updated.runners['deepseek-harness'].build_args.AGENT_PACKAGE,
    '@openma/deepseek-harness-acp@8.8.8',
  );
  assert.equal(updated.runners.jouzu.version, '8.8.8');
  assert.equal(updated.runners.jouzu.build_args.AGENT_PACKAGE, 'jouzu@8.8.8');
  assert.equal(updated.runners.pi.build_args.AGENT_EXTRA_PACKAGES, '@earendil-works/pi-coding-agent@8.8.8');
  assert.equal(updated.runners.pi.build_args.PI_MCP_PACKAGE, 'pi-mcp-adapter@8.8.8');
  assert.equal(
    updated.runners.cursor.build_args.AGENT_ARCHIVE_AMD64,
    'https://example.test/cursor-amd64.tgz',
  );
  assert.equal(updated.runners.cursor.build_args.AGENT_SHA256_ARM64, 'b'.repeat(64));
  assert.equal(updated.runners.muse.build_args.AGENT_FORMAT, 'raw');
  assert.equal(
    updated.runners.muse.build_args.AGENT_ARCHIVE_ARM64,
    'https://example.test/download/?version=9.9.9&file=muse-arm64-linux',
  );
  assert.equal(updated.runners.muse.build_args.AGENT_SHA256_AMD64, 'a'.repeat(64));
  assert.equal(updated.runners.antigravity.version, '1.6.0');
  assert.equal(updated.runners.antigravity.build_args.AGENT_SHA256_ARM64, 'b'.repeat(64));
  assert.match(updated.runners.antigravity.build_args.AGENT_ARCHIVE_AMD64, /\/1\.6\.0\/agy_cli_linux_x64.tar.gz$/);
});

test('official release updates require both architecture assets and verified digests', async () => {
  const input = await manifest();
  for (const [id, runner] of Object.entries(input.runners)) {
    if (id === 'antigravity') continue;
    runner.auto_update = false;
    runner.pin_reason = 'test pin';
  }
  for (const mutate of [
    (release) => release.assets.pop(),
    (release) => { release.assets[0].digest = null; },
    (release) => { release.assets[0].browser_download_url = 'https://example.invalid/replacement.tar.gz'; },
    (release) => { release.prerelease = true; },
  ]) {
    const release = antigravityRelease();
    mutate(release);
    await assert.rejects(updateRunnerVersions(input, { githubRelease: async () => release }), /release requires|stable versioned release/);
  }
});

test('rejects an unexpected binary layout instead of publishing a broken image', async () => {
  const input = await manifest();
  for (const runner of Object.values(input.runners)) {
    runner.auto_update = false;
    runner.pin_reason = 'test pin';
  }
  input.runners.cursor.auto_update = true;
  delete input.runners.cursor.pin_reason;

  await assert.rejects(
    updateRunnerVersions(input, {
      registry: {
        agents: [
          {
            id: 'cursor',
            version: '9.9.9',
            distribution: {
              binary: {
                'linux-x86_64': { archive: 'https://example.test/amd64.tgz', cmd: './moved/cursor' },
                'linux-aarch64': { archive: 'https://example.test/arm64.tgz', cmd: './moved/cursor' },
              },
            },
          },
        ],
      },
      npmVersion: async () => '8.8.8',
    }),
    /registry command changed/,
  );
});

test('rejects an unexpected registry package identity', async () => {
  const input = await manifest();
  for (const runner of Object.values(input.runners)) {
    runner.auto_update = false;
    runner.pin_reason = 'test pin';
  }
  input.runners['github-copilot'].auto_update = true;
  delete input.runners['github-copilot'].pin_reason;

  await assert.rejects(
    updateRunnerVersions(input, {
      registry: {
        agents: [
          {
            id: 'github-copilot-cli',
            version: '9.9.9',
            distribution: { npx: { package: '@example/other-agent@9.9.9' } },
          },
        ],
      },
      npmVersion: async () => '8.8.8',
    }),
    /source changed package identity/,
  );
});
