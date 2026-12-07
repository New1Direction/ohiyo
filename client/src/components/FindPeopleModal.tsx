import { useEffect, useState } from "react";
import { api, type FriendItem, type FriendshipStatus, type PublicUser } from "../api";
import { ModalShell } from "./ModalShell";
import { AvatarMark } from "./BirdMark";

type Props = {
  token: string;
  onOpenDm: (user: PublicUser) => void | Promise<void>;
  onCreateGroupDm?: (recipientIds: string[], name?: string) => void | Promise<void>;
  onClose: () => void;
};

/** Search people by name and start a 1:1 or group DM. */
export function FindPeopleModal({ token, onOpenDm, onCreateGroupDm, onClose }: Props) {
  const [mode, setMode] = useState<"dm" | "group">("dm");
  const [selectedUsers, setSelectedUsers] = useState<PublicUser[]>([]);
  const [groupName, setGroupName] = useState("");
  const [creatingGroup, setCreatingGroup] = useState(false);
  const [q, setQ] = useState("");
  const [results, setResults] = useState<PublicUser[]>([]);
  const [loading, setLoading] = useState(false);
  const [friends, setFriends] = useState<FriendItem[]>([]);
  const [friendsLoading, setFriendsLoading] = useState(true);
  const [relations, setRelations] = useState<Record<string, FriendshipStatus>>({});
  const [error, setError] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    setFriendsLoading(true);
    setError(null);
    api
      .listFriends(token)
      .then((items) => {
        if (!alive) return;
        setFriends(items);
        setRelations(Object.fromEntries(items.map((it) => [it.user.id, it.status === "accepted" ? "friends" : it.direction === "incoming" ? "pending_incoming" : "pending_outgoing"])));
      })
      .catch(() => {
        if (!alive) return;
        setFriends([]);
        setError("Friends could not load. Check your connection and try again.");
      })
      .finally(() => alive && setFriendsLoading(false));
    return () => {
      alive = false;
    };
  }, [token]);

  // Debounced search.
  useEffect(() => {
    const term = q.trim();
    if (!term) {
      setResults([]);
      setLoading(false);
      setError(null);
      return;
    }
    let alive = true;
    setLoading(true);
    setError(null);
    const id = setTimeout(() => {
      api
        .searchUsers(token, term)
        .then((r) => alive && setResults(r))
        .catch(() => {
          if (!alive) return;
          setResults([]);
          setError("People search could not load. Check your connection and try again.");
        })
        .finally(() => alive && setLoading(false));
    }, 220);
    return () => {
      alive = false;
      clearTimeout(id);
    };
  }, [q, token]);

  async function start(user: PublicUser) {
    setBusyId(user.id);
    try {
      await onOpenDm(user);
    } catch {
      setError("Could not open that chat. Try again.");
      setBusyId(null);
    }
  }

  function toggleGroupMember(user: PublicUser) {
    setError(null);
    setSelectedUsers((prev) =>
      prev.some((u) => u.id === user.id) ? prev.filter((u) => u.id !== user.id) : [...prev, user]
    );
  }

  async function createGroup() {
    if (!onCreateGroupDm || selectedUsers.length < 2 || creatingGroup) return;
    setCreatingGroup(true);
    setError(null);
    try {
      await onCreateGroupDm(
        selectedUsers.map((u) => u.id),
        groupName.trim() || undefined
      );
    } catch {
      setError("Could not create group chat. Try again.");
      setCreatingGroup(false);
    }
  }

  async function friendAction(user: PublicUser, action: "add" | "accept" | "remove") {
    setBusyId(user.id);
    try {
      if (action === "add") {
        const rel = await api.sendFriendRequest(token, user.id);
        setRelations((prev) => ({ ...prev, [user.id]: rel.status }));
      } else if (action === "accept") {
        const rel = await api.acceptFriendRequest(token, user.id);
        setRelations((prev) => ({ ...prev, [user.id]: rel.status }));
      } else {
        await api.deleteFriendship(token, user.id);
        setRelations((prev) => ({ ...prev, [user.id]: "none" }));
      }
      setFriends(await api.listFriends(token));
    } catch {
      setError("Could not update that friend request. Try again.");
    } finally {
      setBusyId(null);
    }
  }

  const term = q.trim();
  const selectedIds = new Set(selectedUsers.map((u) => u.id));

  return (
    <ModalShell onClose={onClose} labelledBy="kc-find-title" maxWidthClass="max-w-md">
      <div className="kc-polish-hero">
        <div className="kc-polish-kicker">People / DMs</div>
        <h2
          id="kc-find-title"
          className="kc-polish-title"
          style={{ fontSize: "var(--text-2xl)" }}
        >
          {mode === "group" ? "New group chat" : "Find people"}
        </h2>
        <p className="kc-polish-copy mt-1 text-sm">
          {mode === "group"
            ? "Pick two or more people to start a group conversation."
            : "Search by name, send a friend request, or start a private DM."}
        </p>
        {onCreateGroupDm && (
          <div className="mt-3 flex gap-1.5" role="tablist" aria-label="Conversation type">
            <button
              type="button"
              role="tab"
              aria-selected={mode === "dm"}
              onClick={() => { setMode("dm"); setError(null); }}
              className={`kc-interactive kc-polish-button ${mode === "dm" ? "kc-polish-button--primary" : ""} rounded-full px-3 py-1 text-xs font-semibold`}
              style={{ color: mode === "dm" ? "#071119" : "var(--text-secondary)" }}
            >
              Direct message
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={mode === "group"}
              onClick={() => { setMode("group"); setError(null); }}
              className={`kc-interactive kc-polish-button ${mode === "group" ? "kc-polish-button--primary" : ""} rounded-full px-3 py-1 text-xs font-semibold`}
              style={{ color: mode === "group" ? "#071119" : "var(--text-secondary)" }}
            >
              New group chat
            </button>
          </div>
        )}
      </div>

      {mode === "group" && (
        <div className="mt-3 flex flex-col gap-2">
          <input
            value={groupName}
            onChange={(e) => setGroupName(e.target.value)}
            maxLength={64}
            placeholder="Group name (optional)…"
            aria-label="Group name"
            className="kc-field w-full px-3.5 py-2.5 text-sm outline-none"
          />
          {selectedUsers.length > 0 && (
            <div className="flex flex-wrap gap-1.5">
              {selectedUsers.map((u) => (
                <button
                  key={u.id}
                  type="button"
                  onClick={() => toggleGroupMember(u)}
                  className="kc-interactive rounded-full px-2.5 py-0.5 text-xs font-semibold"
                  style={{ background: "var(--bg-hover)", color: "var(--text-primary)" }}
                >
                  @{u.username} ×
                </button>
              ))}
            </div>
          )}
        </div>
      )}

      <input
        value={q}
        onChange={(e) => setQ(e.target.value)}
        placeholder="Search by username or name…"
        aria-label="Search people"
        autoComplete="off"
        className="kc-field mt-4 w-full px-3.5 py-3 text-sm outline-none"
      />

      <div className="mt-3" style={{ minHeight: 120, maxHeight: 320, overflowY: "auto" }}>
        {loading ? (
          <div className="flex flex-col gap-2">
            {[0, 1, 2].map((i) => (
              <div key={i} className="kc-skeleton" style={{ height: 52 }} />
            ))}
          </div>
        ) : error ? (
          <EmptyHint text={error} danger />
        ) : !term ? (
          <FriendsHome
            items={friends}
            loading={friendsLoading}
            busyId={busyId}
            groupMode={mode === "group"}
            selectedIds={selectedIds}
            onToggleSelect={toggleGroupMember}
            onMessage={start}
            onFriendAction={friendAction}
          />
        ) : results.length === 0 ? (
          <EmptyHint text={`No one matches "${term}" yet.`} />
        ) : (
          <div className="flex flex-col gap-1">
            {results.map((u) => (
              <PersonRow
                key={u.id}
                user={u}
                busy={busyId === u.id}
                relation={relations[u.id] ?? "none"}
                groupMode={mode === "group"}
                selected={selectedIds.has(u.id)}
                onToggleSelect={() => toggleGroupMember(u)}
                onMessage={() => start(u)}
                onFriendAction={(action) => friendAction(u, action)}
              />
            ))}
          </div>
        )}
      </div>

      {mode === "group" && onCreateGroupDm && (
        <div className="mt-3 flex items-center justify-between gap-2 pt-2" style={{ borderTop: "1px solid var(--border-subtle)" }}>
          <span className="text-xs" style={{ color: "var(--text-muted)" }}>
            {selectedUsers.length < 2
              ? `Pick ${2 - selectedUsers.length} more ${2 - selectedUsers.length === 1 ? "person" : "people"}`
              : `${selectedUsers.length} people selected`}
          </span>
          <button
            type="button"
            disabled={selectedUsers.length < 2 || creatingGroup}
            onClick={createGroup}
            className="kc-cta rounded-xl px-4 py-2 text-xs font-bold"
            style={{ opacity: selectedUsers.length >= 2 && !creatingGroup ? 1 : 0.5 }}
          >
            {creatingGroup ? "Creating…" : "Create group chat"}
          </button>
        </div>
      )}
    </ModalShell>
  );
}

function FriendsHome({
  items,
  loading,
  busyId,
  groupMode,
  selectedIds,
  onToggleSelect,
  onMessage,
  onFriendAction,
}: {
  items: FriendItem[];
  loading: boolean;
  busyId: string | null;
  groupMode: boolean;
  selectedIds: Set<string>;
  onToggleSelect: (user: PublicUser) => void;
  onMessage: (user: PublicUser) => void;
  onFriendAction: (user: PublicUser, action: "add" | "accept" | "remove") => void;
}) {
  if (loading) return <EmptyHint text="Loading friends…" />;
  if (items.length === 0) return <EmptyHint text="Type a name to find people." />;
  const incoming = items.filter((it) => it.status === "pending" && it.direction === "incoming");
  const outgoing = items.filter((it) => it.status === "pending" && it.direction === "outgoing");
  const accepted = items.filter((it) => it.status === "accepted");
  return (
    <div className="flex flex-col gap-3">
      {!groupMode && incoming.length > 0 && <Section title="Friend requests" items={incoming} busyId={busyId} groupMode={groupMode} selectedIds={selectedIds} onToggleSelect={onToggleSelect} onMessage={onMessage} onFriendAction={onFriendAction} />}
      {accepted.length > 0 && <Section title="Friends" items={accepted} busyId={busyId} groupMode={groupMode} selectedIds={selectedIds} onToggleSelect={onToggleSelect} onMessage={onMessage} onFriendAction={onFriendAction} />}
      {!groupMode && outgoing.length > 0 && <Section title="Sent" items={outgoing} busyId={busyId} groupMode={groupMode} selectedIds={selectedIds} onToggleSelect={onToggleSelect} onMessage={onMessage} onFriendAction={onFriendAction} />}
    </div>
  );
}

function Section({
  title,
  items,
  busyId,
  groupMode,
  selectedIds,
  onToggleSelect,
  onMessage,
  onFriendAction,
}: {
  title: string;
  items: FriendItem[];
  busyId: string | null;
  groupMode: boolean;
  selectedIds: Set<string>;
  onToggleSelect: (user: PublicUser) => void;
  onMessage: (user: PublicUser) => void;
  onFriendAction: (user: PublicUser, action: "add" | "accept" | "remove") => void;
}) {
  return (
    <div>
      <div className="mb-1 px-1 text-[10px] font-bold uppercase tracking-wide" style={{ color: "var(--text-muted)" }}>{title}</div>
      <div className="flex flex-col gap-1">
        {items.map((it) => (
          <PersonRow
            key={it.user.id}
            user={it.user}
            busy={busyId === it.user.id}
            relation={it.status === "accepted" ? "friends" : it.direction === "incoming" ? "pending_incoming" : "pending_outgoing"}
            groupMode={groupMode}
            selected={selectedIds.has(it.user.id)}
            onToggleSelect={() => onToggleSelect(it.user)}
            onMessage={() => onMessage(it.user)}
            onFriendAction={(action) => onFriendAction(it.user, action)}
          />
        ))}
      </div>
    </div>
  );
}

function PersonRow({
  user,
  busy,
  relation,
  groupMode,
  selected,
  onToggleSelect,
  onMessage,
  onFriendAction,
}: {
  user: PublicUser;
  busy: boolean;
  relation: FriendshipStatus;
  groupMode?: boolean;
  selected?: boolean;
  onToggleSelect?: () => void;
  onMessage: () => void;
  onFriendAction: (action: "add" | "accept" | "remove") => void;
}) {
  return (
    <div className="kc-polish-row flex items-center gap-3 px-2.5 py-2">
      <div
        className="kc-polish-avatar flex h-9 w-9 flex-shrink-0 items-center justify-center rounded-full text-sm font-bold"
        style={{
          color: "#fff",
          backgroundImage: user.avatar_url ? `url(${user.avatar_url})` : undefined,
          backgroundSize: "cover", backgroundPosition: "center",
        }}
      >
        {!user.avatar_url && <AvatarMark />}
      </div>
      <div className="min-w-0 flex-1">
        <div className="truncate text-sm font-semibold" style={{ color: "var(--text-primary)" }}>{user.display_name}</div>
        <div className="truncate text-xs" style={{ color: "var(--text-muted)" }}>@{user.username}</div>
      </div>
      <div className="flex flex-shrink-0 items-center gap-1">
        {groupMode ? (
          <MiniButton
            busy={false}
            label={selected ? "Added ✓" : "Select"}
            ariaLabel={`${selected ? "Remove" : "Select"} @${user.username} for group chat`}
            onClick={() => onToggleSelect?.()}
            primary={!!selected}
          />
        ) : relation === "pending_incoming" ? (
          <>
            <MiniButton busy={busy} label="Accept" ariaLabel={`Accept friend request from @${user.username}`} onClick={() => onFriendAction("accept")} primary />
            <MiniButton busy={busy} label="Decline" ariaLabel={`Decline friend request from @${user.username}`} onClick={() => onFriendAction("remove")} />
          </>
        ) : relation === "pending_outgoing" ? (
          <MiniButton busy={busy} label="Sent" ariaLabel={`Cancel friend request to @${user.username}`} onClick={() => onFriendAction("remove")} />
        ) : relation === "friends" ? (
          <MiniButton busy={busy} label="Message" ariaLabel={`Message @${user.username}`} onClick={onMessage} primary />
        ) : (
          <MiniButton busy={busy} label="Add" ariaLabel={`Add @${user.username} as friend`} onClick={() => onFriendAction("add")} primary />
        )}
        {!groupMode && relation !== "friends" && <MiniButton busy={busy} label="Message" ariaLabel={`Message @${user.username}`} onClick={onMessage} />}
      </div>
    </div>
  );
}

function MiniButton({ label, ariaLabel, busy, primary = false, onClick }: { label: string; ariaLabel?: string; busy: boolean; primary?: boolean; onClick: () => void }) {
  return (
    <button
      type="button"
      disabled={busy}
      aria-label={ariaLabel ?? label}
      onClick={onClick}
      className={`kc-interactive kc-polish-button ${primary ? "kc-polish-button--primary" : ""} rounded-full px-2.5 py-1 text-xs font-semibold`}
      style={{ cursor: busy ? "default" : "pointer", color: primary ? "#071119" : "var(--text-secondary)" }}
    >
      {busy ? "…" : label}
    </button>
  );
}

function EmptyHint({ text, danger = false }: { text: string; danger?: boolean }) {
  return (
    <div
      className="kc-polish-empty flex h-full items-center justify-center text-center text-sm"
      role={danger ? "alert" : undefined}
      style={{ color: danger ? "var(--danger)" : "var(--text-muted)", minHeight: 100 }}
    >
      {text}
    </div>
  );
}
