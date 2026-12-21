//! Exact-default sessions collect only names on rejection. No unapproved
//! callback, schema, or executable token is retained for a later grant.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(super) struct Review {
    revision: u64,
    names: BTreeMap<u64, BTreeMap<String, bool>>,
}
impl LiveToolState {
    pub(super) fn permitted<'a>(
        &mut self,
        owner: u64,
        names: impl Iterator<Item = &'a str>,
    ) -> bool {
        let Some(review) = &mut self.review else {
            return true;
        };
        let mut remaining =
            MAX_LIVE_TOOLS.saturating_sub(review.names.values().map(BTreeMap::len).sum());
        let grants = review.names.entry(owner).or_default();
        let mut allowed = true;
        for name in names {
            if grants.get(name) == Some(&true) {
                continue;
            }
            allowed = false;
            if !name.is_empty()
                && name.len() <= 128
                && remaining > 0
                && !grants.contains_key(name)
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            {
                grants.insert(name.to_owned(), false);
                remaining -= 1;
                review.revision += 1;
            }
        }
        allowed
    }
}
impl LiveToolTable {
    pub(crate) fn require_review(&self) {
        let mut state = self.inner.lock().unwrap();
        assert!(state.active.is_none());
        state.review = Some(Review::default());
    }
    pub(crate) fn review_revision(&self) -> Option<u64> {
        self.inner.lock().ok()?.review.as_ref().map(|r| r.revision)
    }
    pub fn review_required(&self) -> bool {
        self.inner.lock().unwrap().review.is_some()
    }
    pub fn review_state(&self) -> Result<serde_json::Value, String> {
        let state = self
            .inner
            .lock()
            .map_err(|_| "live tool lock unavailable")?;
        let review = state
            .review
            .as_ref()
            .filter(|_| state.is_active())
            .ok_or("live review unavailable")?;
        let mut requests = Vec::new();
        for (owner, names) in &review.names {
            for (name, allowed) in names {
                let registered = state
                    .entries
                    .iter()
                    .any(|e| e.owner == *owner && e.tool.tool.name == *name);
                requests.push(serde_json::json!({"ownerId":owner,"name":name,"allowed":allowed,"registered":registered}));
            }
        }
        Ok(serde_json::json!({"revision":review.revision,"requests":requests}))
    }
    /// Registration-only preflight for atomic publishers. A plugin may offer
    /// names and learn which of its own receipts remain valid. Only a separate
    /// controller decision can grant access.
    pub(crate) fn publication_scope(
        &self,
        owner: u64,
        names: &[String],
    ) -> Result<serde_json::Value, String> {
        let mut state = self
            .inner
            .lock()
            .map_err(|_| "live tool lock unavailable")?;
        if !state.is_active() || !state.owners.contains(&owner) {
            return Err("stale registration".into());
        }
        if state.review.is_none() {
            return Ok(serde_json::json!({"reviewed":false}));
        }
        if names.len() > MAX_LIVE_TOOLS {
            return Err("too many requested tools".into());
        }
        state.permitted(owner, names.iter().map(String::as_str));
        let grants = &state.review.as_ref().unwrap().names[&owner];
        let allowed: Vec<_> = grants.iter().filter_map(|(n, a)| a.then_some(n)).collect();
        let current: Vec<_> = state
            .entries
            .iter()
            .filter(|e| e.owner == owner)
            .map(|e| e.token)
            .collect();
        Ok(serde_json::json!({"reviewed":true,"allowed":allowed,"current":current}))
    }
    /// Change exactly the names confirmed by the controller. Revoke token
    /// admission before the asynchronous catalog refresh can run.
    pub fn review_names(
        &self,
        expected: u64,
        owner: u64,
        names: &[String],
        allow: bool,
    ) -> Result<(), String> {
        let unique: BTreeSet<_> = names.iter().collect();
        if names.is_empty() || unique.len() != names.len() {
            return Err("invalid live tool names".into());
        }
        let mut state = self
            .inner
            .lock()
            .map_err(|_| "live tool lock unavailable")?;
        if !state.is_active() || !state.owners.contains(&owner) {
            return Err("stale live registration".into());
        }
        let review = state.review.as_mut().ok_or("live review unavailable")?;
        if expected != review.revision {
            return Err("live review changed, refresh before editing".into());
        }
        let grants = review
            .names
            .get_mut(&owner)
            .ok_or("unknown live registration")?;
        if names.iter().any(|name| grants.get(name) != Some(&!allow)) {
            return Err("unknown or changed live tool".into());
        }
        for name in names {
            grants.insert(name.clone(), allow);
        }
        review.revision += 1;
        if !allow {
            state
                .entries
                .retain(|e| e.owner != owner || !unique.contains(&e.tool.tool.name));
            state.bytes = state.entries.iter().map(|e| e.bytes).sum();
            self.revision.fetch_add(1, Ordering::AcqRel);
            drop(state);
            self.notify();
        }
        Ok(())
    }
}
