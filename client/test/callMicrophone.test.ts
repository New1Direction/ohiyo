import test from "node:test";
import assert from "node:assert/strict";
import { VOICE_AUDIO } from "../src/webrtc/video.ts";

test("a call opens the microphone with echo cancellation and noise suppression on", () => {
  assert.equal(VOICE_AUDIO.echoCancellation, true);
  assert.equal(VOICE_AUDIO.noiseSuppression, true);
  assert.equal(VOICE_AUDIO.autoGainControl, true);
});
