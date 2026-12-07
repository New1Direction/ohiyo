/**
 * Worker Heartbeat Plugin for Ohiyo
 *
 * Install via Settings -> Plugins using this file's URL (/plugins/fps-counter.js).
 * Measures plugin worker responsiveness using sandboxed timer ticks without DOM access.
 */
(function () {
  var timer = null;
  function nowMs() {
    return typeof performance !== "undefined" ? performance.now() : Date.now();
  }

  self.kikkacord.definePlugin({
    id: "fps-counter",
    name: "Worker Pulse",
    description: "Measures plugin sandbox event-loop responsiveness using timer ticks.",
    version: "1.0.0",
    author: "Community",

    onLoad: function () {
      if (typeof setTimeout !== "function") return;
      var start = nowMs();
      timer = setTimeout(function () {
        var elapsed = Math.max(0, Math.round(nowMs() - start - 100));
        self.kikkacord.toast("Plugin worker healthy (tick jitter: " + elapsed + "ms)", "info");
      }, 100);
    },

    onUnload: function () {
      if (timer !== null && typeof clearTimeout === "function") {
        clearTimeout(timer);
        timer = null;
      }
    },
  });
})();
