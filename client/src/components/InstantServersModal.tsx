import { useCallback, useEffect, useMemo, useState, type FormEvent } from "react";
import { api, type HostedInstance, type SelfHostGuide } from "../api";
import { openPaymentPage } from "../lib/desktop";
import { planFor, readinessFrom, type Plan, type Readiness } from "../lib/instantServers";
import { ModalShell } from "./ModalShell";
import { Icon } from "./Icon";

type Props = {
  token: string;
  onAddHome: (url: string) => void;
  onToast: (message: string, tone?: "success" | "error" | "info") => void;
  onClose: () => void;
};

const STATUS_COPY: Record<HostedInstance["status"], string> = {
  requested: "Queued",
  provisioning: "Building",
  healthy: "Awake",
  sleeping: "Sleeping",
  waking: "Waking",
  failed: "Failed",
  suspended: "Suspended",
};

function statusTone(status: HostedInstance["status"]) {
  if (status === "healthy") return "var(--green)";
  if (status === "sleeping" || status === "waking" || status === "provisioning") return "var(--warning)";
  if (status === "failed" || status === "suspended") return "var(--danger)";
  return "var(--text-muted)";
}

const chip = { background: "var(--bg-input)", color: "var(--text-secondary)", border: "none" } as const;

function PlanBadge({ plan }: { plan: Plan }) {
  const paid = plan.kind === "paid" || plan.kind === "comped";
  return (
    <span
      className="rounded-full px-2 py-0.5 text-[11px] font-bold uppercase"
      style={{ background: paid ? "color-mix(in oklch, var(--accent) 18%, var(--bg-input))" : "var(--bg-input)", color: paid ? "var(--accent)" : "var(--text-muted)" }}
    >
      {plan.badge}
    </span>
  );
}

function downloadJson(filename: string, value: unknown) {
  const blob = new Blob([JSON.stringify(value, null, 2)], { type: "application/json" });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  URL.revokeObjectURL(url);
}

export function InstantServersModal({ token, onAddHome, onToast, onClose }: Props) {
  const [instances, setInstances] = useState<HostedInstance[]>([]);
  const [name, setName] = useState("My private community");
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [guide, setGuide] = useState<{ name: string; guide: SelfHostGuide } | null>(null);
  const [readiness, setReadiness] = useState<Readiness>(() => readinessFrom(null));

  const freeCount = useMemo(() => instances.filter((i) => i.tier === "free" && i.status !== "failed").length, [instances]);

  const refresh = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      setInstances(await api.listInstances(token));
    } catch (err) {
      setError(err instanceof Error ? err.message : "Could not load Instant Servers.");
    } finally {
      setLoading(false);
    }
  }, [token]);

  useEffect(() => { void refresh(); }, [refresh]);

  useEffect(() => {
    let live = true;
    api.instantServersAvailable(token).then((body) => { if (live) setReadiness(readinessFrom(body)); }).catch(() => {});
    return () => { live = false; };
  }, [token]);

  // Checkout and the billing portal happen in a browser; coming back to this window is
  // when a paid plan may have changed.
  useEffect(() => {
    const onFocus = () => { if (document.visibilityState === "visible") void api.listInstances(token).then(setInstances).catch(() => {}); };
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onFocus);
    return () => {
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onFocus);
    };
  }, [token]);

  async function run<T>(key: string, fn: () => Promise<T>, after?: (value: T) => void) {
    setBusy(key);
    setError(null);
    try {
      const value = await fn();
      after?.(value);
      await refresh();
    } catch (err) {
      const message = err instanceof Error ? err.message : "Action failed.";
      setError(message);
      onToast(message, "error");
    } finally {
      setBusy(null);
    }
  }

  async function create(e: FormEvent) {
    e.preventDefault();
    if (readiness.provisioner === "off") return;
    const trimmed = name.trim();
    if (!trimmed) return;
    await run("create", () => api.createInstance(trimmed, token), (inst) => {
      onToast(`${inst.name} is being provisioned.`, "success");
      setName("");
    });
  }

  async function exportPack(inst: HostedInstance) {
    await run(`export:${inst.id}`, () => api.getInstanceExport(inst.id, token), (pack) => {
      downloadJson(`ohiyo-${inst.subdomain}-ownership-pack.json`, pack);
      onToast("Ownership pack downloaded.", "success");
    });
  }

  async function showGraduate(inst: HostedInstance) {
    await run(`graduate:${inst.id}`, () => api.getGraduateGuide(inst.id, token), (g) => setGuide({ name: inst.name, guide: g }));
  }

  async function upgrade(inst: HostedInstance) {
    await run(`upgrade:${inst.id}`, () => api.startPaidPlanCheckout(inst.id, token), (checkout) => {
      onToast("Opening secure checkout…", "info");
      void openPaymentPage(checkout.checkout_url);
    });
  }

  async function manageBilling(inst: HostedInstance) {
    await run(`portal:${inst.id}`, () => api.openBillingPortal(token), (portal) => {
      void openPaymentPage(portal.url);
    });
  }

  async function cancelPlan(inst: HostedInstance) {
    if (!confirm(`Cancel the paid plan for ${inst.name}? It stays paid until the end of this period, then moves to the free plan. The server and its data stay.`)) return;
    await run(`cancel:${inst.id}`, () => api.cancelPaidPlan(inst.id, token), () => onToast("Paid plan will end at the end of this period.", "success"));
  }

  function remove(inst: HostedInstance, plan: Plan) {
    const paidNote = plan.action === "manage" ? " Its subscription ends right away, and the rest of this period isn't refunded." : "";
    if (confirm(`Delete ${inst.name}?${paidNote} Export first if you need it.`)) {
      void run(`delete:${inst.id}`, () => api.deleteInstance(inst.id, token), () => onToast("Instant Server deleted.", "success"));
    }
  }

  const price = readiness.paid.priceLabel ?? "a monthly fee";

  return (
    <ModalShell onClose={onClose} labelledBy="kc-instant-title" maxWidthClass="max-w-4xl">
      <div className="flex flex-col gap-5">
        <div className="flex flex-col gap-2 sm:flex-row sm:items-start sm:justify-between">
          <div>
            <p className="text-xs font-bold uppercase tracking-[0.18em]" style={{ color: "var(--accent)" }}>Instant Servers</p>
            <h2 id="kc-instant-title" style={{ fontFamily: "var(--font-display)", fontWeight: 850, fontSize: "var(--text-2xl)", color: "var(--text-primary)" }}>
              Managed homes you can leave anytime
            </h2>
            <p className="mt-2 max-w-2xl text-sm leading-6" style={{ color: "var(--text-muted)" }}>
              Free servers can be put to sleep, up to 3 per account. The paid plan ({price} per community) keeps one server running: Ohiyo never puts it to sleep, and it doesn't count toward your free servers. Export and self-hosting stay free on either plan. Billing sees server and plan details only, never messages or keys.
            </p>
          </div>
          <button type="button" onClick={refresh} className="kc-interactive rounded-full px-3 py-2 text-sm font-semibold" style={{ background: "var(--bg-input)", color: "var(--text-secondary)", border: "none" }}>
            Refresh
          </button>
        </div>

        {readiness.provisioner === "off" && (
          <div role="status" className="rounded-2xl px-3 py-2 text-sm leading-6" style={{ background: "var(--bg-channel)", border: "1px solid var(--bg-hover)", color: "var(--text-muted)" }}>
            <b style={{ color: "var(--text-secondary)" }}>Instant Server hosting is not enabled on this server yet.</b> You can still manage self-hosted homes or export an existing server template.
          </div>
        )}
        {readiness.provisioner === "simulated" && (
          <div role="status" className="rounded-2xl px-3 py-2 text-sm leading-6" style={{ background: "color-mix(in oklch, var(--warning) 14%, var(--bg-channel))", border: "1px solid color-mix(in oklch, var(--warning) 45%, transparent)", color: "var(--text-primary)" }}>
            <b>Development server.</b> Servers here are simulated: no machine really runs, so nothing on this home is kept on, paid plan or not.
          </div>
        )}
        {!readiness.paid.available && readiness.provisioner !== "unknown" && (
          <div className="rounded-2xl px-3 py-2 text-sm leading-6" style={{ background: "var(--bg-channel)", border: "1px solid var(--bg-hover)", color: "var(--text-muted)" }}>
            <b style={{ color: "var(--text-secondary)" }}>Paid plan unavailable.</b> {readiness.paid.reason}
          </div>
        )}

        <form onSubmit={create} className="rounded-3xl p-4" style={{ background: "linear-gradient(145deg, color-mix(in oklch, var(--accent) 7%, var(--bg-elevated)), var(--bg-elevated))", border: "1px solid color-mix(in oklch, var(--accent) 18%, var(--border-subtle))" }}>
          <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
            <div>
              <div className="text-sm font-bold" style={{ color: "var(--text-primary)" }}>Create managed server</div>
              <p className="mt-0.5 text-xs" style={{ color: "var(--text-muted)" }}>Your first home gets a private <code className="rounded px-1" style={{ background: "var(--bg-input)" }}>*.ohiyo.gg</code> URL.</p>
            </div>
            <span className="rounded-full px-2.5 py-1 text-[11px] font-bold" style={{ background: "color-mix(in oklch, var(--bg-input) 84%, transparent)", color: freeCount >= 3 ? "var(--danger)" : "var(--text-muted)" }}>{freeCount}/3 free used</span>
          </div>
          <div className="grid gap-2 sm:grid-cols-[minmax(0,1fr)_auto] sm:items-center">
            <label className="sr-only" htmlFor="instant-server-name">Community name</label>
            <input
              id="instant-server-name"
              value={name}
              onChange={(e) => setName(e.target.value)}
              maxLength={64}
              disabled={readiness.provisioner === "off"}
              placeholder="Community name"
              className="kc-field min-h-12 px-3.5 py-3 text-sm outline-none"
            />
            <button type="submit" disabled={readiness.provisioner === "off" || !name.trim() || busy === "create"} className="kc-cta inline-flex min-h-12 items-center justify-center gap-2 rounded-2xl px-5 py-3 text-sm font-bold shadow-lg sm:min-w-[190px]" style={{ opacity: readiness.provisioner !== "off" && name.trim() && busy !== "create" ? 1 : 0.58 }}>
              {busy === "create" && <span className="h-2 w-2 rounded-full" style={{ background: "currentColor", animation: "kc-pulse-dot 900ms ease-in-out infinite" }} />}
              {busy === "create" ? "Creating home…" : "Create free server →"}
            </button>
          </div>
        </form>

        {error && <div role="alert" className="rounded-2xl px-3 py-2 text-sm" style={{ background: "color-mix(in oklch, var(--danger) 12%, var(--bg-elevated))", color: "var(--danger)" }}>{error}</div>}

        {loading ? (
          <div className="rounded-3xl p-5 text-sm" style={{ background: "var(--bg-elevated)", color: "var(--text-muted)" }}>Loading Instant Servers…</div>
        ) : instances.length === 0 ? (
          <div className="rounded-3xl p-5 text-sm leading-6" style={{ background: "var(--bg-elevated)", color: "var(--text-muted)" }}>
            No managed homes yet. Create one above; it gets a <code className="rounded px-1" style={{ background: "var(--bg-input)" }}>*.ohiyo.gg</code> URL and remains exportable even on the free tier.
          </div>
        ) : (
          <div className="grid gap-3">
            {instances.map((inst) => {
              const plan = planFor(inst, readiness);
              return (
              <div key={inst.id} className="rounded-3xl p-4" style={{ background: "var(--bg-elevated)", border: "1px solid var(--border-subtle)" }}>
                <div className="flex flex-col gap-3 lg:flex-row lg:items-start lg:justify-between">
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <h3 className="truncate text-base font-bold" style={{ color: "var(--text-primary)" }}>{inst.name}</h3>
                      <span className="rounded-full px-2 py-0.5 text-[11px] font-bold" style={{ background: "color-mix(in oklch, var(--bg-input) 76%, transparent)", color: statusTone(inst.status) }}>{STATUS_COPY[inst.status]}</span>
                      <PlanBadge plan={plan} />
                    </div>
                    <p className="mt-1 truncate text-sm" style={{ color: "var(--text-muted)" }}>{inst.public_url ?? `${inst.subdomain}.ohiyo.gg`}</p>
                    {inst.error && <p className="mt-1 text-xs" style={{ color: "var(--danger)" }}>{inst.error}</p>}
                    {"note" in plan && plan.note && (
                      <p className="mt-1 text-xs" style={{ color: inst.billing?.status === "past_due" ? "var(--danger)" : "var(--text-muted)" }}>{plan.note}</p>
                    )}
                  </div>
                  <div className="flex flex-wrap gap-2 lg:justify-end">
                    {inst.public_url && (
                      <button type="button" onClick={() => onAddHome(inst.public_url!)} className="kc-cta rounded-full px-3 py-2 text-xs">Use in app</button>
                    )}
                    {inst.status === "sleeping" ? (
                      <button type="button" onClick={() => run(`wake:${inst.id}`, () => api.wakeInstance(inst.id, token), () => onToast("Server is awake.", "success"))} className="kc-interactive rounded-full px-3 py-2 text-xs font-semibold" style={{ background: "var(--bg-input)", color: "var(--text-secondary)", border: "none" }}>Wake</button>
                    ) : inst.tier !== "paid" && (
                      <button type="button" onClick={() => run(`sleep:${inst.id}`, () => api.sleepInstance(inst.id, token), () => onToast("Server is sleeping.", "success"))} className="kc-interactive rounded-full px-3 py-2 text-xs font-semibold" style={{ background: "var(--bg-input)", color: "var(--text-secondary)", border: "none" }}>Sleep</button>
                    )}
                    <button type="button" onClick={() => exportPack(inst)} className="kc-interactive rounded-full px-3 py-2 text-xs font-semibold" style={{ background: "var(--bg-input)", color: "var(--text-secondary)", border: "none" }}>Export</button>
                    <button type="button" onClick={() => showGraduate(inst)} className="kc-interactive rounded-full px-3 py-2 text-xs font-semibold" style={{ background: "var(--bg-input)", color: "var(--text-secondary)", border: "none" }}>Self-host</button>
                    {plan.action === "upgrade" && (
                      <button type="button" onClick={() => upgrade(inst)} disabled={busy === `upgrade:${inst.id}`} className="kc-cta rounded-full px-3 py-2 text-xs font-bold">{busy === `upgrade:${inst.id}` ? "Opening checkout…" : plan.label}</button>
                    )}
                    {plan.action === "unavailable" && (
                      <button type="button" disabled title={plan.reason} aria-label={`Paid plan unavailable: ${plan.reason}`} className="rounded-full px-3 py-2 text-xs font-semibold" style={{ ...chip, color: "var(--text-muted)", cursor: "not-allowed", opacity: 0.7 }}>Paid plan unavailable</button>
                    )}
                    {plan.action === "manage" && (
                      <>
                        <button type="button" onClick={() => manageBilling(inst)} disabled={busy === `portal:${inst.id}`} className="kc-interactive rounded-full px-3 py-2 text-xs font-semibold" style={{ ...chip, color: "var(--accent)" }}>Manage billing</button>
                        {plan.canCancel && (
                          <button type="button" onClick={() => cancelPlan(inst)} disabled={busy === `cancel:${inst.id}`} className="kc-interactive rounded-full px-3 py-2 text-xs font-semibold" style={chip}>Cancel plan</button>
                        )}
                      </>
                    )}
                    <button type="button" onClick={() => remove(inst, plan)} className="kc-interactive rounded-full px-3 py-2 text-xs font-semibold" style={{ ...chip, color: "var(--danger)" }}><Icon name="trash" size={13} /> Delete</button>
                  </div>
                </div>
              </div>
              );
            })}
          </div>
        )}

        {guide && (
          <div className="rounded-3xl p-4" style={{ background: "var(--bg-elevated)", border: "1px solid var(--border-subtle)" }}>
            <div className="flex items-start justify-between gap-3">
              <div>
                <h3 className="font-bold" style={{ color: "var(--text-primary)" }}>Graduate {guide.name} to self-host</h3>
                <p className="mt-1 text-sm" style={{ color: "var(--text-muted)" }}>{guide.guide.docker_image}</p>
              </div>
              <button type="button" onClick={() => setGuide(null)} className="kc-interactive rounded-full px-3 py-1 text-xs" style={{ background: "var(--bg-input)", color: "var(--text-muted)", border: "none" }}>Close</button>
            </div>
            {guide.guide.raw_data_export_url && (
              <div className="mt-3 rounded-2xl p-3 text-xs leading-5" style={{ background: "var(--bg-input)", color: "var(--text-muted)" }}>
                Raw Server Pack endpoint: <code style={{ color: "var(--text-primary)" }}>{guide.guide.raw_data_export_url}</code><br />
                Sign in on that home as the owner before downloading. It restores the database and files: messages sent with the lock on, and their files, stay ciphertext; server channels, and DM or group-DM messages sent with the lock off, and their files, are plain text.
              </div>
            )}
            <pre className="mt-3 overflow-x-auto rounded-2xl p-3 text-xs" style={{ background: "var(--bg-input)", color: "var(--text-primary)" }}>{guide.guide.one_liner}</pre>
            <ol className="mt-3 grid gap-1 pl-5 text-sm" style={{ color: "var(--text-muted)", listStyle: "decimal" }}>
              {guide.guide.steps.map((step) => <li key={step}>{step}</li>)}
            </ol>
          </div>
        )}
      </div>
    </ModalShell>
  );
}
