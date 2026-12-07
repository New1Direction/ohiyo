import { useCallback, useEffect, useRef, useState } from "react";
import type { Room, RemoteParticipant, RemoteTrack, RoomOptions, ExternalE2EEKeyProvider } from "livekit-client";
import type { PublicUser } from "../api";
import { api } from "../api";
import type { VoicePeer } from "../gateway";
import { encryptFor, decryptFrom } from "../lib/signal";
import {
  generateRoomKey,
  encodeVoiceEnvelope,
  decodeVoiceEnvelope,
  pickCanonical,
  shouldReplyWithOurs,
} from "../lib/voiceKey";
import { usePeerQuality } from "../webrtc/usePeerQuality";
import type { ScreenSharePresetId } from "../webrtc/screenShare";
import { enableLiveKitMicrophone, liveKitScreenShareOptions } from "../webrtc/livekit";
import { toggleDeafenState } from "../lib/voiceControls";
import type { AttachableVideoTrack, CallState, VoiceParticipant, WebRTCCallbacks, UseWebRTCReturn } from "./useWebRTC";

// Media E2EE (FrameCryptor) is on by default whenever the SFU is on; set
// VITE_LIVEKIT_E2EE=false to disable (e.g. if a deployment's webview lacks the
// Encoded-Transform API the worker needs).
const E2EE_ENABLED = import.meta.env.VITE_LIVEKIT_E2EE !== "false";

/**
 * LiveKit (SFU) voice engine — a drop-in replacement for `useWebRTC` returning the
 * SAME shape, so `CallOverlay` and `App` are unchanged. Each client sends its media
 * once to LiveKit (no N×N mesh), lifting the ~4-5 person ceiling.
 *
 * Presence still rides the gateway (sendJoin/Leave/Meta) so "who's in voice" and the
 * "Join" button keep working; only the *media* path is LiveKit.
 *
 * Feature-flagged off by default. Compiles + typechecks; a real multi-party call
 * needs a running LiveKit instance (see infra/livekit/) to verify end-to-end.
 */
export function useWebRTCLiveKit(cb: WebRTCCallbacks, token: string): UseWebRTCReturn {
  const [callState, setCallState] = useState<CallState>("idle");
  const [channelId, setChannelId] = useState<string | null>(null);
  const [localStream, setLocalStream] = useState<MediaStream | null>(null);
  const [remoteStreams, setRemoteStreams] = useState<Map<string, MediaStream>>(new Map());
  const [remoteVideoTracks, setRemoteVideoTracks] = useState<Map<string, AttachableVideoTrack>>(new Map());
  const [participants, setParticipants] = useState<Map<string, VoiceParticipant>>(new Map());
  const [self, setSelf] = useState({ muted: false, video: false, screen: false, listenOnly: false, deafened: false });

  const roomRef = useRef<Room | null>(null);
  const channelRef = useRef<string | null>(null);
  // Keep callbacks/token current without rebuilding the stable handlers below.
  const cbRef = useRef(cb);
  cbRef.current = cb;
  const tokenRef = useRef(token);
  tokenRef.current = token;

  // Voice E2EE: the FrameCryptor key provider + worker for the active call, our OWN room
  // key per channel (what we announce), and the per-participant own-keys we've collected
  // (sourceId → key, including ours). The key we feed the FrameCryptor is the smallest-id
  // entry; evicting a participant on leave rotates it automatically.
  const keyProviderRef = useRef<ExternalE2EEKeyProvider | null>(null);
  const e2eeWorkerRef = useRef<Worker | null>(null);
  const myVoiceKeyRef = useRef<Map<string, Uint8Array>>(new Map());
  const peerVoiceKeysRef = useRef<Map<string, Map<string, Uint8Array>>>(new Map());
  // LiveKit gives identity/name only. Preserve the richer Ohiyo PublicUser from
  // gateway VoiceState so call tiles can show real profile pictures.
  const voiceUsersRef = useRef<Map<string, PublicUser>>(new Map());
  // Who is deafened, from gateway VoiceState (LiveKit itself doesn't know).
  const voiceDeafRef = useRef<Map<string, boolean>>(new Map());
  // Deafen state for this device, and whether the mic was muted before deafening.
  const deafenedRef = useRef(false);
  const mutedBeforeDeafenRef = useRef(false);
  // Push to talk / input sensitivity gate (set by useVoiceControls), under mute.
  const gateOpenRef = useRef(true);

  // Our own key for a channel (minted once per call), also recorded in the collected set.
  const ensureMyVoiceKey = useCallback((cid: string): Uint8Array => {
    let mine = myVoiceKeyRef.current.get(cid);
    if (!mine) {
      mine = generateRoomKey();
      myVoiceKeyRef.current.set(cid, mine);
    }
    let collected = peerVoiceKeysRef.current.get(cid);
    if (!collected) {
      collected = new Map();
      peerVoiceKeysRef.current.set(cid, collected);
    }
    collected.set(cbRef.current.currentUserId, mine);
    return mine;
  }, []);

  // Feed the live FrameCryptor the canonical (smallest-id) key from what we've collected.
  const applyCanonicalKey = useCallback(async (cid: string) => {
    if (cid !== channelRef.current || !keyProviderRef.current) return;
    const canonical = pickCanonical(peerVoiceKeysRef.current.get(cid) ?? new Map());
    if (canonical) await keyProviderRef.current.setKey(new Uint8Array(canonical.key).buffer);
  }, []);

  // Encrypt OUR OWN key to each recipient (pairwise Signal) and relay it. The envelope's
  // source id is always us, so a relay can never announce another member's key.
  const distributeMyVoiceKey = useCallback(async (cid: string, recipientIds: string[]) => {
    const myId = cbRef.current.currentUserId;
    const mine = myVoiceKeyRef.current.get(cid);
    if (!mine) return;
    const env = encodeVoiceEnvelope(mine, myId);
    const envelopes: Record<string, string> = {};
    for (const uid of recipientIds) {
      if (uid === myId) continue;
      const ct = await encryptFor(tokenRef.current, uid, env);
      if (ct) envelopes[uid] = ct;
    }
    if (Object.keys(envelopes).length) await api.distributeVoiceKey(tokenRef.current, cid, envelopes);
  }, []);

  // A participant left the call: drop their key and rotate to the next canonical one, so
  // they can't decrypt anything sent afterward (forward secrecy on leave).
  const evictVoiceKey = useCallback(
    (cid: string, userId: string) => {
      peerVoiceKeysRef.current.get(cid)?.delete(userId);
      void applyCanonicalKey(cid);
    },
    [applyCanonicalKey]
  );

  const toVP = (p: RemoteParticipant): VoiceParticipant => {
    const known = voiceUsersRef.current.get(p.identity);
    return {
      user_id: p.identity,
      user: known ?? ({ id: p.identity, username: p.identity, display_name: p.name || p.identity, avatar_url: null } as PublicUser),
      muted: !p.isMicrophoneEnabled,
      video: p.isCameraEnabled,
      screen: p.isScreenShareEnabled,
      // Listen-only = joined without ever publishing a mic track; distinct from muted
      // (mic track present but disabled), which still has an audio publication.
      listenOnly: p.audioTrackPublications.size === 0,
      deafened: voiceDeafRef.current.get(p.identity) ?? false,
    };
  };

  // Rebuild remote participant + stream maps from the room's current state.
  const refresh = useCallback(() => {
    const room = roomRef.current;
    if (!room) return;
    const parts = new Map<string, VoiceParticipant>();
    const streams = new Map<string, MediaStream>();
    const videoTracks = new Map<string, AttachableVideoTrack>();
    for (const p of room.remoteParticipants.values()) {
      parts.set(p.identity, toVP(p));
      const ms = new MediaStream();
      let preferredVideo: RemoteTrack | null = null;
      for (const pub of p.trackPublications.values()) {
        const track = pub.track;
        const t = track?.mediaStreamTrack;
        if (t) ms.addTrack(t);
        if (track && track.kind === "video") {
          // Prefer screen share over camera when both exist; attaching the RemoteTrack
          // keeps LiveKit's adaptiveStream IntersectionObserver + size tracking working.
          if (!preferredVideo || String(pub.source).includes("screen")) preferredVideo = track;
        }
      }
      if (ms.getTracks().length) streams.set(p.identity, ms);
      if (preferredVideo) videoTracks.set(p.identity, preferredVideo);
    }
    setParticipants(parts);
    setRemoteStreams(streams);
    setRemoteVideoTracks(videoTracks);
  }, []);

  const refreshLocal = useCallback(() => {
    const room = roomRef.current;
    if (!room) return;
    const ms = new MediaStream();
    for (const pub of room.localParticipant.trackPublications.values()) {
      const t = pub.track?.mediaStreamTrack;
      if (t) ms.addTrack(t);
    }
    setLocalStream(ms.getTracks().length ? ms : null);
    setSelf((prev) => ({
      muted: !room.localParticipant.isMicrophoneEnabled,
      video: room.localParticipant.isCameraEnabled,
      screen: room.localParticipant.isScreenShareEnabled,
      listenOnly: prev.listenOnly,
      deafened: deafenedRef.current,
    }));
  }, []);

  // Hold the published mic back while the push to talk / sensitivity gate is closed. A mic
  // muted through LiveKit stays muted either way.
  const applyGate = useCallback(() => {
    const lp = roomRef.current?.localParticipant;
    if (!lp) return;
    for (const pub of lp.audioTrackPublications.values()) {
      if (String(pub.source) !== "microphone") continue;
      const t = pub.track?.mediaStreamTrack;
      if (t) t.enabled = lp.isMicrophoneEnabled && gateOpenRef.current;
    }
  }, []);

  const reset = useCallback(() => {
    // Burn the E2EE worker + key provider and all room keys for the ended call.
    e2eeWorkerRef.current?.terminate();
    e2eeWorkerRef.current = null;
    keyProviderRef.current = null;
    myVoiceKeyRef.current.clear();
    peerVoiceKeysRef.current.clear();
    setCallState("idle");
    setChannelId(null);
    channelRef.current = null;
    setLocalStream(null);
    setRemoteStreams(new Map());
    setRemoteVideoTracks(new Map());
    setParticipants(new Map());
    voiceDeafRef.current.clear();
    deafenedRef.current = false;
    mutedBeforeDeafenRef.current = false;
    setSelf({ muted: false, video: false, screen: false, listenOnly: false, deafened: false });
  }, []);

  const joinVoice = useCallback(
    async (cid: string, opts?: { video?: boolean; muted?: boolean }) => {
      // Guard against a rapid double-join: a second call would `new Room()` again
      // and orphan the first (WS socket + E2EE worker + mic all leaked).
      if (roomRef.current || callState !== "idle") return;
      channelRef.current = cid;
      setChannelId(cid);
      setCallState("joining");
      const joinMuted = opts?.muted ?? false;
      // Announce presence over the gateway (drives the member-list "in voice" + Join).
      // LiveKit can start muted; the user can unmute later without leaving the room.
      cbRef.current.sendJoin(cid, joinMuted, opts?.video ?? false, false);
      try {
        const { token: lkToken, url } = await api.getLiveKitToken(tokenRef.current, cid);
        // Lazy-load the SDK + worker URL so LiveKit stays out of the initial bundle.
        const [{ Room, RoomEvent, ExternalE2EEKeyProvider }, { default: e2eeWorkerUrl }] = await Promise.all([
          import("livekit-client"),
          import("livekit-client/e2ee-worker?url"),
        ]);

        // Mint our own room key for this call (the only key we announce).
        const myKey = ensureMyVoiceKey(cid);

        const roomOpts: RoomOptions = { adaptiveStream: true, dynacast: true };
        if (E2EE_ENABLED) {
          // ExternalE2EEKeyProvider runs HKDF over the raw 32 bytes internally — no
          // hand-rolled media crypto. The worker does the actual frame (de/en)cryption.
          const keyProvider = new ExternalE2EEKeyProvider();
          await keyProvider.setKey(new Uint8Array(myKey).buffer);
          const worker = new Worker(e2eeWorkerUrl, { type: "module" });
          keyProviderRef.current = keyProvider;
          e2eeWorkerRef.current = worker;
          roomOpts.e2ee = { keyProvider, worker };
        }
        const room = new Room(roomOpts);
        roomRef.current = room;
        room
          .on(RoomEvent.TrackSubscribed, refresh)
          .on(RoomEvent.TrackUnsubscribed, refresh)
          .on(RoomEvent.ParticipantConnected, refresh)
          // On leave, evict the departed participant's key (rotates the room key) too.
          .on(RoomEvent.ParticipantDisconnected, (p) => {
            evictVoiceKey(cid, p.identity);
            refresh();
          })
          .on(RoomEvent.TrackMuted, refresh)
          .on(RoomEvent.TrackUnmuted, refresh)
          .on(RoomEvent.LocalTrackPublished, refreshLocal)
          .on(RoomEvent.LocalTrackUnpublished, refreshLocal)
          .on(RoomEvent.Disconnected, reset);
        await room.connect(url, lkToken);
        if (E2EE_ENABLED) await room.setE2EEEnabled(true);
        const micResult = await enableLiveKitMicrophone(room.localParticipant, !joinMuted);
        if (opts?.video) await room.localParticipant.setCameraEnabled(true);
        refresh();
        refreshLocal();
        applyGate();
        const nextSelf = {
          muted: joinMuted || micResult === "listen-only",
          video: room.localParticipant.isCameraEnabled,
          screen: room.localParticipant.isScreenShareEnabled,
          listenOnly: micResult === "listen-only",
          deafened: false,
        };
        setSelf(nextSelf);
        cbRef.current.sendMeta(cid, nextSelf.muted, nextSelf.video, nextSelf.screen, nextSelf.listenOnly, false);
        setCallState("connected");
        // Announce our key to everyone already in the room so we all converge.
        if (E2EE_ENABLED) {
          const recips = [...room.remoteParticipants.values()].map((p) => p.identity);
          if (recips.length) void distributeMyVoiceKey(cid, recips);
        }
      } catch (e) {
        // A failure after room.connect() leaves a partially-connected room that reset()
        // doesn't touch — disconnect it so we don't leak the socket + media.
        void roomRef.current?.disconnect();
        roomRef.current = null;
        reset();
        throw e;
      }
    },
    [callState, refresh, refreshLocal, reset, applyGate, ensureMyVoiceKey, distributeMyVoiceKey, evictVoiceKey]
  );

  const hangUp = useCallback(() => {
    const cid = channelRef.current;
    if (cid) cbRef.current.sendLeave(cid);
    void roomRef.current?.disconnect();
    roomRef.current = null;
    reset();
  }, [reset]);

  const pushMeta = useCallback(() => {
    const room = roomRef.current;
    const cid = channelRef.current;
    if (!room || !cid) return;
    const listenOnly = room.localParticipant.audioTrackPublications.size === 0;
    cbRef.current.sendMeta(
      cid,
      listenOnly || !room.localParticipant.isMicrophoneEnabled,
      room.localParticipant.isCameraEnabled,
      room.localParticipant.isScreenShareEnabled,
      listenOnly,
      deafenedRef.current
    );
  }, []);

  const toggleAudio = useCallback(async () => {
    const room = roomRef.current;
    if (!room) return;
    const shouldPublish = !room.localParticipant.isMicrophoneEnabled;
    // Unmuting while deafened undeafens too, as Discord does.
    if (shouldPublish) {
      deafenedRef.current = false;
      mutedBeforeDeafenRef.current = false;
    }
    await enableLiveKitMicrophone(room.localParticipant, shouldPublish).then((micResult) => {
      applyGate();
      refreshLocal();
      if (micResult === "listen-only") {
        setSelf((prev) => ({ ...prev, muted: true, listenOnly: true }));
      }
      pushMeta();
    });
  }, [refreshLocal, pushMeta, applyGate]);

  /** Deafen: hear nobody (CallOverlay silences the call's sound) and mute the mic too.
   *  Undeafening puts the mic back as it was. */
  const toggleDeafen = useCallback(async () => {
    const room = roomRef.current;
    if (!room) return;
    const lp = room.localParticipant;
    const mic = toggleDeafenState({
      muted: !lp.isMicrophoneEnabled,
      deafened: deafenedRef.current,
      mutedBeforeDeafen: mutedBeforeDeafenRef.current,
    });
    deafenedRef.current = mic.deafened;
    mutedBeforeDeafenRef.current = mic.mutedBeforeDeafen;
    if (mic.muted === lp.isMicrophoneEnabled) await enableLiveKitMicrophone(lp, !mic.muted);
    applyGate();
    refreshLocal();
    pushMeta();
  }, [refreshLocal, pushMeta, applyGate]);

  /** Push to talk / input sensitivity: let the mic through or hold it back, under mute. */
  const setTransmitGate = useCallback((open: boolean) => {
    if (gateOpenRef.current === open) return;
    gateOpenRef.current = open;
    applyGate();
  }, [applyGate]);

  const toggleVideo = useCallback(async () => {
    const room = roomRef.current;
    if (!room) return;
    await room.localParticipant.setCameraEnabled(!room.localParticipant.isCameraEnabled);
    refreshLocal();
    pushMeta();
  }, [refreshLocal, pushMeta]);

  const toggleScreenShare = useCallback(
    async (opts?: { presetId?: ScreenSharePresetId; wantAudio?: boolean }) => {
      const room = roomRef.current;
      if (!room) return;
      const enabling = !room.localParticipant.isScreenShareEnabled;
      const screenOpts = liveKitScreenShareOptions(opts);
      await room.localParticipant.setScreenShareEnabled(
        enabling,
        enabling ? screenOpts.capture : undefined,
        enabling ? screenOpts.publish : undefined,
      );
      refreshLocal();
      pushMeta();
    },
    [refreshLocal, pushMeta]
  );

  // Tear down on unmount.
  useEffect(() => {
    return () => {
      void roomRef.current?.disconnect();
      roomRef.current = null;
      e2eeWorkerRef.current?.terminate();
      e2eeWorkerRef.current = null;
    };
  }, []);

  // Gateway-driven callbacks: LiveKit does its own media signaling, so roster/peer
  // signal are no-ops. VoiceState + VoiceKey drive the E2EE key gossip.
  const onRoster = useCallback((_cid: string, _peers: VoicePeer[]) => {}, []);
  const onPeerSignal = useCallback(
    async (_sig: { from: string; kind: string; payload: string }) => {},
    []
  );
  // When someone joins our active call, push them our room key so they can converge
  // (they also announce theirs; everyone uses the smallest-id key — see onVoiceKey).
  const onVoiceState = useCallback(
    (s: {
      channel_id: string;
      user_id: string;
      user: PublicUser;
      joined: boolean;
      muted: boolean;
      video: boolean;
      screen: boolean;
      deafened?: boolean;
    }) => {
      if (s.channel_id !== channelRef.current) return;
      if (s.joined) {
        voiceUsersRef.current.set(s.user_id, s.user);
        voiceDeafRef.current.set(s.user_id, s.deafened ?? false);
      } else {
        voiceUsersRef.current.delete(s.user_id);
        voiceDeafRef.current.delete(s.user_id);
      }
      refresh();

      if (!E2EE_ENABLED || !s.joined) return;
      if (s.user_id === cbRef.current.currentUserId) return;
      ensureMyVoiceKey(s.channel_id);
      void distributeMyVoiceKey(s.channel_id, [s.user_id]);
    },
    [ensureMyVoiceKey, distributeMyVoiceKey, refresh]
  );

  // A peer announced THEIR OWN key. Authenticate the claimed source against the
  // server-stamped sender, record it, then re-key the FrameCryptor to the smallest-id
  // key we now hold. If our own key wins, reply so the (higher-id) sender learns it.
  const onVoiceKey = useCallback(
    async (channelId: string, fromUserId: string, envelope: string) => {
      if (!E2EE_ENABLED || channelId !== channelRef.current) return;
      const plain = await decryptFrom(fromUserId, envelope);
      if (!plain) return;
      const parsed = decodeVoiceEnvelope(plain);
      if (!parsed) return;
      // The envelope's claimed source MUST be the authenticated sender. Otherwise a
      // participant could announce sourceId="000…" (lexicographically smallest) to make
      // everyone converge onto a key they alone control — a full E2EE hijack.
      if (parsed.sourceId !== fromUserId) return;
      let collected = peerVoiceKeysRef.current.get(channelId);
      if (!collected) {
        collected = new Map();
        peerVoiceKeysRef.current.set(channelId, collected);
      }
      collected.set(fromUserId, parsed.key);
      await applyCanonicalKey(channelId);
      if (shouldReplyWithOurs(cbRef.current.currentUserId, fromUserId)) {
        void distributeMyVoiceKey(channelId, [fromUserId]);
      }
    },
    [applyCanonicalKey, distributeMyVoiceKey]
  );

  // No RTCPeerConnections in SFU mode → empty quality (LiveKit surfaces its own).
  const quality = usePeerQuality(
    useCallback(() => new Map<string, RTCPeerConnection>(), []),
    []
  );

  return {
    callState,
    channelId,
    localStream,
    remoteStreams,
    remoteVideoTracks,
    participants: [...participants.values()],
    self,
    quality,
    joinVoice,
    hangUp,
    toggleAudio,
    toggleDeafen,
    setTransmitGate,
    toggleVideo,
    toggleScreenShare,
    onRoster,
    onPeerSignal,
    onVoiceState,
    onVoiceKey,
  };
}
