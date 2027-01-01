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
    chatRunId: null,
    chatCards: new Map(),
    wsSocket: null,
    selected: new Set(),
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
      li.className = "session-item";
      const check = document.createElement("input");
      check.type = "checkbox";
      check.checked = state.selected.has(id);
      check.setAttribute("aria-label", "Select session " + id);
      check.addEventListener("change", () => {
        if (check.checked) state.selected.add(id); else state.selected.delete(id);
      });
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
      li.append(check, button);
      list.append(li);
    }
  }

  async function searchSessions() {
    const needle = ($("sessions-filter").value || "").trim();
    if (!needle) {
      await loadSessions();
      return;
    }
    try {
      const body = await api("/api/sessions/search?q=" + encodeURIComponent(needle));
      state.sessions = Array.isArray(body.results) ? body.results : [];
      renderSessions();
    } catch (err) {
      setText($("sessions-status"), "Search failed: " + err.message);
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
      if (message.display_kind === "hidden") continue;
      const role = message.role === "assistant_tool_calls" ? "assistant" : (message.role || "assistant");
      let content = message.display_content !== undefined ? message.display_content : message.content;
      if (Array.isArray(content)) content = JSON.stringify(content);
      if (content == null && Array.isArray(message.tool_calls)) content = "";
      if (message.tool_calls && message.tool_calls.length) {
        const labels = message.tool_call_labels || {};
        const names = message.tool_calls.map((call) => {
          const id = call.id || "";
          if (labels[id] && labels[id].length) return labels[id].map((label) => label.text).join(", ");
          return (call.function && call.function.name) || call.name || "tool";
        });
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
      const [session, messages, timeline] = await Promise.all([
        api("/api/sessions/" + encodeURIComponent(id)),
        api("/api/sessions/" + encodeURIComponent(id) + "/messages?limit=500&order=latest"),
        api("/api/sessions/" + encodeURIComponent(id) + "/timeline?limit=200").catch(() => ({ entries: [] })),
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
      const timelineList = document.createElement("ul");
      timelineList.className = "timeline-list";
      const transcript = document.createElement("div");
      const renderDefaultTranscript = () => renderTranscript(transcript, messages.messages || messages.data || []);
      for (const entry of (timeline.entries || [])) {
        const li = document.createElement("li");
        const jump = document.createElement("button");
        jump.type = "button";
        jump.textContent = entry.preview || "(prompt)";
        jump.title = "Jump to prompt row " + entry.row_id;
        jump.addEventListener("click", async () => {
          try {
            const page = await api("/api/sessions/" + encodeURIComponent(id) + "/messages/around?row_id=" + encodeURIComponent(entry.row_id) + "&limit=120");
            renderTranscript(transcript, page.messages || []);
          } catch (err) { detail.textContent = "Jump failed: " + err.message; }
        });
        li.append(jump);
        timelineList.append(li);
      }
      if (timelineList.childElementCount) {
        const timelineHead = document.createElement("p");
        timelineHead.className = "muted small";
        timelineHead.textContent = "Timeline prompts (click to jump)";
        detail.append(heading, meta, actions, statusLine, timelineHead, timelineList, transcript);
      } else {
        detail.append(heading, meta, actions, statusLine, transcript);
      }
      renderDefaultTranscript();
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

  function chatRequestOptions() {
    const options = {};
    const reasoning = ($("chat-reasoning") && $("chat-reasoning").value || "").trim();
    if (reasoning) options.reasoning_effort = reasoning;
    const tier = ($("chat-service-tier") && $("chat-service-tier").value || "").trim();
    if (tier) options.service_tier = tier;
    return options;
  }

  function chatRequestBody(text, forceLock) {
    const body = { message: text };
    const route = ($("chat-route") && $("chat-route").value || "").trim();
    const provider = ($("chat-provider") && $("chat-provider").value || "").trim();
    const model = ($("chat-model") && $("chat-model").value || "").trim();
    if (route) body.route = route;
    if (provider) body.provider = provider;
    if (model) body.model = model;
    const options = chatRequestOptions();
    if (Object.keys(options).length) body.model_options = options;
    if (forceLock || ($("chat-lock") && $("chat-lock").checked)) body.require_model_lock = true;
    return body;
  }

  function updateChatStatus(text) {
    setText($("chat-status"), text);
  }

  function appendChatCard(kind, data, runId) {
    const transcript = $("chat-transcript");
    const card = document.createElement("div");
    card.className = "chat-card " + kind;
    const requestId = data.request_id || data.prompt_id || "";
    if (requestId) card.dataset.requestId = requestId;
    const title = document.createElement("div");
    title.className = "chat-card-title";
    const detail = document.createElement("div");
    detail.className = "chat-card-detail";
    const actions = document.createElement("div");
    actions.className = "chat-card-actions";
    const note = document.createElement("div");
    note.className = "chat-card-note small muted";
    card.append(title, detail, actions, note);
    transcript.append(card);
    if (requestId) state.chatCards.set(requestId, card);
    transcript.scrollTop = transcript.scrollHeight;
    return { card, title, detail, actions, note, requestId, runId };
  }

  function resolveCard(requestId, noteText) {
    const card = requestId ? state.chatCards.get(requestId) : null;
    if (!card) return;
    card.classList.add("resolved");
    card.querySelectorAll("button, input").forEach((el) => { el.disabled = true; });
    const note = card.querySelector(".chat-card-note");
    if (note && noteText) note.textContent = noteText;
  }

  function renderApprovalCard(data, runId) {
    const card = appendChatCard("approval", data, runId);
    card.title.textContent = "Approval required";
    card.detail.textContent = data.command || data.description || "A tool call needs approval.";
    const choices = Array.isArray(data.choices) && data.choices.length
      ? data.choices
      : ["once", "session", "always", "deny"];
    for (const choice of choices) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "secondary";
      button.textContent = choice;
      button.addEventListener("click", async () => {
        if (!card.runId) return;
        card.actions.querySelectorAll("button").forEach((el) => { el.disabled = true; });
        card.note.textContent = "Sending " + choice + "…";
        try {
          const result = await api("/v1/runs/" + encodeURIComponent(card.runId) + "/approval", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ choice, request_id: card.requestId || undefined }),
          });
          resolveCard(card.requestId, "Approval answered: " + (result.choice || choice));
          card.classList.add("resolved");
        } catch (err) {
          card.note.textContent = "Approval failed: " + err.message;
          card.actions.querySelectorAll("button").forEach((el) => { el.disabled = false; });
        }
      });
      card.actions.append(button);
    }
  }

  function renderClarifyCard(data, runId) {
    const card = appendChatCard("clarify", data, runId);
    card.title.textContent = "Clarification needed";
    card.detail.textContent = data.question || data.description || "";
    if (data.multi_select) {
      const hint = document.createElement("div");
      hint.className = "small muted";
      hint.textContent = "Multiple choices allowed (comma-separated).";
      card.detail.append(hint);
    }
    const choices = Array.isArray(data.choices) ? data.choices : [];
    const submitAnswer = async (answer) => {
      if (!card.runId || !String(answer || "").trim()) return;
      card.actions.querySelectorAll("button, input").forEach((el) => { el.disabled = true; });
      card.note.textContent = "Sending answer…";
      try {
        const result = await api("/v1/runs/" + encodeURIComponent(card.runId) + "/clarify", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            request_id: card.requestId || undefined,
            answer: String(answer),
          }),
        });
        resolveCard(card.requestId, "Clarify answered: " + (result.status || "resolved"));
        card.classList.add("resolved");
      } catch (err) {
        card.note.textContent = "Clarify failed: " + err.message;
        card.actions.querySelectorAll("button, input").forEach((el) => { el.disabled = false; });
      }
    };
    for (const choice of choices) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "secondary";
      button.textContent = choice;
      button.addEventListener("click", () => submitAnswer(choice));
      card.actions.append(button);
    }
    const free = document.createElement("input");
    free.type = "text";
    free.placeholder = choices.length ? "Other answer…" : "Type an answer…";
    const send = document.createElement("button");
    send.type = "button";
    send.className = "secondary";
    send.textContent = "Send answer";
    send.addEventListener("click", () => submitAnswer(free.value.trim()));
    free.addEventListener("keydown", (event) => {
      if (event.key === "Enter") {
        event.preventDefault();
        submitAnswer(free.value.trim());
      }
    });
    card.actions.append(free, send);
  }

  function appendToolChip(assistantEl, name) {
    const chip = document.createElement("span");
    chip.className = "tool-chip";
    chip.textContent = name || "tool";
    assistantEl.parentElement.append(chip);
    return chip;
  }

  async function streamChat(sessionId, text) {
    const transcript = $("chat-transcript");
    const status = $("chat-status");
    state.chatCards.clear();
    state.chatRunId = null;
    addMessage(transcript, "user", text);
    const assistantEl = addMessage(transcript, "assistant", "");
    let reasoning = "";
    let reasoningEl = null;
    updateChatStatus("Starting…");
    const idempotencyKey = (window.crypto && typeof window.crypto.randomUUID === "function")
      ? window.crypto.randomUUID()
      : String(Date.now()) + "-" + Math.random().toString(16).slice(2);
    const response = await fetch("/api/sessions/" + encodeURIComponent(sessionId) + "/chat/stream", {
      method: "POST",
      credentials: "same-origin",
      headers: {
        "Content-Type": "application/json",
        Accept: "text/event-stream",
        "Idempotency-Key": idempotencyKey,
      },
      body: JSON.stringify(chatRequestBody(text, false)),
    });
    if (response.status === 401) { showLogin(); return; }
    if (!response.ok) {
      let detail = response.status + " " + response.statusText;
      try {
        const body = await response.json();
        detail = (body.error && body.error.message) || body.detail || detail;
      } catch (_) {}
      throw new Error(detail);
    }
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    let content = "";
    let streamError = null;
    let finalStatus = "Completed";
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
        if (event === "run.started" && data) {
          state.chatRunId = data.run_id || null;
          if (state.chatRunId) {
            $("chat-stop").classList.remove("hidden");
            updateChatStatus("Running · " + state.chatRunId);
          }
        } else if (event === "message.started" && data) {
          updateChatStatus("Streaming…" + (state.chatRunId ? " · " + state.chatRunId : ""));
        } else if (event === "reasoning.delta" && data && data.text) {
          if (!reasoningEl) {
            reasoningEl = addMessage(transcript, "reasoning", "");
            reasoningEl.parentElement.classList.add("muted");
            transcript.insertBefore(reasoningEl.parentElement, assistantEl.parentElement);
          }
          reasoning += data.text;
          reasoningEl.textContent = reasoning;
          transcript.scrollTop = transcript.scrollHeight;
        } else if (event === "assistant.delta" && data && data.delta) {
          content += data.delta;
          assistantEl.textContent = content;
          transcript.scrollTop = transcript.scrollHeight;
        } else if (event === "tool.started" && data) {
          appendToolChip(assistantEl, data.tool_name || "tool");
          updateChatStatus("Running tool: " + (data.tool_name || "tool"));
        } else if ((event === "tool.completed" || event === "tool.failed") && data) {
          const failed = event === "tool.failed";
          const chip = appendToolChip(assistantEl, (data.tool_name || "tool") + (failed ? " ✗" : " ✓"));
          if (failed) chip.classList.add("failed");
          updateChatStatus("Tool " + (failed ? "failed: " : "completed: ") + (data.tool_name || "tool"));
        } else if ((event === "approval.request" || event === "clarify.request") && data) {
          const runId = data.run_id || state.chatRunId;
          if (runId) {
            state.chatRunId = runId;
            $("chat-stop").classList.remove("hidden");
          }
          if (event === "approval.request") renderApprovalCard(data, runId);
          else renderClarifyCard(data, runId);
          updateChatStatus(event === "approval.request" ? "Waiting for approval…" : "Waiting for clarification…");
        } else if (event === "approval.responded" && data) {
          resolveCard(data.request_id, "Approval answered: " + (data.choice || ""));
          updateChatStatus("Approval answered: " + (data.choice || ""));
        } else if (event === "assistant.completed" && data) {
          if (typeof data.content === "string") {
            content = data.content;
            assistantEl.textContent = content;
          }
          const id = data.session_id || sessionId;
          state.currentChatSession = id;
          $("chat-session").value = id;
        } else if (event === "run.completed" && data) {
          finalStatus = "Completed";
          if (typeof data.output === "string" && data.output) {
            content = data.output;
            assistantEl.textContent = content;
          }
        } else if (event === "run.cancelled" && data) {
          finalStatus = "Cancelled";
          if (!content) assistantEl.textContent = "Operation interrupted.";
        } else if (event === "run.failed" && data) {
          finalStatus = "Failed";
          if (data.error) streamError = data.error;
        } else if (event === "error" && data) {
          streamError = data.message || "Stream failed";
        } else if (event === "done") {
          break;
        }
      }
    }
    $("chat-stop").classList.add("hidden");
    state.chatRunId = null;
    if (streamError) {
      assistantEl.textContent = (content ? content + "\n\n" : "") + "Error: " + streamError;
      status.textContent = "Failed";
    } else {
      status.textContent = finalStatus;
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
    $("sessions-filter").addEventListener("keydown", (event) => {
      if (event.key === "Enter") {
        event.preventDefault();
        searchSessions();
      }
    });
    const sessionsStatus = $("sessions-status");
    const pruneButton = $("sessions-prune");
    if (pruneButton) {
      pruneButton.addEventListener("click", async () => {
        const raw = window.prompt("Delete ended sessions older than how many days?", "90");
        if (raw === null) return;
        const days = Number(raw);
        if (!Number.isFinite(days) || days < 1) { setText(sessionsStatus, "Days must be at least 1."); return; }
        try {
          const preview = await api("/api/sessions/prune", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ older_than_days: days, dry_run: true }),
          });
          if (!window.confirm("Prune " + (preview.matched || 0) + " session(s)? " + (preview.skipped_open || 0) + " open session(s) will be kept.")) return;
          const result = await api("/api/sessions/prune", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ older_than_days: days, dry_run: false }),
          });
          setText(sessionsStatus, "Pruned " + (result.removed || 0) + " session(s).");
          await loadSessions();
        } catch (err) { setText(sessionsStatus, "Prune failed: " + err.message); }
      });
    }
    const deleteEmptyButton = $("sessions-delete-empty");
    if (deleteEmptyButton) {
      deleteEmptyButton.addEventListener("click", async () => {
        try {
          const count = await api("/api/sessions/empty/count");
          if (!count.count) { setText(sessionsStatus, "No empty sessions to delete."); return; }
          if (!window.confirm("Delete " + count.count + " empty session(s)?")) return;
          const result = await api("/api/sessions/empty", { method: "DELETE" });
          setText(sessionsStatus, "Deleted " + (result.deleted || 0) + " empty session(s).");
          await loadSessions();
        } catch (err) { setText(sessionsStatus, "Delete empty failed: " + err.message); }
      });
    }
    const deleteSelectedButton = $("sessions-delete-selected");
    if (deleteSelectedButton) {
      deleteSelectedButton.addEventListener("click", async () => {
        const ids = Array.from(state.selected);
        if (!ids.length) { setText(sessionsStatus, "Select sessions first."); return; }
        if (!window.confirm("Delete " + ids.length + " selected session(s)?")) return;
        try {
          const result = await api("/api/sessions/bulk-delete", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ ids }),
          });
          state.selected.clear();
          setText(sessionsStatus, "Deleted " + (result.deleted || 0) + " session(s)" + ((result.skipped_active || []).length ? "; active: " + result.skipped_active.join(", ") : "."));
          await loadSessions();
        } catch (err) { setText(sessionsStatus, "Bulk delete failed: " + err.message); }
      });
    }
    const importInput = $("sessions-import-file");
    if (importInput) {
      importInput.addEventListener("change", async () => {
        const file = importInput.files && importInput.files[0];
        if (!file) return;
        try {
          const parsed = JSON.parse(await file.text());
          const sessions = Array.isArray(parsed) ? parsed : (Array.isArray(parsed.sessions) ? parsed.sessions : [parsed]);
          if (!sessions.length) throw new Error("No sessions in file");
          const anchor = sessions[0] && sessions[0].id;
          if (!anchor) throw new Error("First session is missing an id");
          const snapshot = await api("/api/sessions/" + encodeURIComponent(anchor) + "/mutation-snapshot");
          const requestId = (window.crypto && window.crypto.randomUUID)
            ? window.crypto.randomUUID()
            : String(Date.now()) + "-" + Math.random().toString(16).slice(2);
          const result = await api("/api/sessions/import", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ request_id: requestId, expected_revision: snapshot.runtime_revision || 0, sessions }),
          });
          setText(sessionsStatus, "Imported " + (result.imported || 0) + ", skipped " + (result.skipped || 0) + ".");
          await loadSessions();
        } catch (err) { setText(sessionsStatus, "Import failed: " + err.message); }
        importInput.value = "";
      });
    }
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
    async function ensureSessionExists(id) {
      try {
        await api("/api/sessions", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ id, source: "dashboard" }),
        });
      } catch (err) {
        if (!/already exists/i.test(String(err.message))) throw err;
      }
    }
    $("chat-model-lock").addEventListener("click", async () => {
      let id = $("chat-session").value.trim();
      if (!id) {
        id = newSessionId();
        $("chat-session").value = id;
      }
      state.currentChatSession = id;
      try {
        await ensureSessionExists(id);
        const result = await api("/api/sessions/" + encodeURIComponent(id) + "/model", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(chatRequestBody("", true)),
        });
        const runtime = result.runtime || {};
        updateChatStatus("Model lock: " + [runtime.provider, runtime.model, runtime.model_lock].filter(Boolean).join(" · "));
      } catch (err) {
        updateChatStatus("Model lock failed: " + err.message);
      }
    });
    $("chat-stop").addEventListener("click", async () => {
      const runId = state.chatRunId;
      if (!runId) return;
      try {
        await api("/v1/runs/" + encodeURIComponent(runId) + "/stop", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({}),
        });
        updateChatStatus("Stopping…");
      } catch (err) {
        updateChatStatus("Stop failed: " + err.message);
      }
    });
    $("chat-new").addEventListener("click", async () => {
      const id = newSessionId();
      $("chat-session").value = id;
      state.currentChatSession = id;
      $("chat-transcript").replaceChildren();
      try {
        await ensureSessionExists(id);
        $("chat-status").textContent = "New session created.";
      } catch (err) {
        $("chat-status").textContent = "Create failed: " + err.message;
      }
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
        await ensureSessionExists(id);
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
