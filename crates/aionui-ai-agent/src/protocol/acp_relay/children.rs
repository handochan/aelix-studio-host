//! Which children of the live worker still run.
//!
//! ACP names a child on the card of its parent and in `children/activity`. The
//! Host reads the ID, the epoch and the end there, and nothing else. A session
//! with a running child is not idle, so it must not be closed only because the
//! operator looks at another chat.
use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::Value;

use super::{LiveBinding, RelayConnection};

pub(super) const ACTIVITY: &str = "_aelix/session/children/activity";
/// Ended children stay known, so that a late frame does not revive them.
const MAX_KNOWN: usize = 1024;
const MAX_REPLACED: usize = 16;

#[derive(Default)]
pub(super) struct Children {
    epoch: String,
    /// Earlier epochs. Their last frames can follow the first of a new one.
    replaced: VecDeque<String>,
    /// `true` while the child runs.
    known: HashMap<String, bool>,
}

impl Children {
    /// Another epoch means another worker, so the former children are gone.
    /// `false` for an epoch that was replaced before.
    fn follow(&mut self, epoch: &str) -> bool {
        if epoch != self.epoch {
            if self.replaced.iter().any(|replaced| replaced == epoch) {
                return false;
            }
            self.replaced
                .push_back(std::mem::replace(&mut self.epoch, epoch.to_owned()));
            if self.replaced.len() > MAX_REPLACED {
                self.replaced.pop_front();
            }
            self.known.clear();
        }
        true
    }

    /// One frame about a child: `id` and, once it has ended, `end`.
    fn note(&mut self, epoch: &str, child: &Value) {
        let Some(id) = child["id"].as_str() else { return };
        if !self.follow(epoch) {
            return;
        }
        self.set(id, child["end"].is_null());
    }

    fn set(&mut self, id: &str, running: bool) {
        if self.known.len() >= MAX_KNOWN {
            self.known.retain(|_, running| *running);
        }
        if self.known.len() < MAX_KNOWN || self.known.contains_key(id) {
            *self.known.entry(id.to_owned()).or_insert(true) &= running;
        }
    }

    fn running(&self) -> usize {
        self.known.values().filter(|running| **running).count()
    }
}

impl LiveBinding {
    fn note_child(&mut self, epoch: &Value, child: &Value) {
        if self.feed.is_some() {
            self.children.note(epoch.as_str().unwrap_or_default(), child);
        }
    }

    pub(super) fn note_activity_rows(&mut self, payload: &Value) {
        let epoch = &payload["epoch"];
        if let Some(epoch) = epoch.as_str() {
            self.children.follow(epoch);
        }
        for child in payload["children"].as_array().into_iter().flatten() {
            self.note_child(epoch, child);
        }
    }
}

impl RelayConnection {
    /// A standard update of the live session can name the child it is about.
    pub(super) fn note_child_card(&self, params: &Value) {
        let Some(child) = params.pointer("/update/_meta/aelix~1child") else {
            return;
        };
        if let Some(live) = &mut self.session.lock().unwrap().binding
            && params["sessionId"] == live.session.0.as_ref()
        {
            live.note_child(&child["epoch"], child);
        }
    }

    /// Work that goes on without a prompt: running children, questions that
    /// wait for the operator, and notice turns.
    pub(crate) fn background_work(&self) -> usize {
        let session = self.session.lock().unwrap();
        let live = session.binding.as_ref();
        live.map_or(0, |live| {
            live.children.running() + live.questions.len() + live.notice_turns()
        })
    }

    /// The children of the live binding that the Host takes for running, if
    /// nothing else keeps the session in use.
    pub(crate) fn only_children_run(&self) -> Option<String> {
        let session = self.session.lock().unwrap();
        let live = session.binding.as_ref()?;
        let others = live.questions.len() + live.notice_turns();
        (live.children.running() > 0 && others == 0).then(|| live.id.clone())
    }

    /// ACP listed all children of `epoch`. Whatever it does not list as
    /// running has ended, even if its end never arrived here.
    pub(crate) fn children_listed(&self, binding: &str, epoch: &str, running: &HashSet<String>) {
        if let Some(live) = &mut self.session.lock().unwrap().binding
            && live.id == binding
            && live.children.follow(epoch)
        {
            for (id, runs) in &mut live.children.known {
                *runs &= running.contains(id);
            }
            for id in running {
                live.children.set(id, true);
            }
        }
    }
}

#[cfg(test)]
mod tests;
