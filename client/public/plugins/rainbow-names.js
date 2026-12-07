/**
 * Rainbow Names Plugin for Ohiyo
 *
 * Install via Settings -> Plugins using this file's URL (/plugins/rainbow-names.js).
 * Runs in Ohiyo's isolated Worker plugin sandbox and injects animated CSS for author names.
 */
self.kikkacord.definePlugin({
  id: "rainbow-names",
  name: "Rainbow Names",
  description: "Cycles chat author names through vivid rainbow colors.",
  version: "1.0.0",
  author: "Community",

  css: `
    @keyframes kk-rainbow {
      0%   { color: #ff6b6b; }
      16%  { color: #ffd93d; }
      33%  { color: #6bcb77; }
      50%  { color: #4d96ff; }
      66%  { color: #c77dff; }
      83%  { color: #ff6b9d; }
      100% { color: #ff6b6b; }
    }
    .msg-meta button,
    .msg-meta span[style] {
      animation: kk-rainbow 4s linear infinite !important;
      -webkit-animation: kk-rainbow 4s linear infinite !important;
    }
  `,
});
