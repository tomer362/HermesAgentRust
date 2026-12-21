"use strict";
(function () {
  const form = document.getElementById("login-form");
  const input = document.getElementById("login-token");
  const error = document.getElementById("login-error");
  if (!form || !input || !error) return;
  const params = new URLSearchParams(window.location.search);
  const next = params.get("next") || "/";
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
