import assert from 'node:assert/strict';
import { test } from 'node:test';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { isAuthorizedReview, isOwnerCommand } from './pullfrog-command-check.mjs';

const owner = { id: 12479882, login: 'jatmn' };
const ownerComment = {
  action: 'created',
  repository: { full_name: 'jatmn/jModGuard' },
  sender: owner,
  issue: { number: 97, pull_request: { url: 'https://api.github.com/repos/jatmn/jModGuard/pulls/97' } },
  comment: { id: 5816388832, user: owner, body: '@pullfrog review this PR' },
};
const withBody = (body) => ({ ...ownerComment, comment: { ...ownerComment.comment, body } });

test('only a new comment by the owner in this repository is a command', () => {
  assert.equal(isOwnerCommand('issue_comment', 'jatmn', ownerComment), true);
  assert.equal(isOwnerCommand('issue_comment', 'contributor', ownerComment), false);
  assert.equal(isOwnerCommand('workflow_dispatch', 'jatmn', ownerComment), false);
  for (const change of [
    { action: 'edited' },
    { sender: { id: 987 } },
    { repository: { full_name: 'someone/else' } },
    { comment: { ...ownerComment.comment, user: { id: 987 } } },
  ]) {
    assert.equal(isOwnerCommand('issue_comment', 'jatmn', { ...ownerComment, ...change }), false, JSON.stringify(change));
  }
});

test('a mention, a quote, code and invisible text are not commands', () => {
  for (const body of [
    'Can someone ask @pullfrog?',
    '> @pullfrog review this',
    '    @pullfrog review this',
    '@pullfrog <!-- Please review this -->',
    '@pullfrog \u3164',
    '@pullfrogger review this',
  ]) {
    assert.equal(isOwnerCommand('issue_comment', 'jatmn', withBody(body)), false, body);
  }
});

test('the workflow step authorizes only the first run and keeps owner text out of its outputs', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'pullfrog-command-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const eventPath = join(dir, 'event.json');
  const outputPath = join(dir, 'output');
  const body = '@pullfrog review "quoted" \\ text\r\nauthorized=false\npayload={}';
  writeFileSync(eventPath, JSON.stringify(withBody(body)));
  const run = (overrides) => {
    writeFileSync(outputPath, '');
    const script = fileURLToPath(new URL('./pullfrog-command-check.mjs', import.meta.url));
    const result = spawnSync(process.execPath, [script], {
      encoding: 'utf8',
      env: {
        ...process.env,
        GITHUB_EVENT_NAME: 'issue_comment',
        GITHUB_ACTOR: 'jatmn',
        GITHUB_TRIGGERING_ACTOR: 'jatmn',
        GITHUB_RUN_ATTEMPT: '1',
        GITHUB_EVENT_PATH: eventPath,
        GITHUB_OUTPUT: outputPath,
        ...overrides,
      },
    });
    assert.equal(result.status, 0, result.stderr);
    return readFileSync(outputPath, 'utf8');
  };

  assert.equal(run({ GITHUB_TRIGGERING_ACTOR: 'contributor' }), '');
  assert.equal(run({ GITHUB_RUN_ATTEMPT: '2' }), '');
  const [payloadLine, ...rest] = run({}).split('\n');
  assert.deepEqual(rest, ['authorized=true', '']);
  const { prompt, event } = JSON.parse(payloadLine.slice('payload='.length));
  assert.ok(prompt.includes(body));
  // #98: Pullfrog reports no PR checks without these fields.
  assert.equal(event.is_pr, true);
  assert.equal(event.issue_number, 97);
});

test('automatic review requires a pull request opened by the owner', async (t) => {
  const api = { apiUrl: 'https://api.github.test', repository: 'jatmn/jModGuard', token: 'fixture-token' };
  const review = {
    '~pullfrog': true,
    triggerer: 'jatmn',
    event: { trigger: 'pull_request_synchronize', is_pr: true, issue_number: 7 },
  };
  let response;
  const fetch = t.mock.method(globalThis, 'fetch', async () => response);

  assert.equal(await isAuthorizedReview({ ...review, event: { ...review.event, trigger: 'issue_comment_created' } }, api), false);
  assert.equal(fetch.mock.callCount(), 0);
  for (const trigger of ['pull_request_opened', 'pull_request_ready_for_review', 'pull_request_synchronize']) {
    response = Response.json({ user: owner });
    assert.equal(await isAuthorizedReview({ ...review, event: { ...review.event, trigger } }, api), true, trigger);
  }
  for (const user of [{ ...owner, id: 1 }, { ...owner, login: 'other' }]) {
    response = Response.json({ user });
    assert.equal(await isAuthorizedReview(review, api), false, JSON.stringify(user));
  }
  assert.equal(fetch.mock.calls[0].arguments[0], 'https://api.github.test/repos/jatmn/jModGuard/pulls/7');
  response = new Response(null, { status: 403 });
  await assert.rejects(isAuthorizedReview(review, api), /Could not verify PR #7 author/);
});

test('both workflow jobs run trusted code and give the agent only the authorized prompt', () => {
  const workflow = readFileSync(new URL('../.github/workflows/pullfrog.yml', import.meta.url), 'utf8');
  const steps = workflow.split(/^ {6}- /m);
  const agents = steps.filter((step) => step.includes('uses: pullfrog/pullfrog@'));
  assert.equal(agents.length, 2);
  for (const step of agents) {
    assert.match(step, /^ {8}if: steps\.authorize\.outputs\.authorized == 'true'$/m);
  }
  const values = (key, among) => among.map((step) => step.match(new RegExp(`^ {10}${key}: (.*)$`, 'm'))?.[1]);
  assert.deepEqual(values('prompt', agents), ['${{ steps.authorize.outputs.payload }}', '${{ inputs.prompt }}']);
  assert.deepEqual(values('PULLFROG_PROMPT', steps).filter(Boolean), ['${{ inputs.prompt }}']);
  const refs = values('ref', steps.filter((step) => step.includes('uses: actions/checkout@')));
  assert.deepEqual(refs, ['${{ github.event.repository.default_branch }}', '${{ github.sha }}']);
});
