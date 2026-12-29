//! Shared branch walks and query candidate selection. No payload is inspected.
use super::*;
use crate::session::types::TranscriptPageQuery;
use rpi_agent::ToolResultContextRetention;

pub(crate) struct ContextUsageSelection {
    pub indices: Vec<usize>,
    pub message_offset: usize,
    pub message_count: usize,
    /// Newest first. Each pair carries the intervening assistant count and a
    /// directive-bearing entry before the latest measured usage.
    pub earlier_directives: Vec<(u8, usize)>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct QueryAncestry {
    transcript: Option<usize>,
    transcript_count: usize,
    context: Option<usize>,
    // Length of the default context projection since the latest compaction.
    context_count: usize,
    tool_result_context: bool,
    has_context_edits: bool,
}

impl QueryAncestry {
    pub(super) fn extend(
        entries: &[Self],
        parent: Option<usize>,
        meta: &EntryMeta,
        index: usize,
    ) -> Self {
        let mut ancestry = parent.map_or_else(Self::default, |parent| entries[parent]);
        if meta.is_transcript() {
            ancestry.transcript = Some(index);
            ancestry.transcript_count += 1;
        }
        if meta.custom_type.as_deref() == Some(crate::session::context_edits::TYPE) {
            ancestry.has_context_edits = true;
        }
        if meta.context_message_count > 0 {
            ancestry.context = Some(index);
            if meta.kind == "compaction" {
                ancestry.context_count = 0;
                ancestry.has_context_edits = false;
                ancestry.tool_result_context = false;
            }
            ancestry.tool_result_context |= meta.tool_result_context;
            ancestry.context_count = ancestry
                .context_count
                .saturating_add(meta.context_message_count);
        }
        ancestry
    }
}

impl<P: Clone> IndexedState<P> {
    pub(crate) fn entry_index(&self, id: &str) -> Option<usize> {
        self.entries_by_id.get(id).copied()
    }
    pub(crate) fn nearest_transcript(&self, id: &str) -> Option<usize> {
        self.transcript_at(self.entry_index(id)?)
    }

    pub(super) fn transcript_at(&self, index: usize) -> Option<usize> {
        self.query_ancestry[index].transcript
    }

    pub(super) fn previous_transcript(&self, index: usize) -> Option<usize> {
        self.parent_ancestry(index).transcript
    }

    fn ancestry_at(&self, leaf: Option<&str>) -> SessionResult<QueryAncestry> {
        match leaf {
            Some(id) => self
                .entry_index(id)
                .map(|index| self.query_ancestry[index])
                .ok_or_else(|| SessionError::not_found(format!("Entry not found: {id}"))),
            None => Ok(QueryAncestry::default()),
        }
    }

    fn parent_ancestry(&self, index: usize) -> QueryAncestry {
        self.metadata[index]
            .parent_id()
            .and_then(|id| self.entry_index(id))
            .map_or_else(QueryAncestry::default, |index| self.query_ancestry[index])
    }

    pub(crate) fn transcript_indices(
        &self,
        leaf: Option<&str>,
        query: &TranscriptPageQuery,
    ) -> SessionResult<(Vec<usize>, usize, bool)> {
        let ancestry = self.ancestry_at(leaf)?;
        let mut next = ancestry.transcript;
        if let Some(id) = &query.before_id {
            let missing = || SessionError::invalid_query(format!("beforeId not found: {id}"));
            let cursor = self
                .entry_index(id)
                .filter(|&index| self.metadata[index].is_transcript())
                .ok_or_else(missing)?;
            // Entries are append-ordered, so passing the cursor rules out
            // ancestry on this lane even when it exists on a sibling branch.
            while let Some(index) = next.filter(|&index| index > cursor) {
                next = self.previous_transcript(index);
            }
            if next != Some(cursor) {
                return Err(missing());
            }
            next = self.previous_transcript(cursor);
        }
        let mut rows = Vec::new();
        while let Some(index) = next.filter(|_| rows.len() < query.limit.max(1)) {
            rows.push(index);
            next = self.previous_transcript(index);
        }
        rows.reverse();
        Ok((rows, ancestry.transcript_count, next.is_some()))
    }

    pub(crate) fn has_context_edits(&self, leaf: &str) -> SessionResult<bool> {
        Ok(self.ancestry_at(Some(leaf))?.has_context_edits)
    }

    pub(crate) fn context_usage_selection(
        &self,
        leaf: Option<&str>,
    ) -> SessionResult<ContextUsageSelection> {
        let ancestry = self.ancestry_at(leaf)?;
        let mut next = ancestry.context;
        let mut indices = Vec::new();
        let mut message_offset = 0;
        let mut earlier_directives = Vec::new();
        while let Some(index) = next {
            let entry = &self.metadata[index];
            indices.push(index);
            if entry.kind == "compaction" {
                break;
            }
            let parent = self.parent_ancestry(index);
            if entry.is_context_usage_anchor() {
                message_offset = parent.context_count;
                earlier_directives = self.earlier_context_directives(parent);
                break;
            }
            next = parent.context;
        }
        indices.reverse();
        Ok(ContextUsageSelection {
            indices,
            message_offset,
            message_count: ancestry.context_count,
            earlier_directives,
        })
    }

    fn earlier_context_directives(&self, mut ancestry: QueryAncestry) -> Vec<(u8, usize)> {
        let mut selected = Vec::new();
        let mut total_turns = 0;
        let mut skipped_turns = 0;
        while let Some(index) = ancestry.context.filter(|_| ancestry.tool_result_context) {
            let entry = &self.metadata[index];
            if entry.tool_result_context {
                selected.push((std::mem::take(&mut skipped_turns), index));
            }
            if entry.kind == "compaction" {
                break;
            }
            if entry
                .stop_reason
                .as_ref()
                .is_some_and(ToolResultContextRetention::counts_as_turn)
            {
                total_turns += 1;
                if total_turns > ToolResultContextRetention::MAX_ADDITIONAL_TURNS {
                    break;
                }
                skipped_turns += 1;
            }
            ancestry = self.parent_ancestry(index);
        }
        selected
    }

    pub(crate) fn metadata(&self) -> &[EntryMeta] {
        &self.metadata
    }
    pub(crate) fn entry_meta(&self, index: usize) -> Option<&EntryMeta> {
        self.metadata.get(index)
    }
    pub(crate) fn payload(&self, index: usize) -> Option<&P> {
        self.entries.get(index)
    }
    /// Replace a cold reference with a hydrated payload without touching facts.
    pub(crate) fn payload_mut(&mut self, index: usize) -> Option<&mut P> {
        self.entries.get_mut(index)
    }
    pub(crate) fn records(&self) -> &[LaneRecord] {
        &self.records
    }

    /// Newest to oldest, inclusive of the first bound, preserving eager errors.
    pub(crate) fn walk_to_root(
        &self,
        start: Option<&str>,
        bounds: &BranchBounds,
    ) -> SessionResult<Vec<usize>> {
        let mut path = Vec::new();
        self.visit_branch(start, bounds, |index| {
            path.push(index);
            true
        })?;
        Ok(path)
    }

    // Entries are validated and indexed at insertion and restore. A visitor
    // may stop once it has resolved a query on this branch.
    fn visit_branch(
        &self,
        start: Option<&str>,
        bounds: &BranchBounds,
        mut visit: impl FnMut(usize) -> bool,
    ) -> SessionResult<()> {
        let mut next_id = start;
        // Live appends and both restore paths require a parent to precede its
        // child. A non-decreasing edge is invalid and also catches every cycle.
        let mut upper = self.metadata.len();
        while let Some(id) = next_id.take() {
            let index = self
                .entry_index(id)
                .ok_or_else(|| SessionError::not_found(format!("Entry not found: {id}")))?;
            let current = &self.metadata[index];
            if index >= upper {
                return Err(SessionError::invalid_entry(format!(
                    "Session branch contains a cycle at {}",
                    current.id()
                )));
            }
            upper = index;
            let reached = bounds.stop_at_id.as_deref() == Some(current.id())
                || bounds.stop_at_type.is_some_and(|kind| kind == current.kind)
                || current.parent_id().is_none();
            if !visit(index) || reached {
                break;
            }
            next_id = current.parent_id();
        }
        Ok(())
    }

    pub(crate) fn branch_ancestry(
        &self,
        bounds: &BranchBounds,
        start: &str,
    ) -> SessionResult<Vec<crate::session::types::EntryAncestry>> {
        Ok(self
            .walk_to_root(Some(start), bounds)?
            .into_iter()
            .map(|index| {
                let meta = &self.metadata[index];
                crate::session::types::EntryAncestry {
                    id: meta.id.clone(),
                    parent_id: meta.parent_id.clone(),
                }
            })
            .collect())
    }

    /// Ordered metadata candidates. Payload-only tool/outbox filters defer
    /// the limit until callers can count fully matched entries.
    pub(crate) fn select_entry_indices(
        &self,
        query: &EntryQuery,
        branch: Option<(&BranchBounds, &str)>,
    ) -> SessionResult<Vec<usize>> {
        validate_limit(query.limit)?;
        let order = query.order.unwrap_or_default();
        let matches = |&index: &usize| self.metadata[index].matches_query(query);
        let limit = if query.tool_call_id.is_some() || query.outbox_key.is_some() {
            usize::MAX
        } else {
            query.limit.unwrap_or(usize::MAX)
        };

        if let Some((bounds, start)) = branch {
            // Exact IDs are unique, but a global index hit alone doesn't
            // establish branch membership. Stop when the walk reaches or
            // passes that row. Bounded oldest-first has special semantics.
            if let Some(id) = query.entry_id.as_deref().filter(|_| {
                order == EntryOrder::NewestFirst
                    || (bounds.stop_at_id.is_none() && bounds.stop_at_type.is_none())
            }) {
                let target = self.entry_index(id).filter(matches);
                let mut found = None;
                self.visit_branch(Some(start), bounds, |index| {
                    if target == Some(index) {
                        found = target;
                    }
                    target.is_some_and(|row| index > row)
                })?;
                return Ok(found.into_iter().collect());
            }
            if order == EntryOrder::NewestFirst {
                let mut rows = Vec::new();
                self.visit_branch(Some(start), bounds, |index| {
                    if matches(&index) {
                        rows.push(index);
                    }
                    rows.len() < limit
                })?;
                return Ok(rows);
            }
            let mut path = self.walk_to_root(Some(start), bounds)?;
            path.reverse();
            // Preserve the existing oldest-first inclusive-bound semantics.
            if let Some(end) = path.iter().position(|&index| {
                let meta = &self.metadata[index];
                bounds.stop_at_id.as_deref() == Some(meta.id())
                    || bounds.stop_at_type.is_some_and(|kind| kind == meta.kind)
            }) {
                path.truncate(end + 1);
            }
            path.retain(matches);
            path.truncate(limit);
            return Ok(path);
        }

        if let Some(id) = query.entry_id.as_deref() {
            return Ok(self.entry_index(id).filter(matches).into_iter().collect());
        }

        let indices = 0..self.metadata.len();
        Ok(match order {
            EntryOrder::OldestFirst => indices.filter(matches).take(limit).collect(),
            EntryOrder::NewestFirst => indices.rev().filter(matches).take(limit).collect(),
        })
    }

    pub(crate) fn log_items(&self, options: &LogOptions) -> SessionResult<Vec<&StoredLogItem>> {
        validate_limit(options.limit)?;
        Ok(self
            .log
            .iter()
            .filter(|item| {
                let seq = match item {
                    StoredLogItem::Entry(index) => self.metadata[*index].seq,
                    StoredLogItem::Record(index) => self.records[*index].seq(),
                    StoredLogItem::Other(item) => item.seq(),
                };
                options.after_seq.is_none_or(|after| seq > after)
            })
            .take(options.limit.unwrap_or(usize::MAX))
            .collect())
    }
}
