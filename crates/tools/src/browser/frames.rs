//! CDP supervisor frame / OOPIF target tracking (upstream `browser/supervisor_frames.py`).
//!
//! Maintains the page's frame tree from `Page.frame*` and `Target.*` events so
//! `browser_cdp(frame_id=...)` can route calls into an out-of-process iframe over the
//! supervisor's live socket (its child CDP session id) and the bounded `frame_tree`
//! snapshot stays small on ad-heavy pages.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Value, json};

/// Snapshot caps for `frame_tree`: keep payloads bounded on ad-heavy pages.
pub const FRAME_TREE_MAX_ENTRIES: usize = 30;
pub const FRAME_TREE_MAX_OOPIF_DEPTH: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub frame_id: String,
    pub url: String,
    pub origin: String,
    pub parent_frame_id: Option<String>,
    pub is_oopif: bool,
    pub cdp_session_id: Option<String>,
    pub name: String,
}

impl FrameInfo {
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "frame_id": self.frame_id,
            "url": self.url,
            "origin": self.origin,
            "is_oopif": self.is_oopif,
        });
        let Some(object) = value.as_object_mut() else {
            return value;
        };
        if let Some(session) = &self.cdp_session_id {
            object.insert("session_id".to_owned(), json!(session));
        }
        if let Some(parent) = &self.parent_frame_id {
            object.insert("parent_frame_id".to_owned(), json!(parent));
        }
        if !self.name.is_empty() {
            object.insert("name".to_owned(), json!(self.name));
        }
        value
    }
}

#[derive(Clone, Debug, Default)]
pub struct FrameTracker {
    frames: HashMap<String, FrameInfo>,
    /// Top-level document generations per page session (incremented on unparented
    /// `Page.frameNavigated`), used to notice navigations across checked calls.
    documents: HashMap<String, u64>,
}

impl FrameTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, frame_id: &str) -> Option<&FrameInfo> {
        self.frames.get(frame_id)
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn document_generation(&self, session_id: &str) -> u64 {
        self.documents.get(session_id).copied().unwrap_or(0)
    }

    fn set_frame(&mut self, frame: FrameInfo) {
        self.frames.insert(frame.frame_id.clone(), frame);
    }

    fn on_frame_attached(&mut self, params: &Value, session_id: Option<&str>) {
        let Some(frame_id) = params.get("frameId").and_then(Value::as_str) else {
            return;
        };
        self.set_frame(FrameInfo {
            frame_id: frame_id.to_owned(),
            url: String::new(),
            origin: String::new(),
            parent_frame_id: params
                .get("parentFrameId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            is_oopif: false,
            cdp_session_id: session_id.map(str::to_owned),
            name: String::new(),
        });
    }

    fn on_frame_navigated(&mut self, params: &Value, session_id: Option<&str>) {
        let Some(frame) = params.get("frame").and_then(Value::as_object) else {
            return;
        };
        let Some(frame_id) = frame.get("id").and_then(Value::as_str) else {
            return;
        };
        let old = self.frames.get(frame_id).cloned().or_else(|| {
            Some(FrameInfo {
                frame_id: frame_id.to_owned(),
                url: String::new(),
                origin: String::new(),
                parent_frame_id: None,
                is_oopif: false,
                cdp_session_id: session_id.map(str::to_owned),
                name: String::new(),
            })
        });
        let old = old.unwrap_or_else(|| FrameInfo {
            frame_id: frame_id.to_owned(),
            url: String::new(),
            origin: String::new(),
            parent_frame_id: None,
            is_oopif: false,
            cdp_session_id: None,
            name: String::new(),
        });
        let parent = frame
            .get("parentId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(old.parent_frame_id);
        let updated = FrameInfo {
            frame_id: frame_id.to_owned(),
            url: frame
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            origin: frame
                .get("securityOrigin")
                .or_else(|| frame.get("origin"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            parent_frame_id: parent.clone(),
            is_oopif: old.is_oopif,
            cdp_session_id: old.cdp_session_id,
            name: frame
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or(old.name),
        };
        self.frames.insert(frame_id.to_owned(), updated);
        if let Some(session_id) = session_id
            && parent.is_none()
        {
            let entry = self.documents.entry(session_id.to_owned()).or_insert(0);
            *entry += 1;
        }
    }

    fn on_frame_detached(&mut self, params: &Value) {
        let Some(frame_id) = params.get("frameId").and_then(Value::as_str) else {
            return;
        };
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("remove")
            .to_ascii_lowercase();
        if reason == "swap" {
            return;
        }
        let keep_oopif = self.frames.get(frame_id).is_some_and(|frame| {
            frame.is_oopif
                && frame
                    .cdp_session_id
                    .as_deref()
                    .is_some_and(|sid| !sid.is_empty())
        });
        if !keep_oopif {
            self.frames.remove(frame_id);
        }
    }

    fn on_target_attached(&mut self, params: &Value) -> Option<String> {
        let info = params.get("targetInfo").and_then(Value::as_object)?;
        let sid = params.get("sessionId").and_then(Value::as_str)?;
        let target_type = info.get("type").and_then(Value::as_str).unwrap_or("");
        if !matches!(target_type, "iframe" | "worker") {
            return None;
        }
        if target_type == "iframe" {
            let target_id = info.get("targetId").and_then(Value::as_str)?;
            let old = self.frames.get(target_id);
            let parent_frame_id = old.and_then(|frame| frame.parent_frame_id.clone());
            let name = info
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| old.map(|frame| frame.name.clone()))
                .unwrap_or_default();
            self.set_frame(FrameInfo {
                frame_id: target_id.to_owned(),
                url: info
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                origin: String::new(),
                parent_frame_id,
                is_oopif: true,
                cdp_session_id: Some(sid.to_owned()),
                name,
            });
        }
        Some(sid.to_owned())
    }

    fn on_target_detached(&mut self, params: &Value) {
        let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        for frame in self.frames.values_mut() {
            if frame.cdp_session_id.as_deref() == Some(sid) {
                frame.cdp_session_id = None;
            }
        }
    }

    /// Apply one CDP event. Returns a child CDP session id that needs domain setup
    /// (`Page.enable` + `Runtime.enable` + nested `Target.setAutoAttach`) when non-`None`.
    pub fn handle_event(
        &mut self,
        method: &str,
        params: &Value,
        session_id: Option<&str>,
    ) -> Option<String> {
        match method {
            "Page.frameAttached" => {
                self.on_frame_attached(params, session_id);
                None
            }
            "Page.frameNavigated" => {
                self.on_frame_navigated(params, session_id);
                None
            }
            "Page.frameDetached" => {
                self.on_frame_detached(params);
                None
            }
            "Target.attachedToTarget" => self.on_target_attached(params),
            "Target.detachedFromTarget" => {
                self.on_target_detached(params);
                None
            }
            _ => None,
        }
    }

    /// Capped `frame_tree` payload: top frame is one with no parent (preferring non-OOPIF),
    /// BFS from it capped by [`FRAME_TREE_MAX_ENTRIES`] and [`FRAME_TREE_MAX_OOPIF_DEPTH`].
    pub fn frame_tree(&self) -> Value {
        let tops: Vec<&FrameInfo> = self
            .frames
            .values()
            .filter(|frame| frame.parent_frame_id.is_none())
            .collect();
        let top = tops
            .iter()
            .find(|frame| !frame.is_oopif)
            .copied()
            .or_else(|| tops.first().copied());
        let Some(top) = top else {
            return json!({"top": Value::Null, "children": [], "truncated": false});
        };
        let mut children = Vec::new();
        let mut truncated = false;
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(top.frame_id.clone());
        let mut queue: VecDeque<(&FrameInfo, usize)> = self
            .frames
            .values()
            .filter(|frame| frame.parent_frame_id.as_deref() == Some(top.frame_id.as_str()))
            .map(|frame| (frame, 1usize))
            .collect();
        while let Some((frame, depth)) = queue.pop_front() {
            if children.len() >= FRAME_TREE_MAX_ENTRIES {
                truncated = true;
                break;
            }
            if !visited.insert(frame.frame_id.clone()) {
                continue;
            }
            if frame.is_oopif && depth > FRAME_TREE_MAX_OOPIF_DEPTH {
                truncated = true;
                continue;
            }
            children.push(frame.to_json());
            for child in self.frames.values() {
                if child.parent_frame_id.as_deref() == Some(frame.frame_id.as_str())
                    && !visited.contains(&child.frame_id)
                {
                    queue.push_back((child, depth + 1));
                }
            }
        }
        if !queue.is_empty() {
            truncated = true;
        }
        json!({
            "top": top.to_json(),
            "children": children,
            "truncated": truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_frames_and_routes_oopif_child_sessions() {
        let mut tracker = FrameTracker::new();
        tracker.handle_event(
            "Page.frameAttached",
            &json!({"frameId": "f-child", "parentFrameId": "f-top"}),
            Some("s1"),
        );
        tracker.handle_event(
            "Page.frameNavigated",
            &json!({"frame": {
                "id": "f-top", "url": "https://example.com/", "securityOrigin": "https://example.com", "name": "main"
            }}),
            Some("s1"),
        );
        assert_eq!(tracker.document_generation("s1"), 1);
        // Nested same-origin iframe.
        tracker.handle_event(
            "Page.frameAttached",
            &json!({"frameId": "f-inner", "parentFrameId": "f-child"}),
            Some("s1"),
        );
        // Cross-origin iframe promoted into an OOPIF target.
        let child_session = tracker.handle_event(
            "Target.attachedToTarget",
            &json!({
                "sessionId": "oopif-1",
                "targetInfo": {"type": "iframe", "targetId": "f-child", "url": "https://other.example/embed", "title": "Embed"}
            }),
            Some("s1"),
        );
        assert_eq!(child_session.as_deref(), Some("oopif-1"));
        let frame = tracker.get("f-child").unwrap();
        assert!(frame.is_oopif);
        assert_eq!(frame.cdp_session_id.as_deref(), Some("oopif-1"));
        assert_eq!(frame.parent_frame_id.as_deref(), Some("f-top"));
        assert_eq!(frame.url, "https://other.example/embed");
        assert_eq!(frame.name, "Embed");

        tracker.handle_event(
            "Page.frameNavigated",
            &json!({"frame": {
                "id": "f-child", "url": "https://other.example/final", "securityOrigin": "https://other.example", "parentId": "f-top"
            }}),
            Some("oopif-1"),
        );
        let frame = tracker.get("f-child").unwrap();
        assert!(frame.is_oopif);
        assert_eq!(frame.cdp_session_id.as_deref(), Some("oopif-1"));
        assert_eq!(frame.origin, "https://other.example");
        assert_eq!(frame.url, "https://other.example/final");

        // A worker target triggers child setup but is not a frame.
        assert_eq!(
            tracker.handle_event(
                "Target.attachedToTarget",
                &json!({"sessionId": "w1", "targetInfo": {"type": "worker", "targetId": "w-target"}}),
                Some("s1"),
            )
            .as_deref(),
            Some("w1")
        );
        assert!(tracker.get("w-target").is_none());

        let tree = tracker.frame_tree();
        assert_eq!(tree["top"]["frame_id"], "f-top");
        assert_eq!(tree["children"].as_array().unwrap().len(), 2);
        assert_eq!(tree["truncated"], false);
        let child = tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["frame_id"] == "f-child")
            .unwrap();
        assert_eq!(child["is_oopif"], true);
        assert_eq!(child["session_id"], "oopif-1");
        let inner = tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["frame_id"] == "f-inner")
            .unwrap();
        assert_eq!(inner["parent_frame_id"], "f-child");
    }

    #[test]
    fn swap_and_oopif_detach_semantics_and_transient_target_detach() {
        let mut tracker = FrameTracker::new();
        tracker.handle_event(
            "Page.frameNavigated",
            &json!({"frame": {"id": "top", "url": "https://example.com/"}}),
            Some("s1"),
        );
        tracker.handle_event(
            "Target.attachedToTarget",
            &json!({
                "sessionId": "chip",
                "targetInfo": {"type": "iframe", "targetId": "child", "url": "https://a.example/"}
            }),
            None,
        );
        // A swap detach never drops the frame.
        tracker.handle_event(
            "Page.frameDetached",
            &json!({"frameId": "child", "reason": "swap"}),
            Some("s1"),
        );
        assert!(tracker.get("child").is_some());
        // A remove detach keeps a live OOPIF session until target detaches.
        tracker.handle_event(
            "Page.frameDetached",
            &json!({"frameId": "child", "reason": "remove"}),
            Some("s1"),
        );
        assert!(tracker.get("child").is_some());
        // Target detach clears only the session binding.
        tracker.handle_event(
            "Target.detachedFromTarget",
            &json!({"sessionId": "chip"}),
            None,
        );
        let child = tracker.get("child").unwrap();
        assert!(child.cdp_session_id.is_none());
        // A later frameDetached removes it.
        tracker.handle_event(
            "Page.frameDetached",
            &json!({"frameId": "child"}),
            Some("s1"),
        );
        assert!(tracker.get("child").is_none());
    }

    #[test]
    fn frame_tree_caps_entries_and_oopif_depth() {
        let mut tracker = FrameTracker::new();
        tracker.handle_event(
            "Page.frameNavigated",
            &json!({"frame": {"id": "top", "url": "https://example.com/"}}),
            Some("s1"),
        );
        for index in 0..40 {
            let frame_id = format!("child-{index}");
            tracker.handle_event(
                "Page.frameAttached",
                &json!({"frameId": frame_id, "parentFrameId": "top"}),
                Some("s1"),
            );
        }
        let tree = tracker.frame_tree();
        assert_eq!(
            tree["children"].as_array().unwrap().len(),
            FRAME_TREE_MAX_ENTRIES
        );
        assert_eq!(tree["truncated"], true);

        // OOPIF branch deeper than the configured OOPIF depth is truncated.
        let mut deep = FrameTracker::new();
        deep.handle_event(
            "Page.frameNavigated",
            &json!({"frame": {"id": "top", "url": "https://example.com/"}}),
            Some("s1"),
        );
        let mut parent = "top".to_owned();
        for depth in 1..=4 {
            let frame_id = format!("o{depth}");
            deep.handle_event(
                "Target.attachedToTarget",
                &json!({
                    "sessionId": format!("s{depth}"),
                    "targetInfo": {"type": "iframe", "targetId": frame_id, "url": "https://x/"}
                }),
                None,
            );
            // Seed parent relationship through a frameNavigated on the child session.
            deep.handle_event(
                "Page.frameNavigated",
                &json!({"frame": {"id": frame_id, "parentId": parent, "url": "https://x/"}}),
                Some(&format!("s{depth}")),
            );
            parent = frame_id;
        }
        let tree = deep.frame_tree();
        let children: Vec<&Value> = tree["children"].as_array().unwrap().iter().collect();
        let ids: Vec<&str> = children
            .iter()
            .filter_map(|entry| entry["frame_id"].as_str())
            .collect();
        assert!(ids.contains(&"o1"), "{ids:?}");
        assert!(ids.contains(&"o2"), "{ids:?}");
        assert!(!ids.contains(&"o3"), "{ids:?}");
        assert_eq!(tree["truncated"], true);
    }

    #[test]
    fn empty_tree_and_top_preference_for_non_oopif() {
        let mut tracker = FrameTracker::new();
        assert_eq!(tracker.frame_tree()["top"], Value::Null);
        tracker.handle_event(
            "Target.attachedToTarget",
            &json!({
                "sessionId": "o",
                "targetInfo": {"type": "iframe", "targetId": "only-oopif", "url": "https://x/"}
            }),
            None,
        );
        assert_eq!(tracker.frame_tree()["top"]["frame_id"], "only-oopif");
        tracker.handle_event(
            "Page.frameNavigated",
            &json!({"frame": {"id": "top", "url": "https://example.com/"}}),
            Some("s1"),
        );
        assert_eq!(tracker.frame_tree()["top"]["frame_id"], "top");
    }
}
