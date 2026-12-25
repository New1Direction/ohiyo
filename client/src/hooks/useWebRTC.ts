import { useCallback, useEffect, useRef, useState } from "react";
import type { PublicUser } from "../api";
import type { VoicePeer } from "../gateway";
import { rtcConfig, applyVideoProfile, CAMERA_720P, VOICE_AUDIO } from "../webrtc/video";
import { tuneOpusSdp, raiseAudioBitrate } from "../webrtc/sdp";
import { applyVideoCodecPreference } from "../webrtc/codecs";
import {
  captureDisplay,
  getPreset,
  applySenderBitrate,
  DEFAULT_PRESET_ID,
  type ScreenSharePresetId,
} from "../webrtc/screenShare";
import { usePeerQuality, type PeerQuality } from "../webrtc/usePeerQuality";
import { toggleDeafenState, toggleMuteState } from "../lib/voiceControls";

// Fallback when /ice-servers can't be reached. STUN works on LAN/most networks.
const FALLBACK_ICE: RTCIceServer[] = [
  { urls: "stun:stun.l.google.com:19302" },
  { urls: "stun:stun1.l.google.com:19302" },
];

export type CallState = "idle" | "joining" | "connected";

export type VoiceParticipant = {
  user_id: string;
  user: PublicUser;
  muted: boolean;
  video: boolean;
  screen: boolean;
  // Optional so the LiveKit engine (which doesn't track it per-participant) can omit it;
  // the mesh engine always populates it from the gateway VoiceState `listenOnly` key.
  listenOnly?: boolean;
  /** Hears nobody (deafened). A deafened participant is always muted. */
  deafened?: boolean;
};

type PeerEntry = {
  pc: RTCPeerConnection;
  pending: RTCIceCandidateInit[];
  needsRenegotiation?: boolean;
};

export type WebRTCCallbacks = {
  currentUserId: string;
  getIceServers: () => Promise<RTCIceServer[]>;
  sendJoin: (channelId: string, muted: boolean, video: boolean, listenOnly: boolean) => void;
  sendLeave: (channelId: string) => void;
  sendMeta: (channelId: string, muted: boolean, video: boolean, screen: boolean, listenOnly: boolean, deafened: boolean) => void;
  sendSignal: (to: string, kind: string, payload: string) => void;
};

/** A black 1-frame video track, so every peer always has a video sender to
 *  replaceTrack() on — lets camera + screen-share work without renegotiation. */
function blankVideoTrack(): MediaStreamTrack {
  const canvas = Object.assign(document.createElement("canvas"), { width: 320, height: 240 });
  const ctx = canvas.getContext("2d");
  if (ctx) {
    ctx.fillStyle = "#000";
    ctx.fillRect(0, 0, canvas.width, canvas.height);
  }
  const stream = (canvas as HTMLCanvasElement & { captureStream(fps?: number): MediaStream }).captureStream(1);
  const track = stream.getVideoTracks()[0];
  track.enabled = false;
  return track;
}

export function useWebRTC(cb: WebRTCCallbacks) {
  const [callState, setCallState] = useState<CallState>("idle");
  const [channelId, setChannelId] = useState<string | null>(null);
  const [localStream, setLocalStream] = useState<MediaStream | null>(null);
  const [remoteStreams, setRemoteStreams] = useState<Map<string, MediaStream>>(new Map());
  const [participants, setParticipants] = useState<Map<string, VoiceParticipant>>(new Map());
  const [self, setSelf] = useState({ muted: false, video: false, screen: false, listenOnly: false, deafened: false });

  const pcsRef = useRef<Map<string, PeerEntry>>(new Map());
  const localStreamRef = useRef<MediaStream | null>(null);
  const cameraTrackRef = useRef<MediaStreamTrack | null>(null);
  const screenStreamRef = useRef<MediaStream | null>(null);
  const screenShareBitrateRef = useRef<number | null>(null);
  const screenAudioSendersRef = useRef<Map<string, RTCRtpSender>>(new Map());
  const iceServersRef = useRef<RTCIceServer[]>(FALLBACK_ICE);
  const channelRef = useRef<string | null>(null);
  const hasRealCameraRef = useRef(false);
  const renegotiateRef = useRef<((peerId: string) => void) | null>(null);
  // Guards against overlapping mic-acquire/renegotiation runs from rapid Unmute clicks
  // (each would re-add a track and re-offer every peer — a signaling storm).
  const audioUpgradeInFlightRef = useRef(false);
  // Push to talk and input sensitivity hold the mic back through this gate (set by
  // useVoiceControls); mute and deafen sit on top of it. Open unless something closes it.
  const gateOpenRef = useRef(true);
  // Whether the mic was muted before deafening, so undeafening puts it back as it was.
  const mutedBeforeDeafenRef = useRef(false);
  // Guards a double screen-share start (two rapid clicks would overwrite
  // screenStreamRef and leak the first capture).
  const screenShareInFlightRef = useRef(false);
  // Per-peer signaling serialization: offer/answer/candidate for a given peer must apply
  // in arrival order, else addIceCandidate can race ahead of setRemoteDescription (glare).
  const signalChainsRef = useRef<Map<string, Promise<void>>>(new Map());
  // Who is in our call, recorded as the gateway's roster and join/leave events arrive
  // (not via React state, which may lag). Signals from anyone else are ignored.
  const participantIdsRef = useRef<ReadonlySet<string>>(new Set());

  const cbRef = useRef(cb);
  cbRef.current = cb;
  const selfRef = useRef(self);
  selfRef.current = self;

  // Dev-only test seam: lets E2E tests inspect live peer-connection state.
  if (import.meta.env.DEV && typeof window !== "undefined") {
    (window as unknown as { __kkCall?: () => unknown }).__kkCall = () =>
      [...pcsRef.current.entries()].map(([id, e]) => {
        const sdp = e.pc.localDescription?.sdp ?? "";
        return {
          id,
          conn: e.pc.connectionState,
          ice: e.pc.iceConnectionState,
          recvTracks: e.pc.getReceivers().filter((r) => r.track && r.track.readyState === "live").map((r) => r.track.kind),
          sendTracks: e.pc.getSenders().map((s) => s.track).filter((track): track is MediaStreamTrack => !!track && track.readyState === "live").map((track) => track.kind),
          remoteStreamTracks: [...remoteStreams.entries()].map(([peerId, stream]) => ({
            peerId,
            tracks: stream.getTracks().filter((track) => track.readyState === "live").map((track) => track.kind),
          })),
          localTracks: localStreamRef.current?.getTracks().filter((track) => track.readyState === "live").map((track) => track.kind) ?? [],
          opusFmtp: sdp.match(/^a=fmtp:\d+ .*stereo=1.*$/im)?.[0] ?? null,
          videoCodecs: [...sdp.matchAll(/^a=rtpmap:\d+ (AV1|VP9|VP8|H264)\/90000/gim)].map((m) => m[1]),
        };
      });
  }

  // ── Peer connection plumbing ──────────────────────────────────────────────
  const createPeer = useCallback((peerId: string, initiator: boolean): PeerEntry => {
    const existing = pcsRef.current.get(peerId);
    if (existing) return existing;

    const pc = new RTCPeerConnection(rtcConfig(iceServersRef.current));
    const entry: PeerEntry = { pc, pending: [] };
    pcsRef.current.set(peerId, entry);

    const ls = localStreamRef.current;
    if (ls) {
      for (const track of ls.getTracks()) pc.addTrack(track, ls);
      // Listen-only callers have no microphone track, but still need an audio
      // m-line in their offer so existing peers can answer with voice audio.
      if (ls.getAudioTracks().length === 0) pc.addTransceiver("audio", { direction: "recvonly" });
    }

    // If someone joins while we are already screen sharing, the new peer is born
    // after the original replaceTrack() calls. Wire that peer to the active screen
    // immediately so they do not receive the stale camera/blank video track.
    const activeScreenVideo = screenStreamRef.current?.getVideoTracks()[0] ?? null;
    const activeScreenAudio = screenStreamRef.current?.getAudioTracks()[0] ?? null;
    if (activeScreenVideo && activeScreenVideo.readyState === "live") {
      const sender = pc.getSenders().find((s) => s.track?.kind === "video");
      if (sender) {
        void sender.replaceTrack(activeScreenVideo).then(() => {
          const base = screenShareBitrateRef.current;
          if (base) {
            const divisor = Math.max(1, pcsRef.current.size);
            const scaled = Math.max(1_500_000, Math.floor(base / divisor));
            void applySenderBitrate(sender, scaled);
          }
        }).catch(() => {});
      }
    }
    if (activeScreenAudio && activeScreenAudio.readyState === "live") {
      try {
        const sender = pc.addTrack(activeScreenAudio, screenStreamRef.current!);
        screenAudioSendersRef.current.set(peerId, sender);
      } catch { /* ignore */ }
    }

    pc.onicecandidate = (e) => {
      if (e.candidate) cbRef.current.sendSignal(peerId, "candidate", JSON.stringify(e.candidate.toJSON()));
    };
    // Rebuild this peer's stream from its currently-LIVE received tracks
    // (camera/screen video + mic + screen audio). Re-runs when a track arrives
    // or ends, so screen audio appears and dead tracks are dropped cleanly.
    const rebuildRemote = () => {
      setRemoteStreams((prev) => {
        const tracks = pc
          .getReceivers()
          .map((r) => r.track)
          .filter((t): t is MediaStreamTrack => !!t && t.readyState === "live");
        return new Map(prev).set(peerId, new MediaStream(tracks));
      });
    };
    pc.ontrack = (e) => {
      // removeEventListener before add so a track that fires ontrack more than once
      // (across renegotiations) never accumulates duplicate "ended" listeners.
      e.track.removeEventListener("ended", rebuildRemote);
      e.track.addEventListener("ended", rebuildRemote);
      rebuildRemote();
    };
    pc.onconnectionstatechange = () => {
      if (pc.connectionState === "connected") {
        // Crank up quality once connected. Mesh: clamp by peer count, but never
        // clobber an active screen-share sender profile with camera 720p settings.
        const peerCount = pcsRef.current.size + 1;
        const activeScreen = screenStreamRef.current?.getVideoTracks()[0];
        if (activeScreen && activeScreen.readyState === "live" && screenShareBitrateRef.current) {
          const sender = pc.getSenders().find((s) => s.track?.kind === "video");
          if (sender) {
            const scaled = Math.max(1_500_000, Math.floor(screenShareBitrateRef.current / Math.max(1, peerCount - 1)));
            void applySenderBitrate(sender, scaled);
          }
        } else {
          void applyVideoProfile(pc, CAMERA_720P, "maintain-framerate", peerCount);
        }
        void raiseAudioBitrate(pc);
      } else if (pc.connectionState === "failed") {
        try { pc.restartIce(); } catch { /* older browsers */ }
      }
    };
    // Flush a deferred renegotiation once the peer returns to a stable state.
    pc.onsignalingstatechange = () => {
      if (pc.signalingState === "stable" && entry.needsRenegotiation) {
        entry.needsRenegotiation = false;
        renegotiateRef.current?.(peerId);
      }
    };

    if (initiator) {
      (async () => {
        try {
          applyVideoCodecPreference(pc); // before createOffer
          const offer = await pc.createOffer();
          await pc.setLocalDescription({ type: offer.type, sdp: tuneOpusSdp(offer.sdp!) });
          cbRef.current.sendSignal(peerId, "offer", JSON.stringify(pc.localDescription));
        } catch (err) {
          console.warn("[webrtc] offer failed", err);
        }
      })();
    }
    return entry;
  }, []);

  const closePeer = useCallback((peerId: string) => {
    const entry = pcsRef.current.get(peerId);
    if (entry) {
      for (const r of entry.pc.getReceivers()) r.track?.stop();
      try { entry.pc.close(); } catch { /* ignore */ }
      pcsRef.current.delete(peerId);
    }
    screenAudioSendersRef.current.delete(peerId);
    setRemoteStreams((prev) => {
      if (!prev.has(peerId)) return prev;
      const next = new Map(prev);
      next.delete(peerId);
      return next;
    });
  }, []);

  /** Re-offer a peer (used when screen-audio add/remove changes the m-line set).
   *  If the peer isn't stable yet, defer — onsignalingstatechange retries. */
  const renegotiate = useCallback(async (peerId: string) => {
    const entry = pcsRef.current.get(peerId);
    if (!entry) return;
    if (entry.pc.signalingState !== "stable") {
      entry.needsRenegotiation = true;
      return;
    }
    try {
      applyVideoCodecPreference(entry.pc);
      const offer = await entry.pc.createOffer();
      if (entry.pc.signalingState !== "stable") {
        entry.needsRenegotiation = true; // raced during the await
        return;
      }
      await entry.pc.setLocalDescription({ type: offer.type, sdp: tuneOpusSdp(offer.sdp!) });
      cbRef.current.sendSignal(peerId, "offer", JSON.stringify(entry.pc.localDescription));
    } catch (e) {
      entry.needsRenegotiation = true;
      console.warn("[webrtc] renegotiate failed; will retry on stable", e);
    }
  }, []);
  renegotiateRef.current = renegotiate;

  // ── Gateway-driven handlers (wired in App.tsx) ────────────────────────────
  const onRoster = useCallback((cid: string, peers: VoicePeer[]) => {
    if (channelRef.current !== cid) return;
    participantIdsRef.current = new Set([...participantIdsRef.current, ...peers.map((p) => p.user_id)]);
    setParticipants((prev) => {
      const next = new Map(prev);
      for (const p of peers) {
        // Prefer the roster's own listen-only flag; fall back to any value an earlier
        // VoiceState already set for this peer, else default to false. (Without the
        // roster flag a joiner would show existing listen-only peers as live-mic until
        // their next state change.)
        next.set(p.user_id, {
          user_id: p.user_id, user: p.user, muted: p.muted, video: p.video, screen: p.screen,
          listenOnly: p.listenOnly ?? prev.get(p.user_id)?.listenOnly ?? false,
          deafened: p.deafened ?? false,
        });
      }
      return next;
    });
    for (const p of peers) createPeer(p.user_id, true);
    setCallState("connected");
  }, [createPeer]);

  const onPeerSignal = useCallback(async (sig: { from: string; channel_id: string; kind: string; payload: string }) => {
    const { from, kind, payload } = sig;
    // Only from a current participant of the call we're in on that channel. The server
    // sends a joiner's VoiceState before any of its signals (same ordered queue), and
    // the joiner gets the roster before it offers, so legitimate first offers pass.
    if (channelRef.current === null || sig.channel_id !== channelRef.current) return;
    if (!participantIdsRef.current.has(from)) return;

    // The actual handling for ONE signal. Chained per-peer below so offer →
    // setRemoteDescription always completes before a following candidate is applied.
    const apply = async () => {
      if (kind === "offer") {
        const entry = pcsRef.current.get(from) ?? createPeer(from, false);
        // Perfect-negotiation collision handling: if we're mid-offer when a peer's
        // offer arrives (rare glare, e.g. ICE restart), the "polite" peer rolls
        // back and accepts; the "impolite" peer ignores. Deterministic by user id.
        const collision = entry.pc.signalingState !== "stable";
        const polite = cbRef.current.currentUserId > from;
        if (collision) {
          if (!polite) return;
          try { await entry.pc.setLocalDescription({ type: "rollback" }); } catch { return; }
        }
        await entry.pc.setRemoteDescription(JSON.parse(payload));
        for (const c of entry.pending.splice(0)) await entry.pc.addIceCandidate(c).catch(() => {});
        applyVideoCodecPreference(entry.pc); // before createAnswer
        const answer = await entry.pc.createAnswer();
        await entry.pc.setLocalDescription({ type: answer.type, sdp: tuneOpusSdp(answer.sdp!) });
        cbRef.current.sendSignal(from, "answer", JSON.stringify(entry.pc.localDescription));
      } else if (kind === "answer") {
        const entry = pcsRef.current.get(from);
        if (!entry) return;
        await entry.pc.setRemoteDescription(JSON.parse(payload));
        for (const c of entry.pending.splice(0)) await entry.pc.addIceCandidate(c).catch(() => {});
      } else if (kind === "candidate") {
        const entry = pcsRef.current.get(from);
        if (!entry) return;
        const cand: RTCIceCandidateInit = JSON.parse(payload);
        if (entry.pc.remoteDescription) await entry.pc.addIceCandidate(cand).catch(() => {});
        else entry.pending.push(cand);
      }
    };

    // Serialize per peer: append to that peer's promise chain so signals apply strictly
    // in arrival order. One signal's failure must not poison the chain (catch in tail).
    const chains = signalChainsRef.current;
    const prev = chains.get(from) ?? Promise.resolve();
    const next = prev.then(apply).catch((err) => {
      console.warn("[webrtc] signal handling failed", err);
    });
    chains.set(from, next);
    // Garbage-collect the chain entry once it's the tail and settled, so the map doesn't
    // grow unbounded across reconnects.
    void next.finally(() => {
      if (chains.get(from) === next) chains.delete(from);
    });
    await next;
  }, [createPeer]);

  const onVoiceState = useCallback((s: {
    channel_id: string; user_id: string; user: PublicUser; joined: boolean; muted: boolean; video: boolean; screen: boolean; listenOnly: boolean;
    deafened?: boolean;
  }) => {
    if (channelRef.current !== s.channel_id) return;
    if (s.user_id === cbRef.current.currentUserId) return;
    const ids = new Set(participantIdsRef.current);
    if (s.joined) ids.add(s.user_id);
    else ids.delete(s.user_id);
    participantIdsRef.current = ids;
    if (s.joined) {
      setParticipants((prev) => new Map(prev).set(s.user_id, {
        user_id: s.user_id, user: s.user, muted: s.muted, video: s.video, screen: s.screen, listenOnly: s.listenOnly,
        deafened: s.deafened ?? false,
      }));
    } else {
      closePeer(s.user_id);
      setParticipants((prev) => {
        const next = new Map(prev);
        next.delete(s.user_id);
        return next;
      });
    }
  }, [closePeer]);

  // ── Local media acquisition ───────────────────────────────────────────────
  const acquireMicStream = useCallback(async (): Promise<MediaStream | null> => {
    if (!navigator.mediaDevices?.getUserMedia) return null;

    let stream: MediaStream | null = null;
    try {
      stream = await navigator.mediaDevices.getUserMedia({ audio: VOICE_AUDIO });
    } catch (voiceErr) {
      console.warn("[webrtc] mic capture with voice processing failed; retrying plain audio", voiceErr);
      try {
        stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      } catch (plainErr) {
        console.warn("[webrtc] plain mic capture failed; joining listen-only", plainErr);
      }
    }

    if (!stream?.getAudioTracks().length) return null;
    for (const track of stream.getAudioTracks()) track.enabled = true;
    return stream;
  }, []);

  const acquireLocalMedia = useCallback(async (wantVideo: boolean): Promise<{ stream: MediaStream; hasMic: boolean }> => {
    const micStream = await acquireMicStream();
    const stream = new MediaStream(micStream?.getAudioTracks() ?? []);

    if (wantVideo) {
      try {
        const cam = await navigator.mediaDevices.getUserMedia({ video: true });
        const videoTrack = cam.getVideoTracks()[0] ?? null;
        if (videoTrack) stream.addTrack(videoTrack);
        hasRealCameraRef.current = !!videoTrack;
      } catch (err) {
        console.warn("[webrtc] camera capture failed; joining voice-only", err);
        stream.addTrack(blankVideoTrack());
        hasRealCameraRef.current = false;
      }
    } else {
      // Voice-only should feel like voice-only: ask for microphone, not camera.
      stream.addTrack(blankVideoTrack());
      hasRealCameraRef.current = false;
    }

    const videoTrack = stream.getVideoTracks()[0] ?? null;
    cameraTrackRef.current = videoTrack;
    if (videoTrack) videoTrack.enabled = wantVideo && hasRealCameraRef.current;
    return { stream, hasMic: stream.getAudioTracks().length > 0 };
  }, [acquireMicStream]);

  // ── Public actions ────────────────────────────────────────────────────────
  const joinVoice = useCallback(async (cid: string, opts?: { video?: boolean; muted?: boolean }) => {
    if (channelRef.current) return;
    setCallState("joining");
    try {
      // Fetch fresh ICE servers (short-lived TURN creds) before any peer is made.
      // Race a 5s timeout so a hung request can't trap the user on "joining".
      const iceTimeout = new Promise<RTCIceServer[]>((_, reject) =>
        setTimeout(() => reject(new Error("ice-servers timeout")), 5000),
      );
      iceServersRef.current = await Promise.race([cbRef.current.getIceServers(), iceTimeout]).catch((e) => {
        console.warn("[webrtc] ICE fetch failed/slow — STUN fallback", e);
        return FALLBACK_ICE;
      });
      const wantVideo = opts?.video ?? false;
      const joinMuted = opts?.muted ?? false;
      const { stream, hasMic } = await acquireLocalMedia(wantVideo);
      for (const track of stream.getAudioTracks()) track.enabled = !joinMuted && gateOpenRef.current;
      localStreamRef.current = stream;
      setLocalStream(stream);
      channelRef.current = cid;
      setChannelId(cid);
      const startVideo = wantVideo && hasRealCameraRef.current;
      const listenOnly = !hasMic;
      const muted = listenOnly || joinMuted;
      mutedBeforeDeafenRef.current = false;
      setSelf({ muted, video: startVideo, screen: false, listenOnly, deafened: false });
      cbRef.current.sendJoin(cid, muted, startVideo, listenOnly);
      setCallState("connected");
    } catch (err) {
      localStreamRef.current?.getTracks().forEach((t) => t.stop());
      localStreamRef.current = null;
      channelRef.current = null;
      setLocalStream(null);
      setChannelId(null);
      setCallState("idle");
      throw err;
    }
  }, [acquireLocalMedia]);

  const hangUp = useCallback(() => {
    const cid = channelRef.current;
    if (cid) cbRef.current.sendLeave(cid);
    for (const id of [...pcsRef.current.keys()]) closePeer(id);
    localStreamRef.current?.getTracks().forEach((t) => t.stop());
    screenStreamRef.current?.getTracks().forEach((t) => t.stop());
    screenAudioSendersRef.current.clear();
    localStreamRef.current = null;
    screenStreamRef.current = null;
    cameraTrackRef.current = null;
    channelRef.current = null;
    participantIdsRef.current = new Set();
    setLocalStream(null);
    setRemoteStreams(new Map());
    setParticipants(new Map());
    mutedBeforeDeafenRef.current = false;
    setSelf({ muted: false, video: false, screen: false, listenOnly: false, deafened: false });
    setChannelId(null);
    setCallState("idle");
  }, [closePeer]);

  const pushMeta = useCallback((next: { muted: boolean; video: boolean; screen: boolean; listenOnly: boolean; deafened: boolean }) => {
    const cid = channelRef.current;
    if (cid) cbRef.current.sendMeta(cid, next.muted, next.video, next.screen, next.listenOnly, next.deafened);
  }, []);

  const toggleAudio = useCallback(async () => {
    const current = selfRef.current;
    let track = localStreamRef.current?.getAudioTracks()[0] ?? null;

    // If the user joined listen-only, clicking Unmute should try to acquire a mic
    // without forcing them to leave/rejoin. If permission still fails, stay listen-only.
    if (current.muted && !track) {
      // Guard: a second Unmute click while we're still acquiring/renegotiating must
      // not kick off a parallel run (which re-adds a track + re-offers every peer).
      if (audioUpgradeInFlightRef.current) return;
      audioUpgradeInFlightRef.current = true;
      try {
        const micStream = await acquireMicStream();
        track = micStream?.getAudioTracks()[0] ?? null;
        if (!track) {
          const next = { ...selfRef.current, muted: true, listenOnly: true };
          setSelf(next);
          pushMeta(next);
          return;
        }

        // Immutable: build a NEW stream from the existing tracks plus the new audio
        // track instead of mutating the live stream object in place.
        const prevTracks = localStreamRef.current?.getTracks() ?? [];
        const stream = new MediaStream([...prevTracks, track]);
        localStreamRef.current = stream;
        setLocalStream(new MediaStream(stream.getTracks()));

        // Renegotiate peers sequentially (await each) so we never fire concurrent
        // offers — the in-flight guard above keeps overlapping toggles out too.
        for (const [peerId, { pc }] of pcsRef.current) {
          const transceiver = pc.getTransceivers().find((t) => t.receiver.track?.kind === "audio" || t.sender.track?.kind === "audio");
          if (transceiver) {
            transceiver.direction = "sendrecv";
            await transceiver.sender.replaceTrack(track).catch(() => {});
          } else {
            pc.addTrack(track, stream);
          }
          await renegotiate(peerId);
        }
      } finally {
        audioUpgradeInFlightRef.current = false;
      }
    }

    // Compute next state, then run side-effects (DOM track mutation + network push)
    // OUTSIDE the setSelf updater — updaters must be pure and may run twice.
    // Unmuting while deafened undeafens too, as Discord does.
    const prev = selfRef.current;
    const mic = toggleMuteState({ muted: prev.muted, deafened: prev.deafened, mutedBeforeDeafen: mutedBeforeDeafenRef.current });
    mutedBeforeDeafenRef.current = mic.mutedBeforeDeafen;
    const latestTrack = localStreamRef.current?.getAudioTracks()[0] ?? null;
    if (latestTrack) latestTrack.enabled = !mic.muted && gateOpenRef.current;
    const next = { ...prev, muted: mic.muted, deafened: mic.deafened, listenOnly: mic.muted && !latestTrack };
    setSelf(next);
    pushMeta(next);
  }, [acquireMicStream, pushMeta, renegotiate]);

  /** Deafen: hear nobody (CallOverlay silences the call's sound) and mute the mic too.
   *  Undeafening puts the mic back as it was. */
  const toggleDeafen = useCallback(() => {
    if (!channelRef.current) return;
    const prev = selfRef.current;
    const mic = toggleDeafenState({ muted: prev.muted, deafened: prev.deafened, mutedBeforeDeafen: mutedBeforeDeafenRef.current });
    mutedBeforeDeafenRef.current = mic.mutedBeforeDeafen;
    // Someone listening without a microphone stays muted whatever happens.
    const muted = mic.muted || prev.listenOnly;
    const track = localStreamRef.current?.getAudioTracks()[0] ?? null;
    if (track) track.enabled = !muted && gateOpenRef.current;
    const next = { ...prev, muted, deafened: mic.deafened };
    setSelf(next);
    pushMeta(next);
  }, [pushMeta]);

  /** Push to talk / input sensitivity: let the mic through or hold it back, under mute. */
  const setTransmitGate = useCallback((open: boolean) => {
    if (gateOpenRef.current === open) return;
    gateOpenRef.current = open;
    const track = localStreamRef.current?.getAudioTracks()[0] ?? null;
    if (track) track.enabled = !selfRef.current.muted && open;
  }, []);

  const toggleVideo = useCallback(async () => {
    const cur = selfRef.current;

    // Voice-only joins intentionally ask for mic only. If the user later turns
    // camera on, acquire the camera then and swap it onto the existing video
    // senders — no dead button, no rejoin required.
    if (!cur.video && !hasRealCameraRef.current) {
      try {
        const cam = await navigator.mediaDevices.getUserMedia({ video: true });
        const track = cam.getVideoTracks()[0] ?? null;
        if (!track) return;
        cameraTrackRef.current?.stop();
        cameraTrackRef.current = track;
        hasRealCameraRef.current = true;
        const audioTracks = localStreamRef.current?.getAudioTracks() ?? [];
        const nextStream = new MediaStream([...audioTracks, track]);
        localStreamRef.current = nextStream;
        if (!cur.screen) {
          for (const { pc } of pcsRef.current.values()) {
            const sender = pc.getSenders().find((s) => s.track?.kind === "video");
            if (sender) void sender.replaceTrack(track).catch(() => {});
          }
          setLocalStream(nextStream);
        }
      } catch (err) {
        console.warn("[webrtc] camera enable failed", err);
        return;
      }
    }

    const latest = selfRef.current;
    const video = !latest.video;
    const track = cameraTrackRef.current;
    if (track && !latest.screen) track.enabled = video;
    const next = { ...latest, video };
    setSelf(next);
    pushMeta(next);
  }, [pushMeta]);

  /** Start/stop screen share. Video swap is renegotiation-free (replaceTrack);
   *  optional system audio adds a track and renegotiates each peer. */
  const toggleScreenShare = useCallback(async (opts?: { presetId?: ScreenSharePresetId; wantAudio?: boolean }) => {
    const cur = selfRef.current;
    if (cur.screen) {
      // ── Stop sharing ──
      // Detach the onended handler BEFORE stopping the track: track.stop() fires
      // "ended", which would otherwise re-enter toggleScreenShare and — because setSelf
      // is async — take the START branch and re-prompt getDisplayMedia.
      const stoppingVideo = screenStreamRef.current?.getVideoTracks()[0] ?? null;
      if (stoppingVideo) stoppingVideo.onended = null;
      screenStreamRef.current?.getTracks().forEach((t) => t.stop());
      screenStreamRef.current = null;
      screenShareBitrateRef.current = null;
      const cam = cameraTrackRef.current;
      for (const { pc } of pcsRef.current.values()) {
        const sender = pc.getSenders().find((s) => s.track?.kind === "video");
        if (sender && cam) await sender.replaceTrack(cam).catch(() => {});
      }
      // Remove screen-audio senders + renegotiate to drop the m-line.
      let hadAudio = false;
      for (const [id, sender] of screenAudioSendersRef.current) {
        const entry = pcsRef.current.get(id);
        try { entry?.pc.removeTrack(sender); hadAudio = true; } catch { /* ignore */ }
      }
      screenAudioSendersRef.current.clear();
      if (cam) cam.enabled = cur.video;
      setLocalStream(localStreamRef.current);
      const next = { ...cur, screen: false };
      setSelf(next);
      pushMeta(next);
      if (hadAudio) for (const id of pcsRef.current.keys()) await renegotiate(id);
      return;
    }

    // ── Start sharing ──
    // Guard a double start: a second rapid click must not run a parallel capture that
    // overwrites screenStreamRef and leaks the first one.
    if (screenShareInFlightRef.current) return;
    screenShareInFlightRef.current = true;
    try {
      const preset = getPreset(opts?.presetId ?? DEFAULT_PRESET_ID);
      let captured;
      try {
        captured = await captureDisplay(preset, opts?.wantAudio ?? false);
      } catch {
        return; // user cancelled the native picker
      }
      const { stream: display, videoTrack: screenTrack, audioTrack } = captured;
      // Stop any stale capture before reassigning so we never leak a prior screen stream.
      screenStreamRef.current?.getTracks().forEach((t) => t.stop());
      screenStreamRef.current = display;
      screenShareBitrateRef.current = preset.maxBitrate;

      // Swap the screen video onto every sender (no renegotiation) + clamp bitrate by peer count.
      const divisor = Math.max(1, pcsRef.current.size);
      const perPeerBitrate = Math.max(1_500_000, Math.floor(preset.maxBitrate / divisor));
      for (const { pc } of pcsRef.current.values()) {
        const sender = pc.getSenders().find((s) => s.track?.kind === "video");
        if (sender) {
          await sender.replaceTrack(screenTrack).catch(() => {});
          await applySenderBitrate(sender, perPeerBitrate);
        }
      }

      // Optional system/tab audio → its own sender per peer; needs renegotiation.
      if (audioTrack) {
        for (const [id, { pc }] of pcsRef.current) {
          try {
            const sender = pc.addTrack(audioTrack, display);
            screenAudioSendersRef.current.set(id, sender);
          } catch { /* ignore */ }
        }
        for (const id of pcsRef.current.keys()) await renegotiate(id);
      }

      // Local self-tile previews the screen.
      const preview = new MediaStream([screenTrack, ...(localStreamRef.current?.getAudioTracks() ?? [])]);
      setLocalStream(preview);
      screenTrack.onended = () => { void toggleScreenShare(); };
      const next = { ...selfRef.current, screen: true };
      setSelf(next);
      pushMeta(next);
    } finally {
      screenShareInFlightRef.current = false;
    }
  }, [pushMeta, renegotiate]);

  // Tear down media + peer connections if the component unmounts mid-call.
  useEffect(() => {
    return () => {
      // eslint-disable-next-line react-hooks/exhaustive-deps -- unmount-only teardown must read the LATEST refs (streams get reassigned), not mount-time snapshots
      for (const { pc } of pcsRef.current.values()) {
        try { pc.close(); } catch { /* ignore */ }
      }
      pcsRef.current.clear();
      localStreamRef.current?.getTracks().forEach((t) => t.stop());
      screenStreamRef.current?.getTracks().forEach((t) => t.stop());
    };
  }, []);

  const participantList = [...participants.values()];

  // Live per-peer connection quality (RTT / loss / jitter → signal bars).
  const getPeers = useCallback(() => {
    const m = new Map<string, RTCPeerConnection>();
    for (const [id, e] of pcsRef.current) m.set(id, e.pc);
    return m;
  }, []);
  const quality = usePeerQuality(getPeers, participantList.map((p) => p.user_id));

  return {
    callState,
    channelId,
    localStream,
    remoteStreams,
    participants: participantList,
    self,
    quality,
    joinVoice,
    hangUp,
    toggleAudio,
    toggleDeafen,
    setTransmitGate,
    toggleVideo,
    toggleScreenShare,
    // gateway-driven
    onRoster,
    onPeerSignal,
    onVoiceState,
    // Voice E2EE key gossip — a no-op in mesh mode (P2P media isn't relayed through an
    // SFU, so there's nothing to frame-encrypt); only the LiveKit engine implements it.
    onVoiceKey: (_channelId: string, _fromUserId: string, _envelope: string) => {},
  };
}

export type AttachableVideoTrack = {
  attach: (el: HTMLMediaElement) => HTMLMediaElement;
  detach: (el: HTMLMediaElement) => HTMLMediaElement;
};

export type UseWebRTCReturn = ReturnType<typeof useWebRTC> & {
  remoteVideoTracks?: ReadonlyMap<string, AttachableVideoTrack>;
};
export type { PeerQuality };
