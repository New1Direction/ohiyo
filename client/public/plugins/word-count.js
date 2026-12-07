/**
 * Word Count Plugin for Ohiyo
 *
 * Install via Settings -> Plugins using this file's URL (/plugins/word-count.js).
 * Tracks received message word counts inside the sandboxed plugin store and surfaces
 * a gentle toast for long messages or session milestones.
 */
self.kikkacord.definePlugin({
  id: "word-count",
  name: "Word Count",
  description: "Tracks word counts across incoming messages inside the plugin sandbox.",
  version: "1.0.0",
  author: "Community",

  async onMessage(msg) {
    if (!msg || typeof msg.content !== "string") return;
    const words = msg.content.trim().split(/\s+/).filter(Boolean).length;
    if (words === 0) return;

    const prevTotal = Number((await self.kikkacord.store.get("totalWords")) || 0);
    const nextTotal = prevTotal + words;
    await self.kikkacord.store.set("totalWords", nextTotal);

    if (words >= 30) {
      self.kikkacord.toast(`Long message: ${words} words (${nextTotal} total tracked)`, "info");
    }
  },
});
