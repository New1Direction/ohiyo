// Opus SDP tuning — speech-first with DTX by default to cut relayed TURN egress,
// with opt-in music-grade stereo when needed.
// Line-anchored regex (m flag) so it only ever touches THIS payload type's fmtp.

export const OPUS_TARGET_BITRATE = 64_000; // speech-optimized default (DTX enabled)
export const OPUS_MUSIC_BITRATE = 256_000; // opt-in music-grade stereo

/** Parse a `key=value;key=value` fmtp param string into an ordered map. */
function parseFmtpParams(raw: string): Map<string, string> {
  const params = new Map<string, string>();
  for (const part of raw.split(";")) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const eq = trimmed.indexOf("=");
    if (eq === -1) params.set(trimmed, "");
    else params.set(trimmed.slice(0, eq), trimmed.slice(eq + 1));
  }
  return params;
}

/** Rewrite the Opus fmtp line for speech (64 kbps DTX) or opt-in music stereo. */
export function tuneOpusSdp(sdp: string, bitrate = OPUS_TARGET_BITRATE, musicMode = false): string {
  const ptMatch = sdp.match(/^a=rtpmap:(\d+) opus\/48000\/2/im);
  if (!ptMatch) return sdp;
  const pt = ptMatch[1];

  // Our desired params, in order. Merged on top of whatever the browser already emitted
  // (minptime, useinbandfec, etc.) so we never drop the browser's defaults.
  const desired: [string, string][] = [
    ["stereo", musicMode ? "1" : "0"],
    ["sprop-stereo", musicMode ? "1" : "0"],
    ["useinbandfec", "1"],
    ["usedtx", musicMode ? "0" : "1"],
    ["maxaveragebitrate", String(musicMode ? Math.max(bitrate, OPUS_MUSIC_BITRATE) : bitrate)],
    ["maxplaybackrate", "48000"],
    ["cbr", "0"],
  ];

  // Capture the existing fmtp line AND its line terminator so we can reuse it verbatim
  // (avoids forcing \r\n onto an \n-only SDP).
  const fmtpRe = new RegExp(`^a=fmtp:${pt} (.*?)(\\r?\\n)`, "m");
  const existing = sdp.match(fmtpRe);
  if (existing) {
    const merged = parseFmtpParams(existing[1]);
    for (const [k, v] of desired) merged.set(k, v); // override/add ours, keep the rest
    const paramStr = [...merged].map(([k, v]) => (v === "" ? k : `${k}=${v}`)).join(";");
    return sdp.replace(fmtpRe, `a=fmtp:${pt} ${paramStr}${existing[2]}`);
  }

  // No fmtp yet — insert right after the rtpmap line, reusing that line's terminator.
  const opusParams = desired.map(([k, v]) => `${k}=${v}`).join(";");
  return sdp.replace(
    new RegExp(`^(a=rtpmap:${pt} opus/48000/2)(\\r?\\n)`, "m"),
    `$1$2a=fmtp:${pt} ${opusParams}$2`,
  );
}

/** Belt-and-suspenders: raise the audio sender's maxBitrate (SDP fmtp is the real lever). */
export async function raiseAudioBitrate(pc: RTCPeerConnection, bps = OPUS_TARGET_BITRATE) {
  const sender = pc.getSenders().find((s) => s.track?.kind === "audio");
  if (!sender) return;
  const p = sender.getParameters();
  if (!p.encodings?.length) p.encodings = [{}];
  p.encodings[0].maxBitrate = bps;
  await sender.setParameters(p).catch(() => {});
}
