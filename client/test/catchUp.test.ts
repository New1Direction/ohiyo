// After this device was cut off (a reconnect, or a connection that fell behind), the open
// chat catches up from the server's latest page instead of missing what happened.
//   node --experimental-strip-types --test test/catchUp.test.ts

import { test } from "node:test";
import assert from "node:assert/strict";

import { arrivedSince, catchUpMessages } from "../src/lib/catchUp.ts";
import type { Message } from "../src/api.ts";

const msg = (id: string, at: number, content = id, extra: Partial<Message> = {}): Message =>
  ({ id, channel_id: "c", content, created_at: at, author: { id: "u", username: "u", display_name: "U", avatar_url: null }, ...extra }) as Message;
const ids = (list: Message[]) => list.map((m) => m.id);
/** Catch up with `before` on screen when it began, and `arrived` coming in live before the page. */
const catchUp = (before: Message[], latest: Message[], unsent: Message[], arrived: Message[] = []) =>
  catchUpMessages("c", [...before, ...arrived], latest, unsent, new Set(ids(before)));

test("a message sent while this device was cut off shows up", () => {
  const out = catchUp([msg("a", 1), msg("b", 2)], [msg("a", 1), msg("b", 2), msg("c", 3)], []);
  assert.deepEqual(ids(out), ["a", "b", "c"]);
});

test("an edit made meanwhile shows", () => {
  const out = catchUp([msg("a", 1, "before")], [msg("a", 1, "after")], []);
  assert.equal(out[0].content, "after");
});

test("a message deleted meanwhile goes", () => {
  const out = catchUp([msg("a", 1), msg("b", 2)], [msg("a", 1)], []);
  assert.deepEqual(ids(out), ["a"]);
});

test("older history already on screen stays", () => {
  const current = [msg("o1", 1), msg("o2", 2), msg("a", 5), msg("b", 6)];
  const out = catchUp(current, [msg("a", 5), msg("b", 6), msg("c", 7)], []);
  assert.deepEqual(ids(out), ["o1", "o2", "a", "b", "c"]);
});

test("unsent messages stay at the end, once", () => {
  const unsent = msg("temp-1", 9, "on its way", { _state: "pending" });
  const out = catchUp([msg("a", 1), unsent], [msg("a", 1), msg("b", 2)], [unsent]);
  assert.deepEqual(ids(out), ["a", "b", "temp-1"]);
});

test("a chat the server now has empty keeps only what is unsent", () => {
  const unsent = msg("temp-1", 9, "on its way", { _state: "failed" });
  const out = catchUp([msg("a", 1)], [], [unsent]);
  assert.deepEqual(ids(out), ["temp-1"]);
});

test("a message that arrives while catching up stays, whether or not the page has it", () => {
  const latest = [msg("a", 1), msg("b", 2)];
  assert.deepEqual(ids(catchUp([msg("a", 1)], latest, [], [msg("c", 3)])), ["a", "b", "c"]);
  assert.deepEqual(ids(catchUp([msg("a", 1)], latest, [], [msg("b", 2)])), ["a", "b"]);
  assert.deepEqual(ids(catchUp([], [], [], [msg("c", 3)])), ["c"], "even in a chat that was empty");
});

test("what arrived while a chat was opening goes after its page", () => {
  // Still on screen from before: the last chat's messages, and this one's from an earlier visit.
  const before = [msg("x", 9, "x", { channel_id: "other" }), msg("old", 1), msg("deleted", 2)];
  const page = [msg("old", 1), msg("b", 3)];
  const now = [...before, msg("b", 3), msg("c", 4), msg("y", 4, "y", { channel_id: "other" }), msg("temp-1", 5, "mine", { _state: "pending" })];
  assert.deepEqual(ids(arrivedSince("c", now, new Set(ids(before)), page)), ["c"]);
});

test("older history that a jump loads meanwhile isn't taken for new messages", () => {
  const latest = [msg("a", 5), msg("b", 6)];
  assert.deepEqual(ids(catchUp([msg("a", 5)], latest, [], [msg("o1", 1), msg("c", 7)])), ["o1", "a", "b", "c"]);
  assert.deepEqual(ids(arrivedSince("c", [msg("o1", 1), msg("c", 7)], new Set(), latest)), ["c"]);
});
