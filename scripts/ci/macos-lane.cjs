const { execFileSync } = require('node:child_process');
const { appendFileSync, readFileSync } = require('node:fs');
const { setTimeout: delay } = require('node:timers/promises');

const repo = 'ntntlang/ntnt';
const repoId = 1128621290;
const maintainerIds = new Map([['larimonious', 259506539], ['joshcramer', 73656]]);
const shaPattern = /^[0-9a-f]{40}$/;

// The private controller reserves one build per public run ID. Explicit
// reruns keep that ID, so use hosted macOS for a fresh test instead of
// consuming an older attempt's verdict. Admission remains private.
function beastmodeSource(env, event) {
  if (env.GITHUB_RUN_ATTEMPT !== '1' || env.NTNT_MACOS_HOSTED_ONLY === 'true'
    || env.GITHUB_REPOSITORY !== repo || env.GITHUB_REPOSITORY_ID !== String(repoId)
    || !maintainerIds.has(env.GITHUB_ACTOR)
    || String(maintainerIds.get(env.GITHUB_ACTOR)) !== env.GITHUB_ACTOR_ID
    || !maintainerIds.has(env.GITHUB_TRIGGERING_ACTOR)) return null;

  if (env.GITHUB_EVENT_NAME === 'push' && env.GITHUB_REF === 'refs/heads/main') {
    return shaPattern.test(env.GITHUB_SHA) ? env.GITHUB_SHA : null;
  }
  if (env.GITHUB_EVENT_NAME !== 'pull_request') return null;

  // On a pull_request event GITHUB_SHA is the synthetic merge commit, not the
  // PR head the private controller actually tested and reported against.
  const { base, head, user } = event.pull_request ?? {};
  if (base?.repo?.id !== repoId || base?.ref !== 'main' || head?.repo?.id !== repoId
    || !head?.ref || head.ref.toLowerCase().startsWith('ghsa-') || !shaPattern.test(head.sha)
    || user?.type !== 'User' || maintainerIds.get(user.login) !== user.id) return null;
  return head.sha;
}

function isSameTree(sha, cwd) {
  if (!shaPattern.test(sha)) return false;
  const tree = (ref) => execFileSync('git', ['rev-parse', '--verify', `${ref}^{tree}`], {
    cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'],
  }).trim();
  try {
    return tree(sha) === tree('HEAD');
  } catch {
    return false;
  }
}

// BEASTMODE builds one source at a time and reports `pending` when it takes
// ours. Wait `pickupMs` for that, and up to `resultMs` once it has. Hosted
// macOS often has no free runner, so leaving a build that is already running
// can fail CI although every test passes.
async function selectMacosLane({ runUrl, now, wait, pickupMs, resultMs, pollMs, getStatuses }) {
  const start = now();
  let deadline = start + pickupMs;
  while (true) {
    let statuses;
    try {
      statuses = await getStatuses(Math.max(1, deadline - now()));
    } catch {
      // A read outage is not evidence that either tests passed or failed.
    }
    if (now() > deadline) return 'hosted';

    // GitHub returns statuses newest first. Filter the publisher as well as the
    // context: a name alone would also match a status posted by another actor.
    const report = Array.isArray(statuses) && statuses.find((row) =>
      row?.context === 'ntnt-ci/beastmode-macos'
      && row.creator?.type === 'User' && row.creator.login === 'larimonious'
      && row.creator.id === maintainerIds.get('larimonious') && row.target_url === runUrl);
    if (report?.state === 'success') return 'beastmode';
    if (report?.state === 'failure') throw new Error('BEASTMODE macOS build or tests failed');
    if (report?.state === 'error') return 'hosted';
    if (report?.state === 'pending') deadline = start + resultMs;

    const remaining = deadline - now();
    if (remaining <= 0) return 'hosted';
    await wait(Math.min(pollMs, remaining));
  }
}

async function main(env) {
  const sha = beastmodeSource(env, JSON.parse(readFileSync(env.GITHUB_EVENT_PATH, 'utf8')));
  let lane = 'hosted';
  if (sha && !isSameTree(sha)) {
    console.log('Using hosted macOS: private head tree does not match the CI checkout');
  } else if (sha && /^[1-9][0-9]*$/.test(env.GITHUB_RUN_ID)) {
    const runUrl = `https://github.com/${repo}/actions/runs/${env.GITHUB_RUN_ID}`;
    console.log(`Waiting for BEASTMODE macOS on ${sha} (run ${env.GITHUB_RUN_ID})`);
    lane = await selectMacosLane({
      runUrl,
      now: () => performance.now(),
      wait: delay,
      pickupMs: 12 * 60_000,
      resultMs: 25 * 60_000,
      pollMs: 15_000,
      getStatuses: async (remainingMs) => {
        const response = await fetch(`https://api.github.com/repos/${repo}/commits/${sha}/statuses?per_page=100`, {
          headers: { Authorization: `Bearer ${env.GH_TOKEN}`, Accept: 'application/vnd.github+json' },
          redirect: 'error',
          signal: AbortSignal.timeout(Math.ceil(Math.min(remainingMs, 10_000))),
        });
        if (response.ok) return response.json();
        await response.body?.cancel();
      },
    });
  }
  console.log(`macOS lane: ${lane}`);
  appendFileSync(env.GITHUB_OUTPUT, `lane=${lane}\n`);
}

module.exports = { beastmodeSource, isSameTree, selectMacosLane };

if (require.main === module) {
  main(process.env).catch((error) => {
    console.error(error.message);
    process.exitCode = 1;
  });
}
