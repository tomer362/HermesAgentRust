"use strict";
(function () {
  const $ = (id) => document.getElementById(id);
  const state = {
    authenticated: false,
    activeTab: "status",
    sessions: [],
    selectedSession: null,
    currentChatSession: null,
    chatStreaming: false,
    wsSocket: null,
  };

  async function api(path, options) {
    const response = await fetch(path, Object.assign({ credentials: "same-origin" }, options || {}));
    if (response.status === 401) {
      showLogin();
      throw new Error("Unauthorized");
    }
    if (!response.ok) {
      let detail = response.status + " " + response.statusText;
      try {
        const body = await response.json();
        detail = body.detail || (body.error && body.error.message) || body.error || detail;
      } catch (_) {}
      throw new Error(typeof detail === "string" ? detail : JSON.stringify(detail));
    }
    const type = response.headers.get("content-type") || "";
    return type.includes("application/json") ? response.json() : response.text();
  }

  function setText(el, text) {
    if (el) el.textContent = text == null ? "" : String(text);
  }

  function showLogin() {
    state.authenticated = false;
    if (state.wsSocket) {
      try { state.wsSocket.close(); } catch (_) {}
      state.wsSocket = null;
    }
    $("login-view").classList.remove("hidden");
    document.querySelectorAll(".view").forEach((el) => el.classList.add("hidden"));
    $("logout-button").classList.add("hidden");
    setText($("auth-state"), "Signed out");
  }

  async function checkAuth() {
    try {
      const me = await fetch("/api/auth/me", { credentials: "same-origin" });
      if (!me.ok) {
        showLogin();
        return;
      }
      const body = await me.json();
      state.authenticated = true;
      $("login-view").classList.add("hidden");
      $("logout-button").classList.remove("hidden");
      setText($("auth-state"), "Signed in · " + (body.provider || "session"));
      switchTab(state.activeTab);
    } catch (_) {
      showLogin();
    }
  }

  function switchTab(name) {
    state.activeTab = name;
    if (!state.authenticated) return;
    document.querySelectorAll(".tab").forEach((tab) => {
      tab.classList.toggle("active", tab.dataset.tab === name);
    });
    document.querySelectorAll(".view").forEach((view) => {
      view.classList.toggle("hidden", view.id !== "view-" + name);
    });
    if (name === "status") loadStatus();
    if (name === "sessions") loadSessions();
    if (name === "models") loadModels();
    if (name === "config") loadConfig();
    if (name === "tools") loadTools();
  }

  function statCard(label, value) {
    const el = document.createElement("div");
    el.className = "stat";
    const l = document.createElement("div");
    l.className = "label";
    l.textContent = label;
    const v = document.createElement("div");
    v.className = "value";
    v.textContent = value == null ? "—" : String(value);
    el.append(l, v);
    return el;
  }

  async function loadStatus() {
    try {
      const body = await api("/api/status");
      const grid = $("status-grid");
      grid.replaceChildren(
        statCard("Version", body.version),
        statCard("Gateway", body.gateway_state || (body.gateway_running ? "running" : "stopped")),
        statCard("Auth required", body.auth_required ? "yes" : "no"),
        statCard("Active sessions", body.active_sessions),
        statCard("Overall", body.overall || "ok"),
        statCard("Profile", body.profile || "default"),
      );
      $("status-json").textContent = JSON.stringify(body, null, 2);
    } catch (err) {
      $("status-json").textContent = "Status unavailable: " + err.message;
    }
  }

  function sessionTitle(session) {
    return session.title || session.preview || session.id || session.session_id || "(untitled)";
  }

  function renderSessions() {
    const list = $("sessions-list");
    const needle = ($("sessions-filter").value || "").trim().toLowerCase();
    list.replaceChildren();
    const rows = state.sessions.filter((session) => {
      if (!needle) return true;
      return String(sessionTitle(session) + " " + (session.id || session.session_id || "")).toLowerCase().includes(needle);
    });
    if (!rows.length) {
      const li = document.createElement("li");
      li.className = "muted";
      li.textContent = "No sessions found.";
      list.append(li);
      return;
    }
    for (const session of rows) {
      const id = session.id || session.session_id;
      const li = document.createElement("li");
      const button = document.createElement("button");
      button.type = "button";
      button.className = "session-row" + (id === state.selectedSession ? " active" : "");
      const title = document.createElement("span");
      title.className = "title";
      title.textContent = sessionTitle(session);
      const meta = document.createElement("span");
      meta.className = "meta";
      meta.textContent = [session.source || "cli", (session.message_count || 0) + " msgs", session.model || ""].filter(Boolean).join(" · ");
      const idEl = document.createElement("span");
      idEl.className = "meta";
      idEl.textContent = id;
      button.append(title, meta, idEl);
      button.addEventListener("click", () => openSession(id));
      li.append(button);
      list.append(li);
    }
  }

  async function loadSessions() {
    try {
      const body = await api("/api/sessions?limit=50&order=recent");
      state.sessions = Array.isArray(body.sessions) ? body.sessions : (Array.isArray(body.data) ? body.data : []);
      renderSessions();
    } catch (err) {
      $("sessions-list").replaceChildren();
      const li = document.createElement("li");
      li.className = "error";
      li.textContent = err.message;
      $("sessions-list").append(li);
    }
  }

  function addMessage(container, role, content) {
    const el = document.createElement("div");
    el.className = "message " + role;
    const roleEl = document.createElement("div");
    roleEl.className = "role";
    roleEl.textContent = role;
    const contentEl = document.createElement("div");
    contentEl.className = "content";
    contentEl.textContent = content || "";
    el.append(roleEl, contentEl);
    container.append(el);
    container.scrollTop = container.scrollHeight;
    return contentEl;
  }

  function renderTranscript(container, messages) {
    container.replaceChildren();
    for (const message of messages || []) {
      const role = message.role === "assistant_tool_calls" ? "assistant" : (message.role || "assistant");
      let content = message.content;
      if (Array.isArray(content)) content = JSON.stringify(content);
      if (content == null && Array.isArray(message.tool_calls)) content = "";
      if (message.tool_calls && message.tool_calls.length) {
        const names = message.tool_calls.map((call) => (call.function && call.function.name) || call.name || "tool");
        content = (content || "") + "\n[tool calls: " + names.join(", ") + "]";
      }
      addMessage(container, role, content || "");
    }
  }

  async function openSession(id) {
    state.selectedSession = id;
    state.currentChatSession = id;
    $("chat-session").value = id;
    renderSessions();
    const detail = $("session-detail");
    detail.textContent = "Loading…";
    try {
      const [session, messages] = await Promise.all([
        api("/api/sessions/" + encodeURIComponent(id)),
        api("/api/sessions/" + encodeURIComponent(id) + "/messages?limit=500&order=latest"),
      ]);
      const record = session.session || session;
      detail.replaceChildren();
      const heading = document.createElement("h2");
      heading.textContent = sessionTitle(record);
      const meta = document.createElement("p");
      meta.className = "muted";
      meta.textContent = [record.id || id, record.model || "", (record.message_count || 0) + " messages"].join(" · ");
      const actions = document.createElement("div");
      actions.className = "panel-head";
      const actionButton = (label, handler) => {
        const button = document.createElement("button");
        button.type = "button";
        button.textContent = label;
        button.className = "secondary";
        button.addEventListener("click", handler);
        return button;
      };
      const chatButton = actionButton("Open in Chat", () => switchTab("chat"));
      actions.append(chatButton);
      actions.append(actionButton(record.pinned ? "Unpin" : "Pin", async () => {
        try {
          await api("/api/sessions/" + encodeURIComponent(id), {
            method: "PATCH",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ pinned: !record.pinned }),
          });
          await loadSessions();
          await openSession(id);
        } catch (err) { detail.textContent = "Pin failed: " + err.message; }
      }));
      actions.append(actionButton(record.archived ? "Unarchive" : "Archive", async () => {
        try {
          await api("/api/sessions/" + encodeURIComponent(id), {
            method: "PATCH",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ archived: !record.archived }),
          });
          await loadSessions();
          await openSession(id);
        } catch (err) { detail.textContent = "Archive failed: " + err.message; }
      }));
      actions.append(actionButton("Rename", async () => {
        const title = window.prompt("Session title", sessionTitle(record));
        if (title === null) return;
        try {
          await api("/api/sessions/" + encodeURIComponent(id), {
            method: "PATCH",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ title }),
          });
          await loadSessions();
          await openSession(id);
        } catch (err) { detail.textContent = "Rename failed: " + err.message; }
      }));
      actions.append(actionButton("Fork", async () => {
        try {
          const fork = await api("/api/sessions/" + encodeURIComponent(id) + "/fork", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({}),
          });
          const forkId = (fork.session && fork.session.id) || fork.id;
          await loadSessions();
          if (forkId) await openSession(forkId);
        } catch (err) { detail.textContent = "Fork failed: " + err.message; }
      }));
      actions.append(actionButton("Export JSON", async () => {
        try {
          const exported = await api("/api/sessions/" + encodeURIComponent(id) + "/export");
          const blob = new Blob([JSON.stringify(exported, null, 2)], { type: "application/json" });
          const link = document.createElement("a");
          link.href = URL.createObjectURL(blob);
          link.download = id + ".json";
          link.click();
          URL.revokeObjectURL(link.href);
        } catch (err) { detail.textContent = "Export failed: " + err.message; }
      }));
      actions.append(actionButton("Delete", async () => {
        if (!window.confirm("Delete session " + id + "?")) return;
        try {
          await api("/api/sessions/" + encodeURIComponent(id), { method: "DELETE" });
          state.selectedSession = null;
          detail.textContent = "Session deleted.";
          await loadSessions();
        } catch (err) { detail.textContent = "Delete failed: " + err.message; }
      }));
      const statusLine = document.createElement("p");
      statusLine.className = "muted small";
      api("/api/sessions/" + encodeURIComponent(id) + "/status")
        .then((status) => { statusLine.textContent = "Status: " + (status.status || "unknown"); })
        .catch(() => {});
      const transcript = document.createElement("div");
      renderTranscript(transcript, messages.messages || messages.data || []);
      detail.append(heading, meta, actions, statusLine, transcript);
    } catch (err) {
      detail.textContent = "Failed to load session: " + err.message;
    }
  }

  function parseSseBlock(block) {
    let event = "message";
    const dataLines = [];
    for (const line of block.split(/\r?\n/)) {
      if (line.startsWith("event:")) event = line.slice(6).trim();
      else if (line.startsWith("data:")) dataLines.push(line.slice(5).trim());
    }
    if (!dataLines.length) return null;
    const raw = dataLines.join("\n");
    let data = raw;
    try { data = JSON.parse(raw); } catch (_) {}
    return { event, data };
  }

  async function streamChat(sessionId, text) {
    const transcript = $("chat-transcript");
    const status = $("chat-status");
    addMessage(transcript, "user", text);
    const assistantEl = addMessage(transcript, "assistant", "");
    status.textContent = "Streaming…";
    const response = await fetch("/api/sessions/" + encodeURIComponent(sessionId) + "/chat/stream", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", Accept: "text/event-stream" },
      body: JSON.stringify({ message: text }),
    });
    if (response.status === 401) { showLogin(); return; }
    if (!response.ok) {
      let detail = response.status + " " + response.statusText;
      try { const body = await response.json(); detail = body.detail || detail; } catch (_) {}
      throw new Error(detail);
    }
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    let content = "";
    let streamError = null;
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      let index;
      while ((index = buffer.indexOf("\n\n")) >= 0) {
        const block = buffer.slice(0, index);
        buffer = buffer.slice(index + 2);
        const parsed = parseSseBlock(block);
        if (!parsed) continue;
        const { event, data } = parsed;
        if (event === "assistant.delta" && data && data.delta) {
          content += data.delta;
          assistantEl.textContent = content;
          transcript.scrollTop = transcript.scrollHeight;
        } else if (event === "assistant.completed" && data) {
          if (typeof data.content === "string") {
            content = data.content;
            assistantEl.textContent = content;
          }
          const id = data.session_id || sessionId;
          state.currentChatSession = id;
          $("chat-session").value = id;
        } else if (event === "tool.started" && data) {
          const chip = document.createElement("span");
          chip.className = "tool-chip";
          chip.textContent = data.tool_name || "tool";
          assistantEl.parentElement.append(chip);
        } else if (event === "error" && data) {
          streamError = data.message || "Stream failed";
        }
      }
    }
    if (streamError) {
      assistantEl.textContent = (content ? content + "\n\n" : "") + "Error: " + streamError;
      status.textContent = "Failed";
    } else {
      status.textContent = "Completed";
    }
  }

  async function loadModels() {
    try {
      const body = await api("/api/model/options");
      const summary = $("models-summary");
      summary.replaceChildren(
        statCard("Current model", body.model || "(not set)"),
        statCard("Current provider", body.provider || "(auto)"),
      );
      summary.className = "grid";
      const list = $("models-list");
      list.replaceChildren();
      for (const provider of body.providers || []) {
        const card = document.createElement("div");
        card.className = "card";
        const title = document.createElement("h2");
        title.textContent = provider.label || provider.name || provider.slug;
        const badge = document.createElement("span");
        badge.className = "badge " + (provider.authenticated ? "ok" : "off");
        badge.textContent = provider.authenticated ? "configured" : "not configured";
        const slug = document.createElement("p");
        slug.className = "muted small";
        slug.textContent = provider.slug + (provider.is_current ? " · current" : "");
        const models = document.createElement("p");
        models.className = "small";
        models.textContent = (provider.models || []).slice(0, 8).join(", ") || "No curated models";
        card.append(title, badge, slug, models);
        list.append(card);
      }
    } catch (err) {
      $("models-summary").textContent = "Models unavailable: " + err.message;
    }
  }

  async function loadConfig() {
    try {
      const body = await api("/api/config?include_defaults=0");
      $("config-json").textContent = JSON.stringify(body, null, 2);
    } catch (err) {
      $("config-json").textContent = "Config unavailable: " + err.message;
    }
  }

  async function loadTools() {
    try {
      const [toolsets, skills] = await Promise.all([
        api("/api/tools/toolsets"),
        api("/api/skills"),
      ]);
      const toolsList = $("tools-list");
      toolsList.replaceChildren();
      for (const toolset of toolsets) {
        const card = document.createElement("div");
        card.className = "card";
        const title = document.createElement("h2");
        title.textContent = toolset.label || toolset.name;
        const badge = document.createElement("span");
        badge.className = "badge " + (toolset.enabled ? "ok" : "off");
        badge.textContent = toolset.enabled ? "enabled" : "disabled";
        const desc = document.createElement("p");
        desc.className = "muted small";
        desc.textContent = toolset.description || "";
        const tools = document.createElement("p");
        tools.className = "small";
        tools.textContent = (toolset.tools || []).join(", ");
        card.append(title, badge, desc, tools);
        toolsList.append(card);
      }
      const skillsList = $("skills-list");
      skillsList.replaceChildren();
      const rows = Array.isArray(skills) ? skills : (skills.skills || []);
      if (!rows.length) {
        const empty = document.createElement("p");
        empty.className = "muted";
        empty.textContent = "No profile skills installed.";
        skillsList.append(empty);
      }
      for (const skill of rows) {
        const card = document.createElement("div");
        card.className = "card";
        const title = document.createElement("h2");
        title.textContent = skill.name;
        const desc = document.createElement("p");
        desc.className = "muted small";
        desc.textContent = skill.description || "";
        const meta = document.createElement("p");
        meta.className = "small";
        meta.textContent = [skill.category || "uncategorized", skill.enabled === false ? "disabled" : "enabled", skill.provenance || "agent"].join(" · ");
        card.append(title, desc, meta);
        skillsList.append(card);
      }
    } catch (err) {
      $("tools-list").textContent = "Tools unavailable: " + err.message;
    }
  }

  function newSessionId() {
    const random = Math.random().toString(16).slice(2, 10);
    const now = new Date();
    const pad = (n) => String(n).padStart(2, "0");
    const stamp = now.getFullYear() + pad(now.getMonth() + 1) + pad(now.getDate()) + "_" + pad(now.getHours()) + pad(now.getMinutes()) + pad(now.getSeconds());
    return stamp + "_" + random;
  }

  function wire() {
    document.querySelectorAll(".tab").forEach((tab) => {
      tab.addEventListener("click", () => switchTab(tab.dataset.tab));
    });
    $("refresh-button").addEventListener("click", () => {
      if (!state.authenticated) return;
      switchTab(state.activeTab);
    });
    $("logout-button").addEventListener("click", async () => {
      try {
        await fetch("/auth/logout", { method: "POST", credentials: "same-origin" });
      } catch (_) {}
      showLogin();
    });
    $("login-form").addEventListener("submit", async (event) => {
      event.preventDefault();
      const token = $("login-token").value;
      const error = $("login-error");
      error.classList.add("hidden");
      try {
        const response = await fetch("/auth/password-login", {
          method: "POST",
          credentials: "same-origin",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ provider: "session-token", password: token, next: "/" }),
        });
        if (!response.ok) {
          let detail = "Invalid token";
          try { const body = await response.json(); detail = body.detail || detail; } catch (_) {}
          throw new Error(detail);
        }
        await checkAuth();
      } catch (err) {
        error.textContent = err.message || "Sign in failed";
        error.classList.remove("hidden");
      }
    });
    $("sessions-reload").addEventListener("click", loadSessions);
    const newSessionButton = $("sessions-new");
    if (newSessionButton) {
      newSessionButton.addEventListener("click", async () => {
        try {
          const created = await api("/api/sessions", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ id: newSessionId(), source: "dashboard" }),
          });
          const createdId = (created.session && created.session.id) || created.id;
          await loadSessions();
          if (createdId) await openSession(createdId);
        } catch (err) {
          $("sessions-list").textContent = "Create failed: " + err.message;
        }
      });
    }
    const modelForm = $("model-set-form");
    if (modelForm) {
      modelForm.addEventListener("submit", async (event) => {
        event.preventDefault();
        const status = $("model-set-status");
        try {
          const body = {
            scope: "main",
            provider: $("model-provider").value.trim(),
            model: $("model-name").value.trim(),
            base_url: $("model-base-url").value.trim(),
          };
          if (!body.model) { status.textContent = "Model is required."; return; }
          await api("/api/model/set", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(body),
          });
          status.textContent = "Saved " + body.model;
          await loadModels();
        } catch (err) {
          status.textContent = "Save failed: " + err.message;
        }
      });
    }
    $("sessions-filter").addEventListener("input", renderSessions);
    const oidcLink = $("login-oidc");
    if (oidcLink) {
      fetch("/api/auth/providers", { credentials: "same-origin" })
        .then((response) => (response.ok ? response.json() : { providers: [] }))
        .then((body) => {
          const providers = Array.isArray(body.providers) ? body.providers : [];
          if (providers.some((provider) => provider.name === "self-hosted")) {
            oidcLink.classList.remove("hidden");
          }
        })
        .catch(() => {});
    }
    $("chat-ws-connect").addEventListener("click", async () => {
      const label = $("chat-ws-state");
      if (state.wsSocket) {
        try { state.wsSocket.close(); } catch (_) {}
        state.wsSocket = null;
        label.textContent = "SSE";
        return;
      }
      try {
        const ticket = await api("/api/auth/ws-ticket", { method: "POST" });
        const scheme = window.location.protocol === "https:" ? "wss:" : "ws:";
        const socket = new WebSocket(scheme + "//" + window.location.host + "/api/ws?ticket=" + encodeURIComponent(ticket.ticket));
        socket.addEventListener("open", () => {
          state.wsSocket = socket;
          label.textContent = "WS connected";
        });
        socket.addEventListener("close", () => {
          if (state.wsSocket === socket) state.wsSocket = null;
          label.textContent = "SSE";
        });
        socket.addEventListener("error", () => {
          label.textContent = "WS error";
        });
      } catch (err) {
        label.textContent = "WS unavailable";
      }
    });
    $("chat-new").addEventListener("click", () => {
      const id = newSessionId();
      $("chat-session").value = id;
      state.currentChatSession = id;
      $("chat-transcript").replaceChildren();
      $("chat-status").textContent = "New session — send a message to start it.";
    });
    $("chat-form").addEventListener("submit", async (event) => {
      event.preventDefault();
      if (state.chatStreaming) return;
      const text = $("chat-input").value.trim();
      if (!text) return;
      let id = $("chat-session").value.trim();
      if (!id) {
        id = newSessionId();
        $("chat-session").value = id;
      }
      state.currentChatSession = id;
      $("chat-input").value = "";
      state.chatStreaming = true;
      try {
        await streamChat(id, text);
      } catch (err) {
        $("chat-status").textContent = "Error: " + err.message;
      } finally {
        state.chatStreaming = false;
      }
    });
  }

  wire();
  checkAuth();
})();
