// Runs every *.test.mjs in this directory sequentially against a running stack.
// Prereqs: server on :3000 and Vite on :1420 (see README). Exits non-zero on any failure.
import { spawnSync } from "node:child_process";
import { readdirSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const here = dirname(fileURLToPath(import.meta.url));
const only = process.argv[2]; // optional substring filter, e.g. `node run.mjs invite`
const tests = readdirSync(here)
  .filter((f) => f.endsWith(".test.mjs"))
  .filter((f) => !only || f.includes(only))
  .sort();

if (tests.length === 0) {
  console.error("No matching test files.");
  process.exit(1);
}

const TIMEOUT_MS = Number(process.env.E2E_SUITE_TIMEOUT_MS || 180_000);
const failed = [];
const started = Date.now();
for (const t of tests) {
  console.log(`\n━━━━━━━━ ${t} ━━━━━━━━`);
  const r = spawnSync(process.execPath, [join(here, t)], {
    stdio: "inherit",
    timeout: TIMEOUT_MS,
  });
  if (r.error?.code === "ETIMEDOUT") {
    console.error(`❌ ${t} timed out after ${Math.round(TIMEOUT_MS / 1000)}s`);
  }
  if (r.status !== 0) failed.push(t);
}

const secs = Math.round((Date.now() - started) / 1000);
console.log(
  `\n${failed.length === 0 ? "✅ ALL E2E SUITES PASSED" : `❌ ${failed.length} suite(s) FAILED`} ` +
    `— ${tests.length} suite(s) in ${secs}s`
);
if (failed.length > 0) {
  console.error(`Failed suites: ${failed.join(", ")}`);
}
process.exit(failed.length === 0 ? 0 : 1);
