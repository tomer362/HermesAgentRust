"use strict";
(function () {
  const form = document.getElementById("login-form");
  const input = document.getElementById("login-token");
  const error = document.getElementById("login-error");
  if (!form || !input || !error) return;
  const params = new URLSearchParams(window.location.search);
  const next = params.get("next") || "/";
  const oidcLink = document.getElementById("oidc-login");
  if (oidcLink) {
    fetch("/api/auth/providers", { credentials: "same-origin" })
      .then((response) => (response.ok ? response.json() : { providers: [] }))
      .then((body) => {
        const providers = Array.isArray(body.providers) ? body.providers : [];
        if (providers.some((provider) => provider.name === "self-hosted")) {
          oidcLink.href = "/auth/login?provider=self-hosted" + (next ? "&next=" + encodeURIComponent(next) : "");
          oidcLink.classList.remove("hidden");
        }
      })
      .catch(() => {});
  }
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    error.classList.add("hidden");
    const token = input.value;
    if (!token) return;
    try {
      const response = await fetch("/auth/password-login", {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ provider: "session-token", password: token, next }),
      });
      if (!response.ok) {
        let detail = "Invalid token";
        try {
          const body = await response.json();
          detail = body.detail || body.error || detail;
        } catch (_) {}
        throw new Error(detail);
      }
      const body = await response.json();
      window.location.assign(body.next || "/");
    } catch (err) {
      error.textContent = err && err.message ? err.message : "Sign in failed";
      error.classList.remove("hidden");
    }
  });
})();
