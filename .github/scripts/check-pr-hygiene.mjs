import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';

const VALID_TYPES = [
  'feat',
  'fix',
  'perf',
  'refactor',
  'docs',
  'build',
  'chore',
  'release',
];

const TYPE_LABELS = new Set([
  '1 · Ошибка',
  '1 · Функция',
  '1 · Оптимизация',
  '1 · Сборка',
  '1 · Обслуживание',
]);

const AI_TRAILER_PATTERN =
  /^Co-Authored-By:.*\b(claude|anthropic|openai|codex|chatgpt|copilot|cursor|gemini|antigravity|windsurf|aider|devin)\b/im;

function checkTitle(title, errors) {
  const trimmed = (title ?? '').trim();
  const match = new RegExp(`^(${VALID_TYPES.join('|')}):\\s+(.+)$`).exec(trimmed);
  if (!match) {
    errors.push(
      `Заголовок PR «${trimmed}» должен соответствовать формату \`тип: суть\` ` +
        `(допустимые типы: ${VALID_TYPES.join(', ')}).`,
    );
    return;
  }

  const [, type, summary] = match;
  if (trimmed.endsWith('.')) {
    errors.push('Заголовок PR не должен заканчиваться точкой.');
  }
  if (type !== 'release' && !/[А-Яа-яЁё]/.test(summary)) {
    errors.push('Описание в заголовке PR должно быть на русском языке.');
  }
}

function checkLabels(labels, errors) {
  const names = (labels ?? []).map((label) =>
    typeof label === 'string' ? label : label?.name,
  );
  if (!names.some((name) => TYPE_LABELS.has(name))) {
    errors.push(
      'У PR должен быть указан хотя бы один тег типа: ' +
        [...TYPE_LABELS].map((label) => `\`${label}\``).join(', ') +
        '.',
    );
  }
}

function checkCommits(commits, errors) {
  for (const commit of commits) {
    const sha = (commit.sha ?? '').slice(0, 7);
    const message = commit.commit?.message ?? '';
    if (AI_TRAILER_PATTERN.test(message)) {
      errors.push(
        `Коммит ${sha} содержит AI-трейлер \`Co-Authored-By\`. Удалите его согласно AGENTS.md.`,
      );
    }
  }
}

function checkChangelog(content, errors) {
  const lines = content.split(/\r?\n/);
  if (!lines.some((line) => line.trim() === '## Unreleased')) {
    errors.push('В `CHANGELOG.md` отсутствует секция `## Unreleased`.');
  }

  let inSection = false;
  let inItem = false;
  for (let index = 0; index < lines.length; index++) {
    const line = lines[index];
    if (line.startsWith('## ')) {
      inSection = true;
      inItem = false;
      continue;
    }
    if (!inSection || line.trim() === '') {
      inItem = false;
      continue;
    }
    if (line.startsWith('- ')) {
      inItem = true;
      continue;
    }
    if (inItem && /^ {2,}\S/.test(line)) {
      continue;
    }
    errors.push(
      `CHANGELOG.md:${index + 1}: пункты внутри секции должны начинаться с \`- \`.`,
    );
    break;
  }
}

function main() {
  const eventPath = process.env.GITHUB_EVENT_PATH;
  const repo = process.env.GITHUB_REPOSITORY;
  if (!eventPath || !existsSync(eventPath)) {
    throw new Error('GITHUB_EVENT_PATH is missing.');
  }

  const event = JSON.parse(readFileSync(eventPath, 'utf8'));
  const pr = event.pull_request;
  if (!pr) {
    console.log('Not a pull_request event; skipping.');
    return;
  }

  const errors = [];
  checkTitle(pr.title, errors);
  checkLabels(pr.labels, errors);

  if (repo && pr.number) {
    const ghOptions = { encoding: 'utf8', maxBuffer: 16 * 1024 * 1024 };
    const rawCommits = execFileSync(
      'gh',
      [
        'api',
        '--paginate',
        '--slurp',
        `/repos/${repo}/pulls/${pr.number}/commits`,
      ],
      ghOptions,
    );
    const commits = JSON.parse(rawCommits).flat();
    checkCommits(commits, errors);

    const rawFiles = execFileSync(
      'gh',
      [
        'api',
        '--paginate',
        `/repos/${repo}/pulls/${pr.number}/files`,
        '--jq',
        '.[].filename',
      ],
      ghOptions,
    );
    const changedFiles = rawFiles.split(/\r?\n/).filter(Boolean);
    const filesTruncated =
      typeof pr.changed_files === 'number' &&
      changedFiles.length < pr.changed_files;
    if (changedFiles.includes('CHANGELOG.md') || filesTruncated) {
      if (!existsSync('CHANGELOG.md')) {
        errors.push('Файл `CHANGELOG.md` нельзя удалять.');
      } else {
        checkChangelog(readFileSync('CHANGELOG.md', 'utf8'), errors);
      }
    }
  }

  if (errors.length > 0) {
    console.error('PR hygiene check failed:');
    for (const error of errors) {
      console.error(`- ${error}`);
    }
    process.exit(1);
  }

  console.log('PR hygiene check passed.');
}

main();
