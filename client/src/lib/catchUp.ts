import type { Message } from "../api";

/** The chat's messages that came in live since a load of it began: on screen now, but not then
 *  (`had`), and not in the page it brought. The server read that page before they were sent,
 *  so they go after it; without them it would take them off the screen as it lands. */
export function arrivedSince(
  channelId: string,
  current: readonly Message[],
  had: ReadonlySet<string>,
  page: readonly Message[],
): Message[] {
  const loaded = new Set(page.map((m) => m.id));
  // Older than the page isn't new: it's history a jump loaded meanwhile.
  const newest = Math.max(0, ...page.map((m) => m.created_at));
  return current.filter(
    (m) => m.channel_id === channelId && !m._state && !had.has(m.id) && !loaded.has(m.id) && m.created_at >= newest,
  );
}

/** The open chat after catching up on what happened while this device was cut off (a
 *  reconnect, or a connection that fell behind). The server's latest page is the truth
 *  for the span it covers: new messages appear, edits show, deletions go. Anything older
 *  already on screen stays, so does anything that came in since the catch-up began (`had` is
 *  what was on screen then), and unsent messages stay at the end. */
export function catchUpMessages(
  channelId: string,
  current: readonly Message[],
  latest: readonly Message[],
  unsent: readonly Message[],
  had: ReadonlySet<string>,
): Message[] {
  const arrived = arrivedSince(channelId, current, had, latest);
  if (latest.length === 0) return [...arrived, ...unsent];
  const oldest = Math.min(...latest.map((m) => m.created_at));
  const unsentIds = new Set(unsent.map((m) => m.id));
  const older = current.filter((m) => !m._state && !unsentIds.has(m.id) && m.created_at < oldest);
  return [...older, ...latest, ...arrived, ...unsent];
}
