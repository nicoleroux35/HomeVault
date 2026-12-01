/**
 * Frontend coverage ratchet.
 *
 * `npm run test:coverage` enforces a 60 % floor, but Vitest only counts the
 * modules the tests actually import (630 statements today). That number says
 * nothing about the 30 000-line application.
 *
 * `npm run test:coverage:app` measures every source file instead, then this
 * script compares the result with `coverage-baseline.json`. The floors may
 * only rise: a change that lowers one of them must ship tests with it.
 */
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const summaryPath = resolve(here, '..', 'coverage', 'coverage-summary.json');
const baselinePath = resolve(here, '..', 'coverage-baseline.json');

const metrics = ['statements', 'branches', 'functions', 'lines'];

let summary;
try {
  summary = JSON.parse(readFileSync(summaryPath, 'utf8'));
} catch (error) {
  console.error(`coverage ratchet: cannot read ${summaryPath}: ${error.message}`);
  console.error('Run `npm run test:coverage:app` first.');
  process.exit(1);
}

const baseline = JSON.parse(readFileSync(baselinePath, 'utf8'));
const total = summary.total ?? {};
const failures = [];

for (const metric of metrics) {
  const actual = Number(total[metric]?.pct ?? 0);
  const floor = Number(baseline[metric] ?? 0);
  const status = actual + 1e-9 >= floor ? 'ok' : 'BELOW';
  console.log(`${metric.padEnd(10)} ${actual.toFixed(2).padStart(6)} %  floor ${floor.toFixed(2)} %  ${status}`);
  if (actual + 1e-9 < floor) {
    failures.push(`${metric}: ${actual.toFixed(2)} % < ${floor.toFixed(2)} %`);
  }
}

if (failures.length > 0) {
  console.error('\nFrontend coverage ratchet failed:');
  for (const failure of failures) console.error(`  - ${failure}`);
  console.error(
    '\nAdd unit tests for the change, or raise the floor in coverage-baseline.json only if the\n' +
      'previous floor was genuinely too low (never lower a floor to make a red build green).',
  );
  process.exit(1);
}

console.log('\nFrontend coverage ratchet: ok (floors may only rise).');
