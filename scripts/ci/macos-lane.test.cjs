const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const { mkdtempSync, rmSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { test } = require('node:test');
const { beastmodeSource, isSameTree, selectMacosLane } = require('./macos-lane.cjs');

test('private evidence can only replace testing the same source tree', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'macos-source-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const git = (...args) => execFileSync('git', ['-c', 'user.name=CI', '-c', 'user.email=ci@example.test',
    '-c', 'commit.gpgsign=false', ...args], { cwd: dir, encoding: 'utf8' }).trim();
  git('init', '-q');
  git('commit', '-q', '--allow-empty', '-m', 'PR head');
  const head = git('rev-parse', 'HEAD');
  git('commit', '-q', '--allow-empty', '-m', 'Different commit, same tree');
  assert.equal(isSameTree(head, dir), true);
  writeFileSync(join(dir, 'file'), 'Base branch change');
  git('add', 'file');
  git('commit', '-q', '-m', 'Changed tree');
  assert.equal(isSameTree(head, dir), false);
  assert.equal(isSameTree('0'.repeat(40), dir), false);
});

const repoId = 1128621290;
const headSha = 'a'.repeat(40);
const env = {
  GITHUB_REPOSITORY: 'ntntlang/ntnt',
  GITHUB_REPOSITORY_ID: String(repoId),
  GITHUB_RUN_ATTEMPT: '1',
  GITHUB_EVENT_NAME: 'pull_request',
  GITHUB_REF: 'refs/pull/1/merge',
  GITHUB_SHA: 'b'.repeat(40),
  GITHUB_ACTOR: 'larimonious',
  GITHUB_ACTOR_ID: '259506539',
  GITHUB_TRIGGERING_ACTOR: 'joshcramer',
};
const event = {
  pull_request: {
    head: { ref: 'topic', sha: headSha, repo: { id: repoId } },
    base: { ref: 'main', repo: { id: repoId } },
    user: { id: 73656, login: 'joshcramer', type: 'User' },
  },
};

test('trusted PRs look up their head SHA, not the synthetic merge SHA', () => {
  assert.equal(beastmodeSource(env, event), headSha);
});

test('an explicit rerun does not consult a prior BEASTMODE attempt', () => {
  assert.equal(beastmodeSource({ ...env, GITHUB_RUN_ATTEMPT: '2' }, event), null);
});

test('only trusted main pushes look up their commit SHA', () => {
  const push = { ...env, GITHUB_EVENT_NAME: 'push', GITHUB_REF: 'refs/heads/main' };
  assert.equal(beastmodeSource(push, {}), env.GITHUB_SHA);
  assert.equal(beastmodeSource({ ...push, GITHUB_REF: 'refs/heads/topic' }, {}), null);
});

test('forks, advisory branches, and non-maintainer PRs stay hosted', () => {
  for (const mutate of [
    (pr) => { pr.head.repo.id = 100; },
    (pr) => { pr.head.ref = 'ghsa-private'; },
    (pr) => { pr.user.id = 100; },
  ]) {
    const payload = structuredClone(event);
    mutate(payload.pull_request);
    assert.equal(beastmodeSource(env, payload), null);
  }
});

test('untrusted actors, noncanonical repositories, and the operator override stay hosted', () => {
  for (const override of [
    { GITHUB_ACTOR_ID: '100' },
    { GITHUB_TRIGGERING_ACTOR: 'contributor' },
    { GITHUB_REPOSITORY_ID: '100' },
    { NTNT_MACOS_HOSTED_ONLY: 'true' },
  ]) {
    assert.equal(beastmodeSource({ ...env, ...override }, event), null);
  }
});

const runUrl = 'https://github.com/ntntlang/ntnt/actions/runs/42';
const attestation = {
  context: 'ntnt-ci/beastmode-macos',
  creator: { id: 259506539, login: 'larimonious', type: 'User' },
  target_url: runUrl,
  state: 'success',
};

function fixture(replies) {
  let time = 0;
  let polls = 0;
  return {
    select: () => selectMacosLane({
      runUrl,
      now: () => time,
      wait: async (ms) => { time += ms; },
      pickupMs: 2,
      resultMs: 5,
      pollMs: 1,
      getStatuses: async () => {
        const reply = replies[Math.min(polls++, replies.length - 1)];
        if (reply instanceof Error) throw reply;
        return reply;
      },
    }),
    polls: () => polls,
  };
}

test('a current verified pass selects BEASTMODE', async () => {
  const probe = fixture([[attestation]]);
  assert.equal(await probe.select(), 'beastmode');
  assert.equal(probe.polls(), 1);
});

test('a result for another run or from another publisher is not evidence', async () => {
  const probe = fixture([[
    { ...attestation, creator: { ...attestation.creator, id: 2 } },
    { ...attestation, creator: { ...attestation.creator, type: 'Bot' } },
    { ...attestation, target_url: runUrl + '0' },
    { ...attestation, context: 'unrelated' },
  ]]);
  assert.equal(await probe.select(), 'hosted');
  assert.equal(probe.polls(), 3);
});

test('a newer pending result supersedes an old green result', async () => {
  const pending = { ...attestation, state: 'pending' };
  const probe = fixture([[pending, attestation], [attestation]]);
  assert.equal(await probe.select(), 'beastmode');
  assert.equal(probe.polls(), 2);
});

test('a private failure is not retried on hosted macOS', async () => {
  const probe = fixture([[{ ...attestation, state: 'failure' }, attestation]]);
  await assert.rejects(probe.select(), /BEASTMODE.*failed/);
  assert.equal(probe.polls(), 1);
});

test('an incomplete private job immediately falls back', async () => {
  const probe = fixture([[{ ...attestation, state: 'error' }]]);
  assert.equal(await probe.select(), 'hosted');
  assert.equal(probe.polls(), 1);
});

test('status API errors do not produce a pass', async () => {
  const probe = fixture([new Error('unavailable'), {}, []]);
  assert.equal(await probe.select(), 'hosted');
  assert.equal(probe.polls(), 3);
});

test('a success arriving after the wait budget cannot skip the hosted job', async () => {
  let time = 0;
  const lane = await selectMacosLane({
    runUrl,
    now: () => time,
    wait: async () => assert.fail('deadline already expired'),
    pickupMs: 2,
    resultMs: 5,
    pollMs: 1,
    getStatuses: async () => { time = 3; return [attestation]; },
  });
  assert.equal(lane, 'hosted');
});

test('a build BEASTMODE has started is waited for past the pickup limit', async () => {
  const pending = [{ ...attestation, state: 'pending' }];
  const late = fixture([[], pending, pending, pending, [attestation]]);
  assert.equal(await late.select(), 'beastmode');
  assert.equal(late.polls(), 5);
});

test('a build that never reports falls back at the result limit', async () => {
  const stuck = fixture([[{ ...attestation, state: 'pending' }]]);
  assert.equal(await stuck.select(), 'hosted');
  assert.equal(stuck.polls(), 6);
});

test('another run\'s pending build does not extend the wait', async () => {
  const other = fixture([[{ ...attestation, state: 'pending', target_url: `${runUrl}0` }]]);
  assert.equal(await other.select(), 'hosted');
  assert.equal(other.polls(), 3);
});
