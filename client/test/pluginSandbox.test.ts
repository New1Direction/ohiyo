// C-H7: the plugin worker removes every network and messaging API before the plugin's
// code runs. SandboxHost's real worker script runs here in a node vm context shaped like
// a worker's global scope: the APIs live on its prototype, as they do on
// WorkerGlobalScope.prototype, and navigator.sendBeacon on the navigator's prototype.
//   node --experimental-strip-types --test test/pluginSandbox.test.ts

import { after, before, mock, test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";

import { SandboxHost, sanitizePluginCss } from "../src/plugins/sandbox.ts";

const REMOVED = [
  "fetch",
  "XMLHttpRequest",
  "WebSocket",
  "WebSocketStream",
  "WebTransport",
  "EventSource",
  "RTCPeerConnection",
  "RTCDataChannel",
  "BroadcastChannel",
  "SharedWorker",
  "Worker",
  "importScripts",
  "Request",
  "Response",
  "caches",
  "indexedDB",
  "FontFace",
  "fonts",
  "Notification",
];

// Like WorkerNavigator.prototype: locks and storage are getters (sendBeacon is window-only,
// removed too in case a runtime adds it).
const NAVIGATOR_REMOVED = ["sendBeacon", "locks", "storage"];

let script: Blob | null = null;

// Runs the worker script in a vm context instead of a real worker thread.
class VmWorker {
  static last: VmWorker | null = null;
  onmessage: ((e: { data: unknown }) => void) | null = null;
  onerror: ((e: { message: string }) => void) | null = null;
  context: vm.Context;
  ran: Promise<void>;
  constructor() {
    VmWorker.last = this;
    const scope = Object.fromEntries(REMOVED.filter((name) => name !== "fonts").map((name) => [name, function original() {}]));
    // Like WorkerGlobalScope.prototype.fonts: a getter for the worker's FontFaceSet.
    Object.defineProperty(scope, "fonts", { get: () => ({ add() {}, load() {} }), configurable: true, enumerable: true });
    const g = Object.create(scope) as Record<string, unknown>;
    const navigatorProto = { sendBeacon: () => true };
    for (const name of ["locks", "storage"]) {
      Object.defineProperty(navigatorProto, name, { get: () => ({ request() {} }), configurable: true, enumerable: true });
    }
    g.navigator = Object.create(navigatorProto);
    g.postMessage = (data: unknown) => this.onmessage?.({ data });
    g.self = g;
    this.context = vm.createContext(g);
    const source = script;
    if (!source) throw new Error("no worker script");
    this.ran = source.text().then((code) => void vm.runInContext(code, this.context));
  }
  postMessage(data: unknown) {
    (this.context.onmessage as ((e: { data: unknown }) => void) | undefined)?.({ data });
  }
  terminate() {}
}

const realCreate = URL.createObjectURL;
const realRevoke = URL.revokeObjectURL;

before(() => {
  URL.createObjectURL = (blob: Blob) => {
    script = blob;
    return "blob:plugin";
  };
  URL.revokeObjectURL = () => {};
  (globalThis as Record<string, unknown>).Worker = VmWorker;
  mock.timers.enable({ apis: ["setTimeout"] }); // the host's 5s registration timeout
});

after(() => {
  URL.createObjectURL = realCreate;
  URL.revokeObjectURL = realRevoke;
  mock.timers.reset();
});

test("a sandboxed plugin can reach no network or messaging API", async () => {
  const host = new SandboxHost('kikkacord.definePlugin({ id: "probe", name: "Probe" });', {
    onToast() {},
    onError() {},
  });
  await VmWorker.last!.ran;
  assert.equal((await host.ready()).id, "probe");
  const ctx = VmWorker.last!.context;
  for (const name of REMOVED) {
    assert.equal(vm.runInContext(`typeof ${name}`, ctx), "undefined", `${name} is still reachable`);
    assert.equal(
      vm.runInContext(`typeof Object.getPrototypeOf(self)[${JSON.stringify(name)}]`, ctx),
      "undefined",
      `${name} is still reachable through the prototype`,
    );
  }
  for (const name of NAVIGATOR_REMOVED) {
    assert.equal(vm.runInContext(`typeof navigator.${name}`, ctx), "undefined", `navigator.${name} is still reachable`);
    assert.equal(
      vm.runInContext(`typeof Object.getPrototypeOf(navigator).${name}`, ctx),
      "undefined",
      `navigator.${name} is still reachable through the prototype`,
    );
  }
});

test("bundled example plugins register valid manifests and survive recreate", async () => {
  const pluginsDir = path.resolve(import.meta.dirname, "../public/plugins");
  for (const file of ["fps-counter.js", "rainbow-names.js", "word-count.js"]) {
    const source = fs.readFileSync(path.join(pluginsDir, file), "utf8");
    const host = new SandboxHost(source, { onToast() {}, onError(msg) { throw new Error(`${file}: ${msg}`); } });
    await VmWorker.last!.ran;
    const manifest = await host.ready();
    assert.ok(manifest.id.length > 0, `${file} missing manifest.id`);
    if (file === "rainbow-names.js") {
      assert.ok(sanitizePluginCss(manifest.css).includes("@keyframes kk-rainbow"));
    }
    host.terminate();

    // Re-enabling after terminate creates a fresh worker from retained source.
    const reloaded = new SandboxHost(source, { onToast() {}, onError(msg) { throw new Error(`${file} reload: ${msg}`); } });
    await VmWorker.last!.ran;
    const reloadedManifest = await reloaded.ready();
    assert.equal(reloadedManifest.id, manifest.id);
    reloaded.start();
    reloaded.dispatch("message", { id: "m1", channel_id: "c1", content: "hello world", created_at: 1, author: { id: "u1", username: "a", display_name: "A" } });
    reloaded.terminate();
  }
});
