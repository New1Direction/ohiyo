// Cloudflare Worker cron monitor for Ohiyo public endpoints.
// Replaces high-frequency GitHub Actions polling with a zero-cost CF Worker cron.

async function checkEndpoint(url, expectedSubstring) {
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 8000);
  try {
    const res = await fetch(url, {
      method: "GET",
      signal: controller.signal,
      headers: { "user-agent": "ohiyo-cf-monitor/1.0" },
    });
    const text = await res.text();
    if (!res.ok) {
      return { ok: false, url, reason: `HTTP ${res.status}` };
    }
    if (expectedSubstring && !text.includes(expectedSubstring)) {
      return { ok: false, url, reason: `missing expected marker "${expectedSubstring}"` };
    }
    return { ok: true, url };
  } catch (err) {
    return { ok: false, url, reason: err instanceof Error ? err.message : String(err) };
  } finally {
    clearTimeout(timeout);
  }
}

async function sendAlert(webhookUrl, failures) {
  if (!webhookUrl) return;
  const summary = failures.map((f) => `- ${f.url}: ${f.reason}`).join("\n");
  await fetch(webhookUrl, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      text: `Ohiyo reliability check failed:\n${summary}`,
      content: `Ohiyo reliability check failed:\n${summary}`,
    }),
  });
}

export async function runChecks(env) {
  const apiBase = (env.API_URL || "https://api.ohiyo.gg").replace(/\/+$/, "");
  const appBase = (env.APP_URL || "https://app.ohiyo.gg").replace(/\/+$/, "");
  const landingBase = (env.LANDING_URL || "https://ohiyo.gg").replace(/\/+$/, "");

  const results = await Promise.all([
    checkEndpoint(`${apiBase}/healthz`, "ok"),
    checkEndpoint(`${apiBase}/api/v1/reliability/status`, "\"ok\":true"),
    checkEndpoint(appBase, "root"),
    checkEndpoint(landingBase, "Ohiyo"),
  ]);

  const failures = results.filter((r) => !r.ok);
  if (failures.length > 0) {
    await sendAlert(env.ALERT_WEBHOOK_URL, failures);
  }
  return { ok: failures.length === 0, results };
}

export default {
  async scheduled(_event, env, ctx) {
    ctx.waitUntil(runChecks(env));
  },
  async fetch(_request, env) {
    const report = await runChecks(env);
    return new Response(JSON.stringify(report, null, 2), {
      status: report.ok ? 200 : 503,
      headers: { "content-type": "application/json", "cache-control": "no-store" },
    });
  },
};
