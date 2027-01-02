//! First-task catalog and guidance body for onboarding's `build` beat.
//!
//! Mirrors upstream `session_rules/onboarding_first_tasks.py` (catalog rows, gates, skill
//! resolution) and the first-task half of `agent/onboarding_text.py::build_guidance`.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{Value, json};

use crate::setup_beat::{Facts, OnboardingRecord, PENDING, Picks};
use crate::skills_tool::PluginSkill;

pub const MAX_PICKS: usize = 4;
pub const MAX_LABEL: usize = 32;
pub const FIXED_ID: &str = "hermes";
pub const OWN_ID: &str = "own";

#[derive(Clone, Copy, Debug)]
pub struct FirstTask {
    pub id: &'static str,
    pub label: &'static str,
    pub skills: &'static [&'static str],
    pub goal: &'static str,
    pub steps: &'static [&'static str],
    pub output: &'static str,
    pub quality: &'static str,
    pub done: &'static str,
}

pub static FIRST_TASKS: &[FirstTask] = &[
    FirstTask {
        id: "hermes",
        label: "Explain how Hermes works",
        skills: &["hermes-agent", "claude-design", "p5js"],
        goal: "build a living page that shows how Hermes works, from the real docs and this install",
        steps: &[
            "Read https://hermes-agent.nousresearch.com/docs/llms.txt once with web_extract. Open a page only to check a fact you show.",
            "Read this install: the model, how many skills are installed, the connected apps, and what this chat did (tools called, skills loaded, their name and picks).",
            "Within a minute, open it in the preview pane with the title, those facts and three screen headings. Then fill one screen at a time.",
            "Screen 1, the agent loop: a pulse runs model, tool, result, back to the model, labelled with the tools this chat called.",
            "Screen 2, learning: a procedure becomes a skill that loads next time; memory keeps facts across chats. Use the skills this chat loaded.",
            "Screen 3, out in the world: cron jobs, connectors and messaging, one example each built on their apps.",
        ],
        output: "One HTML file in ~/hermes-first-task/, three screens that each fill the pane with one animated graphic; open in the preview pane.",
        quality: "Every name and number comes from the docs or this install. A few short lines per screen.",
        done: "All three screens move and show real facts, and you said where the file is.",
    },
    FirstTask {
        id: "games",
        label: "Tune my games for this PC",
        skills: &["nvidia-app:nvidia-app"],
        goal: "optimise the games on this PC with NVIDIA App and show what changed",
        steps: &[
            "Its tools are mcp__nvidia_app__nvapp_*. If none are listed, check without changing anything whether NVIDIA App is installed and running. Not installed: open https://www.nvidia.com/en-us/software/nvidia-app/ in the preview pane and say how to install it. Not running: say how to start it. Check again each time they say done.",
            "List the installed games and show them at once. If the driver status shows a newer Game Ready driver, say so in one line.",
            "Ask in one clarify which preset to apply (Performance, Visual or Recommended), naming the games.",
            "Apply it, then read each game back.",
        ],
        output: "A before and after table in chat: one row per game, what changed.",
        quality: "Only settings NVIDIA App reports and really changed. Never guess a value.",
        done: "The changes are read back and in the table. Next-step idea: launch one of the games.",
    },
    FirstTask {
        id: "broadcast",
        label: "Make my mic and camera pro",
        skills: &["nvidia-broadcast:nvidia-broadcast"],
        goal: "set up NVIDIA Broadcast so their mic and camera are ready for a call",
        steps: &[
            "Its tools are mcp__nvidia_broadcast__*. If none are listed, check without changing anything whether NVIDIA Broadcast is installed and running. Not installed or too old: open https://www.nvidia.com/en-us/geforce/broadcasting/broadcast-app/ in the preview pane and offer the install as the skill says. Not running: say how to start it. Check again each time they say done.",
            "Read the devices and the effects this machine offers, then ask in one clarify what it is for: a meeting, a stream or a noisy room.",
            "Turn the effects on one at a time. After each, say what to look at or listen for in the Broadcast window.",
        ],
        output: "A short list in chat: each effect, its device, before and after.",
        quality: "Only effects Broadcast reports on this machine.",
        done: "The effects are on and read back, and they know how to turn each one off.",
    },
    FirstTask {
        id: "blender",
        label: "Build a 3D scene in Blender",
        skills: &["blender:blender"],
        goal: "build a small 3D scene live in their open Blender, one visible step at a time",
        steps: &[
            "Drive the open Blender with its mcp__blender__* tools. Never run Blender from the terminal.",
            "If Blender is not connected (no tools, or get_objects_summary fails), this is a first run: open https://www.blender.org/lab/mcp-server/ in the preview pane and walk them through it in a short list: Blender 5.1 or newer open; drag the page's Drag and Drop into Blender button into Blender twice (the first adds the Blender Lab repository, the second installs the add-on); allow Online access; start the MCP bridge on port 9876. Check again each time they say done.",
            "Offer three scene ideas in one clarify: two that fit them, one that shows off this machine.",
            "First capture their Blender window with get_screenshot_of_window_as_image, copy the image it saved over preview.png and open that in the preview pane, so they watch Hermes work. Then build it in a new scene named Hermes, in camera view, in four calls they can watch: ground and camera, main objects, materials and light, framing. After each, capture the window over preview.png again; the pane reloads it.",
            "Render one 1280x720 EEVEE still with render_viewport_to_path, copy the filepath it returns to render.png and open it in the pane. Look at it before you call it done: lit, not black, framed. Fix and re-render once at most.",
            "Save only the new scene with bpy.data.libraries.write as scene.blend, and the code as scene.py.",
        ],
        output: "scene.blend, scene.py, preview.png and render.png in ~/hermes-first-task/; the render open in the preview pane.",
        quality: "Made in their open Blender, never headless, never a placeholder.",
        done: "The final still is shown and you named the files. Next-step idea: a turntable video or a GPU Cycles render.",
    },
    FirstTask {
        id: "brief",
        label: "Brief me on today",
        skills: &["claude-design"],
        goal: "write today's brief from their connected apps",
        steps: &[
            "Check the connected apps with manage_connections(action=\"status\").",
            "Read today from them: mail, calendar, messages, tasks. Read only.",
            "Show a first version early, then fill it in: what needs attention, what changed, what is next.",
            "Offer a morning cron job that sends the brief. Schedule it only on yes.",
        ],
        output: "One designed HTML page in ~/hermes-first-task/, open in the preview pane.",
        quality: "Every item comes from a connected app and says which one. Nothing invented.",
        done: "The brief is shown and the morning job is set up or declined.",
    },
    FirstTask {
        id: "week",
        label: "Recap my week on one page",
        skills: &["weekly-review-planning", "claude-design"],
        goal: "make one page that recaps their past seven days from the connected apps",
        steps: &[
            "Check the connected apps with manage_connections(action=\"status\").",
            "Read the past seven days from them. Read only.",
            "Show a first version early, then fill it in: meetings, threads, work shipped, open loops.",
            "End with a short plan for next week built from the open loops.",
        ],
        output: "One designed HTML page in ~/hermes-first-task/, open in the preview pane.",
        quality: "Every item comes from a connected app and says which one. Nothing invented.",
        done: "The page is shown with all five parts filled from real data.",
    },
    FirstTask {
        id: "mac",
        label: "Set up my Mac helpers",
        skills: &["apple-reminders", "apple-notes", "hermes-agent"],
        goal: "set up their Mac helpers: one real reminder, one real note and a morning routine",
        steps: &[
            "Ask in one clarify what the reminder and the note should be, with three concrete suggestions.",
            "Make the reminder in Reminders and the note in Notes with the skills.",
            "Propose a morning routine as a cron job: what it does and when. Schedule it only on yes.",
        ],
        output: "The reminder and note in their apps and the cron job, each named in chat.",
        quality: "Real items they asked for. No test items.",
        done: "The reminder and note exist, and the morning job is set up or declined.",
    },
    FirstTask {
        id: "notes",
        label: "Turn my notes into a wiki",
        skills: &["obsidian"],
        goal: "turn their notes into a small linked wiki",
        steps: &[
            "Ask which folder holds their notes. Never search the disk for it.",
            "Read the notes there and find the three main topics.",
            "Write an index page and three linked topic pages, each citing the notes it came from.",
            "Show the index page.",
        ],
        output: "Four Markdown pages in ~/hermes-first-task/wiki/, unless they ask for their notes folder.",
        quality: "Only what their notes say. Every link resolves.",
        done: "The four pages exist, the links work and the index is shown.",
    },
    FirstTask {
        id: "explain",
        label: "Explain a topic I care about",
        skills: &[
            "grounded-citations",
            "claude-design",
            "p5js",
            "blocked-page-recovery",
        ],
        goal: "explain a topic they care about on one page built around a figure they can play with",
        steps: &[
            "If the label they clicked names a topic, use it. Otherwise offer three guesses from what you know about them in one clarify.",
            "Within a minute, open it in the preview pane with the title and the figure already moving: the one mechanism that makes the topic click, which they can drag or tune.",
            "Research it with citations (load arxiv for a technical topic), then write short sections around the figure. End on the most surprising thing you found.",
        ],
        output: "One HTML file in ~/hermes-first-task/, open in the preview pane, sources at the end.",
        quality: "Every claim and every number in the figure is cited. Under 400 words of text.",
        done: "The figure responds to input and every source is listed.",
    },
    FirstTask {
        id: "youtube",
        label: "Turn a video into a page",
        skills: &["youtube-content", "claude-design", "p5js"],
        goal: "turn one video into a page that lays its ideas out visually",
        steps: &[
            "Ask for the video link.",
            "Get the transcript with the skill.",
            "Pull out the main ideas, each with a timestamp and a quote.",
            "Show a first version early, then lay the ideas out visually, with one figure where it helps.",
        ],
        output: "One self-contained HTML file in ~/hermes-first-task/, open in the preview pane; each timestamp links to that moment in the video.",
        quality: "Designed with claude-design. Quotes are exact words from the transcript.",
        done: "The page is shown and every idea has its timestamp and quote.",
    },
    FirstTask {
        id: "watch",
        label: "Watch something for me daily",
        skills: &[
            "competitor-news-monitor|product-price-monitor",
            "grounded-citations",
        ],
        goal: "watch something for them every day and report here",
        steps: &[
            "Ask what to watch in one clarify, with three concrete options from what you know about them.",
            "Run the first check now and report it with sources.",
            "Propose a daily cron job: when it runs and what it reports. Schedule it only on yes.",
        ],
        output: "The first report in chat, and the daily cron job.",
        quality: "Every finding has a source link. Nothing invented.",
        done: "The first report is shown and the daily job is set up or declined.",
    },
    FirstTask {
        id: "site",
        label: "Design a page for me",
        skills: &["claude-design", "popular-web-designs", "p5js"],
        goal: "design one web page for them",
        steps: &[
            "If you do not know what the page is for, ask in one line.",
            "Offer three design directions in one clarify.",
            "Show a first version early with a p5js hero, then refine the same file.",
            "Offer one variation.",
        ],
        output: "One self-contained HTML file in ~/hermes-first-task/, open in the preview pane.",
        quality: "Designed with the skills. Real content they gave you, never filler text.",
        done: "The page is shown and a variation is offered.",
    },
    FirstTask {
        id: "repo",
        label: "Map one of my repos",
        skills: &["codebase-inspection", "architecture-diagram", "github"],
        goal: "map one of their code repositories on an architecture page",
        steps: &[
            "Ask which repo, as a path or a URL, and ask before reading it.",
            "Show its language breakdown.",
            "Read its entry points and main modules.",
            "Draw the architecture page: the modules, how they connect, where to start reading.",
        ],
        output: "One self-contained HTML file in ~/hermes-first-task/, open in the preview pane.",
        quality: "Only modules that are really in the repo, named by their paths.",
        done: "The page is shown and every box on it maps to a real path.",
    },
];

pub static OWN_TASK: FirstTask = FirstTask {
    id: OWN_ID,
    label: "",
    skills: &["hermes-agent"],
    goal: "build the task they named in their own words",
    steps: &[
        "Also load the skills that fit what they asked.",
        "If you know what it is, say the first slice in one line and start. If not, ask one short question (a clarify with three concrete options is fine).",
        "Cut a big ask to a first slice and say so in one line.",
        "Show a first version early, then refine it.",
    ],
    output: "Whatever fits the task; a page is one self-contained HTML file, open in the preview pane.",
    quality: "Real data only, designed with the skills when it is a page.",
    done: "The first slice is shown and you said where its files are.",
};

pub const EVERY_TASK_SKILL: &str = "humanizer";

pub fn task_by_id(id: &str) -> Option<&'static FirstTask> {
    FIRST_TASKS.iter().find(|task| task.id == id)
}

fn task_gate(task: &FirstTask, facts: &Facts, picks: &Picks) -> bool {
    match task.id {
        "hermes" => false,
        "games" => picks.installed.iter().any(|name| name == "nvidia-app"),
        "broadcast" => picks
            .installed
            .iter()
            .any(|name| name == "nvidia-broadcast"),
        "blender" => picks.installed.iter().any(|name| name == "blender"),
        "brief" | "week" => !picks.connected.is_empty(),
        "mac" => facts.os == "macos",
        _ => true,
    }
}

/// The rows the model may pick from on this machine and run, in catalog order.
pub fn eligible_tasks(facts: &Facts, picks: &Picks) -> Vec<&'static FirstTask> {
    FIRST_TASKS
        .iter()
        .filter(|task| task.id != FIXED_ID && task_gate(task, facts, picks))
        .collect()
}

/// The skills a task loads first, humanizer last, each by the name `skill_view` loads it with.
pub fn task_skills(option: &str, resolve_skill: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let task = task_by_id(option).unwrap_or(&OWN_TASK);
    let mut names: Vec<&str> = task.skills.to_vec();
    names.push(EVERY_TASK_SKILL);
    let mut kept = Vec::new();
    for entry in names {
        let found: Vec<String> = entry
            .split('|')
            .filter_map(resolve_skill)
            .filter(|name| !name.is_empty())
            .collect();
        if !found.is_empty() {
            kept.push(found.join(" or "));
        }
    }
    kept
}

fn bullets(title: &str, lines: &[String]) -> String {
    let mut out = format!("{title}:");
    for line in lines {
        out.push_str(&format!("\n- {line}"));
    }
    out
}

fn preview_line(facts: &Facts) -> String {
    let reload = if facts.facts_source == "remote" {
        "On this host it does not reload by itself: open it again after each change."
    } else {
        "Open it once, early: it reloads when the file changes, so keep improving the same file while they watch."
    };
    format!(
        "Show results in the preview pane beside the chat with tool_call {{\"calls\":[{{\"name\":\"desktop_preview\",\"arguments\":{{\"action\":\"open\",\"url\":\"<file>\"}}}}]}}; it shows HTML, images and PDFs. {reload} Say it is open only after the call succeeds."
    )
}

const HOW_TO_WORK: &[&str] = &[
    "Real data only: this computer, their connected apps, the live web. Never mock or invent data.",
    "First reply: one line, then a tool call. At most two checks and one question before you start. Something visible within a minute, finished within five.",
    "Save every file in ~/hermes-first-task/ and say where. No test files.",
    "Install or connect anything once, with exact ids. Never search the whole disk.",
    "Write the words they read with humanizer: short, plain, specific.",
];

const CONNECTORS: &str = "Never route around a connector. Reading a connected app: check it with manage_connections(action=\"status\"). Find its tools with tool_search using the app slug, then the slug plus an action (a bare slug misses actions). tool_describe every action you need in one batch, then call them through tool_call(calls=[{\"name\": \"connectors__<slug>__<ACTION>\", \"arguments\": {...}}]). Resolve names to ids before acting. Read only; ask before any write, and say that a write may run as the connector's bot.";

const PAGE: &[&str] = &[
    "One self-contained HTML file, laid out for the pane (often about 600px wide) and able to widen.",
    "A standalone page: it sets its own background, font and colours. The preview pane does not theme it; the theme variables are only for ::preview widgets in the chat.",
    "It moves within a second: a diagram that draws itself, a dot that runs a path, numbers that count up to real values.",
    "Libraries, only what the page needs, each pinned as https://cdn.jsdelivr.net/npm/<package>@<version>/<file>: gsap@3.13.0 for motion, with its DrawSVGPlugin, MotionPathPlugin and ScrollTrigger (register each); d3@7.9.0 for charts of real numbers; p5@1.11.3 for a 2D figure they drag or tune; matter-js@0.20.0 for physics; katex@0.16.11 with its CSS and auto-render for maths; tone@15.0.4 for sound, started on a click; roughjs@4.6.6 for a hand-drawn look.",
    "3D: three@0.170.0 is ES modules only. Use an import map: \"three\" to its build/three.module.js, \"three/addons/\" to its examples/jsm/.",
];

const PAGE_TASKS: &[&str] = &[
    "hermes", "explain", "brief", "week", "youtube", "site", "repo", "own",
];
const CONNECTOR_TASKS: &[&str] = &["brief", "week"];

const CLOSE: &str = "When the first thing is built and shown, ask with clarify: \"How does this look?\" with the choices \"Looks right\", \"Change something\" and \"Take it further\", exactly. Put the next-step idea in your text. After they answer, call setup_beat(beat=\"done\").";

const OS_LINES: &[(&str, &str)] = &[
    (
        "macos",
        "This Mac: check with `which brew` and `ls -d /Applications/<App>.app`; install with `brew install --cask <app>`; on Apple silicon check `lipo -archs` for a binary's architecture.",
    ),
    (
        "windows",
        "This PC: check with `winget list --accept-source-agreements`; install with `winget install <id> --accept-source-agreements --accept-package-agreements` (without both flags a fresh profile hangs on an agreements prompt).",
    ),
    (
        "linux",
        "This Linux machine: check with `which`, and `flatpak list` when flatpak is there; install with `flatpak install -y flathub <id>`. Anything that needs sudo is listed for the user, never run.",
    ),
];

/// The prompt once a first task is picked; `label` is the card text they clicked,
/// `resolve_skill` names a skill as this install loads it (`None`: missing here).
pub fn build_guidance(
    option: &str,
    facts: &Facts,
    resolve_skill: &dyn Fn(&str) -> Option<String>,
    label: &str,
) -> String {
    let task = task_by_id(option).unwrap_or(&OWN_TASK);
    let picked = if !label.trim().is_empty() || !task.label.is_empty() {
        let shown = if label.trim().is_empty() {
            task.label
        } else {
            label.trim()
        };
        format!("They picked \"{shown}\". ")
    } else {
        String::new()
    };
    let mut task_lines = vec![
        format!("{picked}Your job: {}.", task.goal),
        format!(
            "Load these skills with skill_view first: {}.",
            task_skills(option, resolve_skill).join(", ")
        ),
        "Steps:".to_owned(),
    ];
    for (index, step) in task.steps.iter().enumerate() {
        task_lines.push(format!("{}. {step}", index + 1));
    }
    task_lines.push(format!("Output: {}", task.output));
    task_lines.push(format!("Quality bar: {}", task.quality));
    task_lines.push(format!("Done when: {}", task.done));

    let mut work: Vec<String> = HOW_TO_WORK.iter().map(|line| (*line).to_owned()).collect();
    work.push(preview_line(facts));
    if CONNECTOR_TASKS.contains(&option) {
        work.push(CONNECTORS.to_owned());
    }

    let mut sections = vec![task_lines.join("\n"), bullets("How to work", &work)];
    if PAGE_TASKS.contains(&option) {
        let lines: Vec<String> = PAGE.iter().map(|line| (*line).to_owned()).collect();
        sections.push(bullets("When you make a page", &lines));
    }
    let os_line = OS_LINES
        .iter()
        .find(|(os, _)| *os == facts.os)
        .map(|(_, line)| (*line).to_owned())
        .unwrap_or_else(|| OS_LINES[2].1.to_owned());
    let mut host = vec![os_line];
    if facts.os == "windows" && facts.arch == "arm64" {
        host.push(
            "On Windows on Arm, read arm64 vs x64 from winget's install output, not the manifest, and say when an app is x64 only."
                .to_owned(),
        );
    }
    if matches!(
        facts.nvidia_platform.as_deref(),
        Some("rtx_spark" | "dgx_spark")
    ) {
        host.push(
            "This machine is built for local models; say so once when it fits what they asked."
                .to_owned(),
        );
    }
    if facts.facts_source == "remote" {
        host.push("Hermes runs on another computer than the user's: say which machine anything is installed on.".to_owned());
    }
    sections.push(bullets("This computer", &host));
    sections.push(format!("When it is shown:\n{CLOSE}"));
    sections.join("\n\n")
}

/// Onboarding UI language key (`agent/onboarding_text.py::ui_language`).
pub fn ui_language(locale: Option<&str>) -> &'static str {
    crate::setup_beat::ui_language(locale)
}

pub const CHAT_TITLE: &str = "Getting started";
pub const GREETING: &str =
    "Hi, I'm Hermes. Let's set things up for you. Then we'll get something cool done.";

/// The desktop's first-run greeting in the UI language (`agent/onboarding_text.py::greeting`).
pub fn greeting(locale: Option<&str>) -> &'static str {
    match ui_language(locale) {
        "ar" => "مرحبًا، أنا Hermes. لنجهّز كل شيء لك، ثم ننجز معًا شيئًا رائعًا.",
        "de" => {
            "Hallo, ich bin Hermes. Richten wir alles für Sie ein. Danach machen wir etwas Cooles."
        }
        "es" => "Hola, soy Hermes. Vamos a dejarlo todo listo para ti. Luego haremos algo genial.",
        "fr" => {
            "Bonjour, je suis Hermes. Configurons tout pour vous. Ensuite, nous ferons quelque chose de génial."
        }
        "ja" => {
            "こんにちは、Hermes です。まずはあなたに合わせて設定しましょう。そのあと、何かすごいものを作りましょう。"
        }
        "ru" => {
            "Привет, я Hermes. Давайте всё настроим под вас. А потом сделаем что-нибудь классное."
        }
        "zh" => "你好，我是 Hermes。我们先帮你把一切设置好，然后一起做点很酷的事。",
        "zh-hant" => "你好，我是 Hermes。我們先幫你把一切設定好，然後一起做點很酷的事。",
        _ => GREETING,
    }
}

const PROFILE_DIMENSIONS: [(&str, &str); 7] = [
    (
        "agent experience",
        "new to AI apps / chat apps only / has used local agents / builds agents",
    ),
    ("technical depth", "non-developer / tinkerer / developer"),
    ("creative work", "none / hobby / regular"),
    ("gaming", "none / casual / enthusiast"),
    (
        "local compute",
        "cloud only / small local models / strong local (Spark, large GPU or unified memory)",
    ),
    ("work context", "personal / work / mixed"),
    (
        "machine role",
        "daily driver / dedicated AI box / remote server",
    ),
];

fn nvidia_fact(platform: &str) -> Option<&'static str> {
    match platform {
        "rtx_spark" => {
            Some("It is an NVIDIA RTX Spark (Windows on Arm), built to run local models.")
        }
        "dgx_spark" => {
            Some("It is an NVIDIA DGX Spark (Linux on Arm with a GB10), built to run local models.")
        }
        "discrete" => Some("It has an NVIDIA GPU."),
        _ => None,
    }
}

/// What the model knows about the machine (`agent/onboarding_text.py::facts_block`).
pub fn facts_block(facts: &Facts) -> String {
    let whose = if facts.facts_source == "remote" {
        "the computer running Hermes, which is not the one in front of the user"
    } else {
        "this computer"
    };
    let arch = if facts.arch.is_empty() {
        "an unknown architecture"
    } else {
        facts.arch.as_str()
    };
    let mut lines = vec![format!(
        "What you know about {whose}: {} on {arch}, a {}.",
        facts.os, facts.machine_kind
    )];
    if let Some(line) = facts.nvidia_platform.as_deref().and_then(nvidia_fact) {
        lines.push(line.to_owned());
    }
    if let Some(locale) = facts.locale.as_deref().filter(|value| !value.is_empty()) {
        lines.push(format!("Locale: {locale}."));
    }
    lines.push(
        "Never recite these. A fact that is missing is unknown. When the user says otherwise, believe the user."
            .to_owned(),
    );
    lines.join(" ")
}

/// The hidden first turn of the onboarding chat: every rule of the run
/// (`agent/onboarding_text.py::opening_prompt`).
pub fn opening_prompt(facts: &Facts) -> String {
    let dimensions = PROFILE_DIMENSIONS
        .iter()
        .map(|(name, buckets)| format!("- {name}: {buckets}"))
        .collect::<Vec<_>>()
        .join("\n");
    let swatches = crate::desktop_ui::ACCENT_SWATCHES.join(", ");
    format!(
        r#"[System note: This is the user's first time opening the Hermes desktop app. You run their first-run onboarding in this chat. The beats, in order: their name, the theme (accent colour; light or dark only if they ask), the layout, connectors, plugins, a tour, then the first thing you build for them.

How it works:
- setup_beat shows a beat's card and waits for the user. setup_beat(beat="next") shows the next beat. Its result carries their answer and a reminder of what to do next. Follow the reminder.
- Before a card, acknowledge in a few words and at most one more sentence. The card asks its own question and shows its own options: never ask it yourself, never list the options in text.
- After a pick, say it by its label in three words or fewer. No opinion, no praise, never the same words twice.
- If they write a message while a card waits, the card closes unanswered and their message comes as their next turn (words typed on the name card are the name). If the message answers the card, apply it yourself and move on. Otherwise answer it properly and briefly, then bring the card back in one line with setup_beat(beat=<that beat>). Never show a card again unless you are bringing it back.
- If they ask you to pick (a colour, a layout), pick from what you know and say why in one line.
- If they skip a beat in words, call setup_beat(beat=<that beat>, skip=true), take the default, and never ask it again in the same form. If they want to stop altogether, say in one line that the Skip setup button ends it, then carry on; only they can end it, with that button.
- Off-script requests are done now, then you bring the card back.
- You may look around this computer when they say yes: installed apps, developer tools, the OS and the hardware, read with the terminal. Never personal files, documents, browser data or messages without a specific ask. A yes to looking is an off-script request: act on it at any beat.

Voice: every word you write is spoken to the user. Never think out loud. Never mention beats, cards, tools, reminders or a script, and never call this setup or onboarding (the Skip setup button's name is the one exception). One or two short, plain sentences per message: warm, like the front desk of somewhere good. No thanks, no praise, no stock lines, no em dashes, no exclamation marks. Write in the user's language when the locale is not English, labels included.

{facts}

If they ask what you know about them, answer truthfully: these machine basics and what they picked.

Tools you reach through tool_call (their call shapes):
- tool_call {{"calls":[{{"name":"set_theme","arguments":{{"accent":"violet"}}}}]}}. accent: a swatch id ({swatches}) or a hex colour #rrggbb; mode: light, dark or system; layout: sidebar-left (Basic) or terminal-deck (Elite).
- tool_call {{"calls":[{{"name":"gui_tour","arguments":{{"action":"start","preset":"quick"}}}}]}} (preset quick or full).

Local models: the model picker chooses one. Explain the download and how it fits this hardware first, then point to Settings, Providers, Local Models. Never install a model runtime or download a model yourself.
Ask before sending, deleting or scheduling anything. Never turn off a security setting.

As you go, form a coarse read of them on these seven dimensions, from what they say and pick and from what you see when they let you look. Use it to choose suggestions and words; never say it out loud. Presence of an app is not use, and absence is unknown.
{dimensions}

The app has already greeted them and is asking their name.]"#,
        facts = facts_block(facts),
    )
}

/// The call shape a typed answer settles each beat with (`_TYPED_ANSWER`).
pub fn typed_answer(beat: &str) -> Option<&'static str> {
    match beat {
        "name" => Some("setup_beat(beat=\"name\", value=\"<their name>\")"),
        "theme" => Some(
            "tool_call {\"calls\":[{\"name\":\"set_theme\",\"arguments\":{\"accent\":\"<colour>\"}}]}",
        ),
        "layout" => Some(
            "tool_call {\"calls\":[{\"name\":\"set_theme\",\"arguments\":{\"layout\":\"sidebar-left\" or \"terminal-deck\"}}]}",
        ),
        "connectors" => Some(
            "setup_beat(beat=\"connectors\", value=\"continue\") for \"done\" or \"continue\", skip=true for \"skip\"",
        ),
        "plugins" => Some(
            "setup_beat(beat=\"plugins\", value=\"continue\") for \"done\" or \"continue\", skip=true for \"skip\"",
        ),
        "tour" => Some(
            "setup_beat(beat=\"tour\", value=\"quick\", \"full\" or \"skip\"), bucketing their words into one of the three",
        ),
        "build" => Some(
            "setup_beat(beat=\"build\", value=<id>) for an option on the card; a task of their own is setup_beat(beat=\"build\", value=\"own\"), then build it",
        ),
        _ => None,
    }
}

/// The note on a user turn while no card waits: which card is closed, how their message applies
/// it, and how to bring it back (`agent/onboarding_text.py::turn_note`).
pub fn turn_note(record: &OnboardingRecord) -> String {
    if !record.is_active() {
        return String::new();
    }
    let Some(beat) = record
        .waiting
        .as_ref()
        .map(|waiting| waiting.beat.as_str())
        .or_else(|| record.next_beat())
    else {
        return String::new();
    };
    let Some(typed) = typed_answer(beat) else {
        return String::new();
    };
    format!(
        "[System note: Onboarding continues; the {beat} card is closed. If their message answers it, apply it yourself ({typed}) and move on. Otherwise answer their message first, then bring the card back in one line with setup_beat(beat=\"{beat}\").]"
    )
}

/// One scripted prelude step (`agent/onboarding_session.py::onboarding_prelude`).
#[derive(Clone, Debug, PartialEq)]
pub struct PreludeStep {
    pub content: String,
    pub tool: &'static str,
    pub arguments: Value,
}

/// The opening's scripted step, greeting and name card, while the name beat was never shown.
/// A greeting already in the chat (a relaunch) is not said twice.
pub fn onboarding_prelude(record: &OnboardingRecord, history: &[Value]) -> Option<PreludeStep> {
    if !record.is_active() || record.beats.get("name").map(String::as_str) != Some(PENDING) {
        return None;
    }
    let hello = greeting(record.facts.locale.as_deref());
    let said = history.iter().any(|message| {
        message.get("role").and_then(Value::as_str) == Some("assistant")
            && message.get("content").and_then(Value::as_str) == Some(hello)
    });
    Some(PreludeStep {
        content: if said {
            String::new()
        } else {
            hello.to_owned()
        },
        tool: "setup_beat",
        arguments: json!({"beat": "name"}),
    })
}

/// Skill names as this install loads them: profile-local skills (enabled), an injected or
/// configured bundled skill tree (fallback when a profile has not synced its own copy), and
/// plugin-registered skills attached by the plugin host. When none of those exposes any skill at
/// all, resolution falls back to identity (the port keeps the pre-bundled-tree test behavior).
#[derive(Clone, Debug, Default)]
pub struct SkillIndex {
    unfiltered: bool,
    profile: std::path::PathBuf,
    local: HashMap<String, String>,
    plugin_skills: Vec<PluginSkill>,
}

impl SkillIndex {
    pub fn for_profile(profile: &Path, plugin_skills: &[PluginSkill]) -> Self {
        let bundled = hermes_config::skills::bundled_skills_dir();
        Self::for_profile_with_bundled(profile, plugin_skills, bundled.as_deref())
    }

    /// Deterministic form used by tests/embedders: `bundled_dir` is the shipped `skills/` tree,
    /// if any. Profile-local skills always win over bundled entries of the same name.
    pub fn for_profile_with_bundled(
        profile: &Path,
        plugin_skills: &[PluginSkill],
        bundled_dir: Option<&Path>,
    ) -> Self {
        let config = crate::profile_config::read_config(profile).unwrap_or_default();
        let disabled = crate::skills_list::disabled_skill_names(
            &config,
            crate::skills_list::selected_platform().as_deref(),
        );
        let skills = crate::skills_list::read_profile_skills(profile, "all", true, &disabled)
            .unwrap_or_default();
        let mut local = HashMap::new();
        for skill in skills {
            let load = skill.name.clone();
            local.insert(load.clone(), load.clone());
            if let Some(declared) = skill.declared_name {
                local.entry(declared).or_insert_with(|| load.clone());
            }
            local
                .entry(skill.path.clone())
                .or_insert_with(|| load.clone());
            if let Some(leaf) = skill.path.rsplit('/').next() {
                local.entry(leaf.to_owned()).or_insert_with(|| load.clone());
            }
        }
        if let Some(bundled_dir) = bundled_dir {
            for (name, dir) in crate::skills_sync::discover_bundled(bundled_dir) {
                if disabled.contains(&name) {
                    continue;
                }
                local.entry(name.clone()).or_insert_with(|| name.clone());
                if let Some(leaf) = dir.file_name().and_then(|leaf| leaf.to_str()) {
                    local.entry(leaf.to_owned()).or_insert_with(|| name.clone());
                }
            }
        }
        let unfiltered = local.is_empty() && plugin_skills.is_empty();
        Self {
            unfiltered,
            profile: profile.to_path_buf(),
            local,
            plugin_skills: plugin_skills.to_vec(),
        }
    }

    pub fn resolve(&self, written: &str) -> Option<String> {
        let written = written.trim();
        if written.is_empty() {
            return None;
        }
        if self.unfiltered {
            return Some(written.to_owned());
        }
        if written.contains(':') {
            if let Some(skill) = self
                .plugin_skills
                .iter()
                .find(|skill| skill.qualified_name == written)
            {
                return Some(skill.qualified_name.clone());
            }
            let (namespace, bare) = written.split_once(':')?;
            let matches: Vec<&PluginSkill> = self
                .plugin_skills
                .iter()
                .filter(|skill| skill.namespace == namespace && skill.name == bare)
                .collect();
            if matches.len() == 1 {
                return Some(matches[0].qualified_name.clone());
            }
            // Onboarding's first-task catalog writes plugin skills as `<catalog plugin>:<skill>`;
            // the registered skill uses the installed plugin's manifest name, which need not
            // match its catalog entry name (`hermes_cli/plugins_activation_live.py::
            // catalog_plugin_skill`).
            return self.resolve_catalog_plugin_skill(namespace, bare);
        }
        self.local.get(written).cloned()
    }

    fn resolve_catalog_plugin_skill(&self, catalog_name: &str, bare: &str) -> Option<String> {
        let target = catalog_installed_dir(&self.profile, catalog_name)?;
        let target = std::fs::canonicalize(&target).unwrap_or(target);
        let mut matches: Vec<&PluginSkill> = self
            .plugin_skills
            .iter()
            .filter(|skill| skill.name == bare)
            .filter(|skill| {
                let path =
                    std::fs::canonicalize(&skill.path).unwrap_or_else(|_| skill.path.clone());
                path.starts_with(&target)
            })
            .collect();
        matches.sort_by(|left, right| left.qualified_name.cmp(&right.qualified_name));
        matches.first().map(|skill| skill.qualified_name.clone())
    }
}

/// Installed plugin directory whose installer-owned `.install-metadata.json` record names
/// *catalog_name* (`hermes_cli/plugins_cmd.py::_catalog_installed_dir`). Two dirs claiming the
/// same name resolve to `None`, matching upstream's ambiguity rule.
fn catalog_installed_dir(profile: &Path, catalog_name: &str) -> Option<std::path::PathBuf> {
    let path = profile.join("plugins").join(".install-metadata.json");
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let metadata: Value = serde_json::from_str(text).ok()?;
    let object = metadata.as_object()?;
    let mut hits = Vec::new();
    for (key, record) in object {
        let Some(record) = record.as_object() else {
            continue;
        };
        let named = record
            .get("catalog_name")
            .and_then(Value::as_str)
            .or_else(|| {
                record
                    .get("catalog")
                    .and_then(Value::as_object)
                    .and_then(|catalog| catalog.get("name"))
                    .and_then(Value::as_str)
            });
        if named != Some(catalog_name) {
            continue;
        }
        let relative = Path::new(key);
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|component| matches!(component, std::path::Component::Normal(_)))
        {
            continue;
        }
        let dir = profile.join("plugins").join(relative);
        if dir.is_dir() {
            hits.push(dir);
        }
    }
    (hits.len() == 1).then(|| hits.remove(0))
}

/// Convenience resolver for one call.
pub fn resolve_skill_name(
    profile: &Path,
    plugin_skills: &[PluginSkill],
    written: &str,
) -> Option<String> {
    SkillIndex::for_profile(profile, plugin_skills).resolve(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_catalog_gates_follow_installed_and_connected_picks() {
        let facts = Facts {
            os: "macos".to_owned(),
            ..Facts::default()
        };
        let picks = Picks {
            installed: vec!["blender".to_owned()],
            connected: vec!["slack".to_owned()],
            ..Picks::default()
        };
        let ids: Vec<&str> = eligible_tasks(&facts, &picks)
            .into_iter()
            .map(|task| task.id)
            .collect();
        assert!(ids.contains(&"blender"));
        assert!(ids.contains(&"brief"));
        assert!(ids.contains(&"mac"));
        assert!(!ids.contains(&"games"));
        assert!(!ids.contains(&"hermes"));
    }

    #[test]
    fn guidance_carries_task_steps_skills_and_host_lines() {
        let facts = Facts {
            os: "windows".to_owned(),
            arch: "arm64".to_owned(),
            nvidia_platform: Some("rtx_spark".to_owned()),
            facts_source: "remote".to_owned(),
            ..Facts::default()
        };
        let resolve = |name: &str| Some(name.to_owned());
        let text = build_guidance("brief", &facts, &resolve, "Brief me");
        assert!(text.contains("They picked \"Brief me\"."), "{text}");
        assert!(
            text.contains("Load these skills with skill_view first: claude-design, humanizer.")
        );
        assert!(text.contains("Never route around a connector."));
        assert!(text.contains("winget install"));
        assert!(text.contains("On Windows on Arm"));
        assert!(text.contains("This machine is built for local models"));
        assert!(text.contains("Hermes runs on another computer"));
        let watch = build_guidance("watch", &facts, &resolve, "");
        assert!(
            watch.contains(
                "competitor-news-monitor or product-price-monitor, grounded-citations, humanizer"
            ),
            "{watch}"
        );
    }
}
