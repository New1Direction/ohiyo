// The web app sends the same response headers wherever it is hosted: `public/_headers` is
// what Cloudflare Pages reads, `Caddyfile` is what the container image (Fly.io) serves
// with. A header changed in one and not the other would silently drop a protection on
// one host, so the two files must agree.
//   node --experimental-strip-types --test test/webHeaders.test.ts

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const root = join(import.meta.dirname, "..");

function pagesHeaders(stanza = "/*"): Map<string, string> {
  const out = new Map<string, string>();
  let current: string | null = null;
  for (const line of readFileSync(join(root, "public/_headers"), "utf8").split("\n")) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    if (!/^\s/.test(line)) {
      current = trimmed;
      continue;
    }
    if (current !== stanza) continue;
    const m = line.match(/^\s+([A-Za-z-]+):\s*(.+?)\s*$/);
    if (m) out.set(m[1], m[2]);
  }
  return out;
}

function caddyHeaders(): Map<string, string> {
  const text = readFileSync(join(root, "Caddyfile"), "utf8");
  const block = text.match(/\n\theader \{\n([\s\S]*?)\n\t\}/);
  assert.ok(block, "the Caddyfile has a site-wide header block");
  const out = new Map<string, string>();
  for (const line of block[1].split("\n")) {
    const m = line.match(/^\s+([A-Za-z-]+)\s+"(.*)"\s*$/);
    if (m) out.set(m[1], m[2]);
  }
  return out;
}

test("the container image sends every header Cloudflare Pages does, with the same value", () => {
  const pages = pagesHeaders("/*");
  const caddy = caddyHeaders();
  const caddyText = readFileSync(join(root, "Caddyfile"), "utf8");
  assert.ok(pages.size >= 6, "public/_headers lists the security headers");
  for (const [name, value] of pages) {
    if (name === "Cache-Control") {
      assert.match(caddyText, new RegExp(`Cache-Control\\s+"${value}"`));
    } else {
      assert.equal(caddy.get(name), value, `${name} differs between public/_headers and Caddyfile`);
    }
  }
  const assetCache = pagesHeaders("/assets/*").get("Cache-Control");
  assert.equal(assetCache, "public, max-age=31536000, immutable");
  assert.match(caddyText, /header @assets Cache-Control "public, max-age=31536000, immutable"/);
});

test("neither host restricts the microphone, camera or screen capture (calls need them)", () => {
  for (const headers of [pagesHeaders(), caddyHeaders()]) {
    const policy = headers.get("Permissions-Policy") ?? "";
    for (const feature of ["microphone", "camera", "display-capture"]) {
      assert.equal(policy.includes(feature), false, `${feature} must not be restricted`);
    }
  }
});

test("the install manifest provides real 192 and 512 icons and a separate maskable icon", () => {
  const manifest = JSON.parse(readFileSync(join(root, "public/manifest.webmanifest"), "utf8"));
  const icons = manifest.icons as { src: string; sizes: string; type: string; purpose: string }[];
  for (const size of [192, 512]) {
    assert.ok(icons.some(icon => icon.sizes === `${size}x${size}` && icon.purpose === "any"));
  }
  assert.ok(icons.some(icon => icon.sizes === "512x512" && icon.purpose === "maskable"));
  for (const icon of icons) {
    const bytes = readFileSync(join(root, "public", icon.src));
    assert.equal(icon.type, "image/png");
    assert.equal(bytes.subarray(0, 8).toString("hex"), "89504e470d0a1a0a");
    assert.equal(`${bytes.readUInt32BE(16)}x${bytes.readUInt32BE(20)}`, icon.sizes, icon.src);
  }
});
