// An encrypted message can be opened once: its text is then kept on this device. An edit
// puts a new ciphertext under the same message id, and the kept text used to win over it, so
// nobody ever saw an edit. The text now goes with the ciphertext it came from.
//   node --experimental-strip-types --test test/readEncrypted.test.ts

import { beforeEach, test } from "node:test";
import assert from "node:assert/strict";
import { join } from "node:path";
import { after, before } from "node:test";

import { bundleEntry, fixtures, type Bundle } from "./fixtures/bundle.ts";

type Mod = typeof import("../src/lib/e2eCache.ts") & typeof import("../src/lib/encryptedPayload.ts");

const HOME = "https://home.example";
const stored = new Map<string, string>();
let bundle: Bundle<Mod>;

before(async () => {
  (globalThis as Record<string, unknown>).localStorage = {
    getItem: (k: string) => stored.get(k) ?? null,
    setItem: (k: string, v: string) => void stored.set(k, v),
    removeItem: (k: string) => void stored.delete(k),
    get length() {
      return stored.size;
    },
    key: (i: number) => [...stored.keys()][i] ?? null,
  };
  bundle = await bundleEntry<Mod>(join(fixtures, "vaultCache.ts"), [
    { find: /^\.\/signal$/, replacement: join(fixtures, "signalStub.ts") },
  ]);
});
after(async () => {
  await bundle?.cleanup();
});
beforeEach(() => stored.clear());

const wire = (name: string) => `sig2.${Buffer.from(name.padEnd(60, name)).toString("base64")}`;
const original = { id: "m1", content: wire("first"), edited_at: null };
const edited = { id: "m1", content: wire("second"), edited_at: 5 };

/** Read `m` on a device whose keys open these ciphertexts, each of them once. */
function device(texts: Record<string, string>) {
  const left = new Map(Object.entries(texts));
  let opened = 0;
  const read = (m: { id: string; content: string; edited_at: number | null }) =>
    bundle.mod.readEncrypted(
      m,
      null,
      async () => {
        const text = left.get(m.content) ?? null;
        left.delete(m.content);
        if (text !== null) opened++;
        return text;
      },
      (text, before) => bundle.mod.withAttachmentsOf(text, before, HOME),
    );
  return { read, opened: () => opened };
}

test("an edit replaces the text that was kept, and both are only opened once", async () => {
  const d = device({ [original.content]: "words one", [edited.content]: "words two" });
  assert.equal(await d.read(original), "words one");
  assert.equal(await d.read(original), "words one");
  assert.equal(await d.read(edited), "words two");
  assert.equal(await d.read(edited), "words two", "still there after a reload");
  assert.equal(d.opened(), 2);
  assert.deepEqual(JSON.parse(stored.get("kc:e2e-pt-index")!), ["m1"], "one entry, not one per edit");
});

test("an edit this device can't open is not shown as the old text", async () => {
  const d = device({ [original.content]: "meet at five" });
  assert.equal(await d.read(original), "meet at five");
  assert.equal(await d.read(edited), null);
});

test("text kept by an older version still shows, and gives way to an edit it missed", async () => {
  stored.set("kc:e2e-pt:m1", JSON.stringify({ pt: "words one", expires_at: null }));
  const d = device({ [edited.content]: "words two" });
  assert.equal(await d.read(original), "words one");
  assert.equal(await d.read(edited), "words two");
});

test("text an older version kept for a message that was already edited still shows", async () => {
  // It opened the edit itself, so the key is gone; nothing says which text it kept.
  stored.set("kc:e2e-pt:m1", JSON.stringify({ pt: "words two", expires_at: null }));
  assert.equal(await device({}).read(edited), "words two");
});

test("two loads racing to open the same message both get its text", async () => {
  const d = device({ [original.content]: "words one" });
  assert.deepEqual(await Promise.all([d.read(original), d.read(original)]), ["words one", "words one"]);
});

test("a photo stays when only its caption was sent again", async () => {
  // Apps from before this fix sent an edit's text without the photo's key.
  const photo = {
    id: "f1", filename: "cat.png", content_type: "image/png", size_bytes: 9, url: "/files/f1",
    encrypted: { alg: "AES-256-GCM" as const, key: "k", iv: "i", cipher_size_bytes: 25 },
  };
  const { packEncryptedMessagePlaintext, unpackEncryptedMessagePlaintext } = bundle.mod;
  const d = device({ [original.content]: packEncryptedMessagePlaintext("my cat", [photo]), [edited.content]: "my cat, asleep" });
  await d.read(original);
  for (let i = 0; i < 2; i++) {
    const shown = unpackEncryptedMessagePlaintext((await d.read(edited))!, HOME);
    assert.equal(shown.text, "my cat, asleep");
    assert.deepEqual(shown.attachments, [photo]);
  }
});
