import fs from 'node:fs';

const READY_LABELS = new Set(['ready', 'good first issue']);
const NEEDS_ISSUE_LABEL = 'needs-approved-issue';
const OVERRIDE_LABEL = 'gate/override';
const FIRST_TIME_LABEL = 'first-time-contributor';
const EXEMPT_ASSOCIATIONS = new Set(['OWNER', 'MEMBER', 'COLLABORATOR']);
const RELEVANT_LABELS = new Set([NEEDS_ISSUE_LABEL, OVERRIDE_LABEL]);
const COMMENT_MARKER = '<!-- pr-issue-gate -->';
const DAY_MS = 24 * 60 * 60 * 1000;
const GRACE_MS = 7 * DAY_MS;
const MAX_STACK_DEPTH = 10;

const CLOSING_REFS_GQL = `
  query($owner: String!, $repo: String!, $number: Int!) {
    repository(owner: $owner, name: $repo) {
      pullRequest(number: $number) {
        closingIssuesReferences(first: 20) {
          nodes { number state labels(first: 50) { nodes { name } } }
        }
      }
    }
  }
`;

export function parseAllowlist(text) {
  return new Set(
    text
      .split(/\r?\n/)
      .map((line) => line.replace(/#.*$/, '').trim().toLowerCase())
      .filter(Boolean)
  );
}

export function extractClosingIssueNumbers(body) {
  if (!body) return [];
  const re = /\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\s+#(\d+)\b/gi;
  const seen = new Set();
  for (let m; (m = re.exec(body)) !== null; ) seen.add(Number(m[1]));
  return [...seen];
}

const hasLabel = (labels, target) =>
  (labels || []).some((l) => (l.name || '').toLowerCase() === target);

const hasReadyLabel = (labels) =>
  (labels || []).some((l) => READY_LABELS.has((l.name || '').toLowerCase()));

function loadAllowlist(allowlistPath, core) {
  try {
    return parseAllowlist(fs.readFileSync(allowlistPath, 'utf8'));
  } catch (err) {
    if (err.code === 'ENOENT') {
      core.warning(`${allowlistPath} not found; using empty allowlist.`);
      return new Set();
    }
    throw err;
  }
}

export async function runGate({
  github,
  context,
  core,
  mode = 'observe',
  allowlistPath = '.github/pr-gate-allowlist.txt',
}) {
  const { owner, repo } = context.repo;
  const normalizedMode = (mode || 'observe').trim().toLowerCase();
  const prApprovedCache = new Map();
  const issueReadyCache = new Map();

  async function getDefaultBranch() {
    if (context.payload.repository?.default_branch) return context.payload.repository.default_branch;
    const { data } = await github.rest.repos.get({ owner, repo });
    return data.default_branch;
  }

  async function isIssueOpenAndReady(issueNumber) {
    if (issueReadyCache.has(issueNumber)) return issueReadyCache.get(issueNumber);
    try {
      const { data: issue } = await github.rest.issues.get({ owner, repo, issue_number: issueNumber });
      const ok = !issue.pull_request && issue.state === 'open' && hasReadyLabel(issue.labels);
      issueReadyCache.set(issueNumber, ok);
      return ok;
    } catch (err) {
      if (err.status === 404) {
        issueReadyCache.set(issueNumber, false);
        return false;
      }
      throw err;
    }
  }

  async function findApprovedIssue(pr, defaultBranch, depth = 0, visited = new Set()) {
    if (prApprovedCache.has(pr.number)) return prApprovedCache.get(pr.number);
    if (depth > MAX_STACK_DEPTH || visited.has(pr.number)) return null;
    visited.add(pr.number);

    const res = await github.graphql(CLOSING_REFS_GQL, { owner, repo, number: pr.number });
    const refs = res?.repository?.pullRequest?.closingIssuesReferences?.nodes || [];
    for (const issue of refs) {
      if (issue.state === 'OPEN' && hasReadyLabel(issue.labels?.nodes)) {
        prApprovedCache.set(pr.number, issue.number);
        return issue.number;
      }
    }

    if (pr.base?.ref && pr.base.ref !== defaultBranch) {
      for (const issueNum of extractClosingIssueNumbers(pr.body)) {
        if (await isIssueOpenAndReady(issueNum)) {
          prApprovedCache.set(pr.number, issueNum);
          return issueNum;
        }
      }
      const head = `${pr.base.repo?.owner?.login || owner}:${pr.base.ref}`;
      let { data: parents } = await github.rest.pulls.list({ owner, repo, head, state: 'open', per_page: 5 });
      if (parents.length === 0) {
        ({ data: parents } = await github.rest.pulls.list({
          owner, repo, head, state: 'all', sort: 'updated', direction: 'desc', per_page: 5,
        }));
      }
      for (const parent of parents) {
        if (parent.number === pr.number || visited.has(parent.number)) continue;
        const inherited = await findApprovedIssue(parent, defaultBranch, depth + 1, visited);
        if (inherited !== null) {
          prApprovedCache.set(pr.number, inherited);
          return inherited;
        }
      }
    }

    if (depth === 0) prApprovedCache.set(pr.number, null);
    return null;
  }

  const isExempt = (pr, allowlist) =>
    pr.draft === true ||
    EXEMPT_ASSOCIATIONS.has(pr.author_association) ||
    allowlist.has((pr.user?.login || '').toLowerCase()) ||
    hasLabel(pr.labels, OVERRIDE_LABEL);

  async function ensureGateComment(pr) {
    const comments = await github.paginate(github.rest.issues.listComments, {
      owner, repo, issue_number: pr.number, per_page: 100,
    });
    if (comments.some((c) => (c.body || '').includes(COMMENT_MARKER))) return;
    const body = [
      COMMENT_MARKER,
      `Thanks for opening this pull request, @${pr.user.login}.`,
      '',
      'This repository requires PRs to link an open issue where a maintainer has agreed on the scope and added the `ready` (or `good first issue`) label:',
      '',
      '1. Open an issue describing the bug or change first, or pick an existing `ready` / `good first issue` issue.',
      '2. Once a maintainer agrees on scope and adds `ready`, link it in this PR description with `Closes #NNN` (stacked PRs inherit the linked issue from their parent PR).',
      '',
      'PRs without a linked approved issue, a maintainer review, or a `gate/override` label are automatically closed after 7 days.',
    ].join('\n');
    await github.rest.issues.createComment({ owner, repo, issue_number: pr.number, body });
  }

  async function evaluatePr(pr, defaultBranch, allowlist, { allowClose }) {
    if (
      context.eventName === 'pull_request_target' &&
      pr.author_association === 'FIRST_TIME_CONTRIBUTOR' &&
      !hasLabel(pr.labels, FIRST_TIME_LABEL)
    ) {
      await github.rest.issues.addLabels({ owner, repo, issue_number: pr.number, labels: [FIRST_TIME_LABEL] });
    }

    const exempt = isExempt(pr, allowlist);
    const approvedIssue = exempt ? null : await findApprovedIssue(pr, defaultBranch);
    if (exempt || approvedIssue !== null) {
      if (hasLabel(pr.labels, NEEDS_ISSUE_LABEL)) {
        try {
          await github.rest.issues.removeLabel({ owner, repo, issue_number: pr.number, name: NEEDS_ISSUE_LABEL });
        } catch (err) {
          if (err.status !== 404) throw err;
        }
      }
      core.info(`PR #${pr.number} passed gate (exempt=${exempt}, issue=${approvedIssue}).`);
      return;
    }

    if (!hasLabel(pr.labels, NEEDS_ISSUE_LABEL)) {
      await github.rest.issues.addLabels({ owner, repo, issue_number: pr.number, labels: [NEEDS_ISSUE_LABEL] });
    }
    await ensureGateComment(pr);
    if (!allowClose) return;

    const reviews = await github.paginate(github.rest.pulls.listReviews, {
      owner, repo, pull_number: pr.number, per_page: 100,
    });
    if (reviews.some((r) => EXEMPT_ASSOCIATIONS.has(r.author_association) && r.state !== 'PENDING')) {
      core.info(`PR #${pr.number} has a maintainer review; skipping close.`);
      return;
    }

    const events = await github.paginate(github.rest.issues.listEvents, {
      owner, repo, issue_number: pr.number, per_page: 100,
    });
    let labeledAt = null;
    for (const ev of events) {
      if (ev.event === 'labeled' && (ev.label?.name || '').toLowerCase() === NEEDS_ISSUE_LABEL) {
        const ts = Date.parse(ev.created_at);
        if (!Number.isNaN(ts) && (labeledAt === null || ts > labeledAt)) labeledAt = ts;
      }
    }
    if (labeledAt === null) {
      core.info(`PR #${pr.number} has no labeled event for ${NEEDS_ISSUE_LABEL}; skipping close.`);
      return;
    }

    const ageMs = Date.now() - labeledAt;
    const days = (ageMs / DAY_MS).toFixed(1);
    if (ageMs < GRACE_MS) {
      core.info(`PR #${pr.number} is within 7-day grace window (${days}d); skipping close.`);
      return;
    }
    if (normalizedMode !== 'enforce') {
      core.info(`[observe] would close PR #${pr.number} (labeled ${days}d ago).`);
      return;
    }

    await github.rest.issues.createComment({
      owner,
      repo,
      issue_number: pr.number,
      body: `Closing this PR after ${Math.floor(ageMs / DAY_MS)} days without a linked open \`ready\` (or \`good first issue\`) issue, maintainer review, or \`${OVERRIDE_LABEL}\`. You can reopen it once an approved issue is linked.`,
    });
    await github.rest.pulls.update({ owner, repo, pull_number: pr.number, state: 'closed' });
    core.info(`Closed PR #${pr.number} after ${days}d without an approved issue.`);
  }

  async function listNeedsIssuePrs() {
    const items = await github.paginate(github.rest.issues.listForRepo, {
      owner, repo, state: 'open', labels: NEEDS_ISSUE_LABEL, per_page: 100,
    });
    const prs = [];
    for (const item of items) {
      if (!item.pull_request) continue;
      const { data: pr } = await github.rest.pulls.get({ owner, repo, pull_number: item.number });
      prs.push(pr);
    }
    return prs;
  }

  if (context.eventName === 'pull_request_target') {
    const pr = context.payload.pull_request;
    if (!pr || pr.state !== 'open') return;
    const action = context.payload.action;
    if (action === 'labeled' || action === 'unlabeled') {
      const labelName = (context.payload.label?.name || '').toLowerCase();
      if (!RELEVANT_LABELS.has(labelName)) {
        core.info(`Ignoring ${action} for unrelated label "${labelName}".`);
        return;
      }
    }
    const defaultBranch = await getDefaultBranch();
    const allowlist = loadAllowlist(allowlistPath, core);
    await evaluatePr(pr, defaultBranch, allowlist, { allowClose: false });
  } else if (context.eventName === 'issues' || context.eventName === 'schedule' || context.eventName === 'workflow_dispatch') {
    const defaultBranch = await getDefaultBranch();
    const allowlist = loadAllowlist(allowlistPath, core);
    const allowClose = context.eventName !== 'issues';
    for (const pr of await listNeedsIssuePrs()) {
      await evaluatePr(pr, defaultBranch, allowlist, { allowClose });
    }
  } else {
    core.info(`Unhandled event ${context.eventName}; nothing to do.`);
  }
}
