import { fileURLToPath } from "node:url";
import { currentToken, launchBrowser, register, log, uniq, openDm } from "./harness.mjs";

// Editing an encrypted message: both people see the new text, live and after a reload, and a
// photo is still there when its caption changes. In a group, an edit is newer than the
// messages listed below it, so opening it must not cost anyone the ones in between.
const API = process.env.E2E_API || "http://localhost:3000/api/v1";
const PHOTO = fileURLToPath(new URL("../client/public/icon-192.png", import.meta.url));
const u = uniq();
const browser = await launchBrowser();
let failed = false;

const composer = (page) => page.locator('textarea[placeholder*="Say something"]');
async function setup(username, display) {
  const page = await (await browser.newContext({ viewport: { width: 1200, height: 860 } })).newPage();
  page.on("pageerror", (e) => console.error(`  ${display} ERR:`, e.message));
  await register(page, username, display);
  await page.waitForSelector("#kc-space-name", { timeout: 12000 });
  await page.fill("#kc-space-name", `${display} HQ`);
  await page.click('button:has-text("Let\'s go")');
  await page.waitForSelector('textarea[placeholder*="Say something to #general"]', { timeout: 12000 });
  return page;
}
async function openDms(page) {
  await page.click('button[aria-label="Direct Messages"]');
}
async function openGroup(page) {
  await openDms(page);
  await page.click('button:has-text("Squad")', { timeout: 8000 });
  await composer(page).waitFor({ timeout: 8000 });
}
async function encrypt(page) {
  await page.click('button[aria-label="Turn on end-to-end encryption"]');
  await page.waitForSelector("text=/Switched to end-to-end encrypted/", { timeout: 12000 });
}
async function say(page, text) {
  await composer(page).fill(text);
  await composer(page).press("Enter");
}
async function edit(page, from, to) {
  const message = page.locator("[data-message-id]", { hasText: from }).last();
  await message.hover();
  await message.locator('button[aria-label="Edit message"]').click({ timeout: 5000 });
  await page.locator('textarea[aria-label="Edit message"]').fill(to);
  await page.locator('textarea[aria-label="Edit message"]').press("Enter");
}
/** The messages on screen, waiting until they include all of `want` and nothing of `gone`. */
async function shows(page, who, want, gone = []) {
  const ok = await page
    .waitForFunction(
      ([want, gone]) => {
        const said = [...document.querySelectorAll(".msg-content")].map((m) => m.innerText).join("\n");
        return want.every((t) => said.includes(t)) && !gone.some((t) => said.includes(t));
      },
      [want, gone],
      { timeout: 10000 },
    )
    .then(() => true, () => false);
  if (ok) return;
  const said = await page.locator(".msg-content").allInnerTexts();
  throw new Error(`${who} should see ${JSON.stringify(want)} and not ${JSON.stringify(gone)}, but sees ${JSON.stringify(said)}`);
}
const photos = (page) => page.locator('img[src^="blob:"]');

try {
  const [a, b] = await Promise.all([setup(`ed_a_${u}`, "Ann"), setup(`ed_b_${u}`, "Ben")]);
  const bId = await b.evaluate(() => window.__kikkacordUser?.id);

  // ── A DM: the edit shows for both, and stays after a reload ──
  await openDms(a);
  await a.click('button[aria-label="Find people"]');
  await a.fill('input[aria-label="Search people"]', `ed_b_${u}`);
  await a.click(`button[aria-label="Message @ed_b_${u}"]`, { timeout: 6000 });
  await composer(a).waitFor({ timeout: 8000 });
  await encrypt(a);
  await say(a, "meet at five");
  await openDms(b);
  await openDm(b, "Ann");
  await shows(b, "Ben", ["meet at five"]);
  await edit(a, "meet at five", "meet at six");
  await shows(b, "Ben", ["meet at six", "(edited)"], ["five"]);
  await shows(a, "Ann", ["meet at six", "(edited)"], ["five"]);
  await edit(a, "meet at six", "meet at seven");
  await shows(b, "Ben", ["meet at seven"], ["six"]);
  await shows(a, "Ann", ["meet at seven"], ["six"]);
  for (const [page, who, other] of [[a, "Ann", "Ben"], [b, "Ben", "Ann"]]) {
    await page.reload({ waitUntil: "domcontentloaded" });
    await openDms(page);
    await openDm(page, other);
    await shows(page, who, ["meet at seven"], ["five", "six"]);
  }
  log("an edited DM shows its new text to both, and still does after a reload ✓");

  // ── A photo's caption changes: the photo stays ──
  await a.setInputFiles('input[aria-label="Attach files"]', PHOTO);
  await a.waitForSelector(".kc-composer-files", { timeout: 10000 });
  await say(a, "my cat");
  await shows(b, "Ben", ["my cat"]);
  await photos(b).first().waitFor({ timeout: 10000 });
  await edit(a, "my cat", "my cat, asleep");
  await shows(b, "Ben", ["my cat, asleep"]);
  await shows(a, "Ann", ["my cat, asleep"]);
  await photos(a).first().waitFor({ timeout: 10000 });
  await photos(b).first().waitFor({ timeout: 10000 });
  await b.reload({ waitUntil: "domcontentloaded" });
  await openDms(b);
  await openDm(b, "Ann");
  await shows(b, "Ben", ["my cat, asleep"]);
  await photos(b).first().waitFor({ timeout: 10000 });
  log("a photo is still there after its caption is edited ✓");

  // ── A group: Ben is elsewhere while Ann writes, edits an earlier message, and writes again ──
  const token = await currentToken(a);
  const made = await fetch(`${API}/users/@me/group-dms`, {
    method: "POST",
    headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
    body: JSON.stringify({ recipient_ids: [bId], name: "Squad" }),
  });
  if (!made.ok) throw new Error(`group create failed (${made.status})`);
  for (const page of [a, b]) {
    await openGroup(page);
    await encrypt(page);
  }
  await a.waitForTimeout(3000); // the sender keys reach each other
  await say(a, "bring snacks");
  await shows(b, "Ben", ["bring snacks"]);
  await openDm(b, "Ann");
  await say(a, "and drinks");
  await shows(a, "Ann", ["and drinks"]);
  await edit(a, "bring snacks", "bring crisps");
  await shows(a, "Ann", ["bring crisps"], ["snacks"]);
  await say(a, "see you there");
  await shows(a, "Ann", ["see you there"]);
  await openGroup(b);
  await shows(b, "Ben", ["bring crisps", "and drinks", "see you there"], ["snacks"]);
  log("in a group, Ben sees the edit and everything written around it ✓");

  console.log("\n✅ ENCRYPTED EDITS PASSED (DM · reload · photo caption · group)");
} catch (err) {
  failed = true;
  console.error("\n❌ FAILED:", err.message);
} finally {
  await browser.close();
}
process.exitCode = failed ? 1 : 0;
