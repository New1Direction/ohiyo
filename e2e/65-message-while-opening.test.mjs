import { currentToken, launchBrowser, register, log, uniq, openDm } from "./harness.mjs";

// A message that arrives while its chat is opening stays on screen. The chat's history is
// asked for first and lands last, without that message in it, and used to replace the list
// the message had just been added to: it vanished until the chat was opened again. Here the
// history's answer is held back until the message is in, so it happens every time.
const API = process.env.E2E_API || "http://localhost:3000/api/v1";
const u = uniq();
const browser = await launchBrowser();
let failed = false;

const api = async (token, path, body) => {
  const res = await fetch(`${API}${path}`, {
    method: "POST",
    headers: { "Content-Type": "application/json", Authorization: `Bearer ${token}` },
    body: JSON.stringify(body),
  });
  if (!res.ok) throw new Error(`POST ${path}: ${res.status} ${await res.text()}`);
  return res.json();
};
async function setup(username, display) {
  const page = await (await browser.newContext({ viewport: { width: 1280, height: 860 } })).newPage();
  page.on("pageerror", (e) => console.error(`  ${display} ERR:`, e.message));
  // Which messages have come in live, so the test knows when to let the history through.
  page.live = new Set();
  page.on("websocket", (ws) =>
    ws.on("framereceived", ({ payload }) => {
      const event = JSON.parse(String(payload));
      if (event.t === "MessageCreate") page.live.add(event.d.id);
    }),
  );
  await register(page, username, display);
  await page.waitForSelector("#kc-space-name", { timeout: 12000 });
  await page.fill("#kc-space-name", `${display} HQ`);
  await page.click('button:has-text("Let\'s go")');
  await page.waitForSelector('textarea[placeholder*="Say something to #general"]', { timeout: 12000 });
  return page;
}

/** Open a chat with `open`, and `send` a message (returning its id) after the server has read
 *  the chat's history but before the page gets it. */
async function sendWhileOpening(page, channelId, open, send) {
  const isHistory = (url) => url.pathname.endsWith(`/channels/${channelId}/messages`);
  let sent;
  await page.route(isHistory, async (route) => {
    if (route.request().method() !== "GET" || sent) return route.fallback();
    const history = await route.fetch();
    sent = send();
    const id = await sent;
    for (let i = 0; i < 100 && !page.live.has(id); i++) await new Promise((r) => setTimeout(r, 50));
    if (!page.live.has(id)) throw new Error("the message never came in live");
    await new Promise((r) => setTimeout(r, 300)); // and is on the list
    await route.fulfill({ response: history });
  });
  const answered = page.waitForResponse((r) => isHistory(new URL(r.url())) && r.request().method() === "GET");
  await open();
  await answered;
  await page.waitForTimeout(500); // the history has replaced or joined the list
  await page.unroute(isHistory);
}
async function sees(page, text, where) {
  if (!(await page.locator(".msg-content", { hasText: text }).count())) throw new Error(`${where}: "${text}" vanished when the history landed`);
  log(`${where}: the message is still there ✓`);
}

try {
  const [a, b] = await Promise.all([setup(`wo_a_${u}`, "Ann"), setup(`wo_b_${u}`, "Ben")]);
  const [tokenA, tokenB] = [await currentToken(a), await currentToken(b)];
  const general = 'textarea[placeholder*="Say something to #general"]';

  // ── A space's channel ──
  const space = await api(tokenA, "/servers", { name: `Race ${u}` });
  const random = await api(tokenA, `/servers/${space.id}/channels`, { name: "random", channel_type: "text" });
  const { code } = await api(tokenA, `/servers/${space.id}/invites`, {});
  await api(tokenB, `/invites/${code}`, {});
  const say = (channelId, content) => api(tokenA, `/channels/${channelId}/messages`, { content });
  const first = await say(random.id, `already here ${u}`);
  await b.reload({ waitUntil: "domcontentloaded" });
  await b.locator(`button[aria-label="Race ${u}"]`).first().click();
  const channel = (name) => b.locator(".channel-sidebar .kc-channel-row", { hasText: name }).first();
  await channel("general").click();
  await b.waitForSelector(general, { timeout: 10000 });
  await sendWhileOpening(b, random.id, () => channel("random").click(), async () => (await say(random.id, `just in ${u}`)).id);
  await sees(b, `already here ${u}`, "channel, older message");
  await sees(b, `just in ${u}`, "channel");

  // ── A thread ──
  const thread = await api(tokenA, `/channels/${random.id}/threads`, { message_id: first.id, name: `Thread ${u}` });
  await say(thread.id, `first reply ${u}`);
  const openThread = b.locator("button", { hasText: `Thread ${u}` }).first();
  await openThread.waitFor({ timeout: 8000 });
  await sendWhileOpening(b, thread.id, () => openThread.click(), async () => (await say(thread.id, `new reply ${u}`)).id);
  await sees(b, `new reply ${u}`, "thread");

  // ── An encrypted DM: Ann's first message ever to Ben ──
  await a.click('button[aria-label="Direct Messages"]');
  await a.click('button[aria-label="Find people"]');
  await a.fill('input[aria-label="Search people"]', `wo_b_${u}`);
  await a.click(`button[aria-label="Message @wo_b_${u}"]`, { timeout: 6000 });
  const composer = a.locator('textarea[placeholder="Say something…"]');
  await composer.waitFor({ timeout: 8000 });
  await a.click('button[aria-label="Turn on end-to-end encryption"]');
  await a.waitForSelector("text=/Switched to end-to-end encrypted/", { timeout: 6000 });
  const dms = await (await fetch(`${API}/users/@me/dms`, { headers: { Authorization: `Bearer ${tokenB}` } })).json();
  await b.click('button[aria-label="Direct Messages"]');
  await sendWhileOpening(b, dms[0].id, () => openDm(b, "Ann"), async () => {
    const posted = a.waitForResponse((r) => r.url().endsWith(`/channels/${dms[0].id}/messages`) && r.request().method() === "POST");
    await composer.fill(`meet at five ${u}`);
    await composer.press("Enter");
    return (await (await posted).json()).id;
  });
  await sees(b, `meet at five ${u}`, "encrypted DM");

  console.log("\n✅ MESSAGE WHILE OPENING PASSED (channel · thread · encrypted DM)");
} catch (err) {
  failed = true;
  console.error("\n❌ FAILED:", err.message);
} finally {
  await browser.close();
}
process.exitCode = failed ? 1 : 0;
