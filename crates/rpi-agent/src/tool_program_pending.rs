//! Only a recognized root program can wait for a publication. Neither the guest
//! nor a delayed name lookup can substitute a different registration or token.
use super::*;
use crate::{AgentTool, LiveToolExposure, ToolNamespace};
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Publication {
    Connecting,
    Ready(Vec<i32>),
    Failed,
}
#[derive(Clone, Debug)]
pub struct PendingNamespace {
    pub owner: u64,
    pub generation: u64,
    pub namespace: ToolNamespace,
    pub publication: Publication,
}
impl PendingNamespace {
    fn current<'a>(&self, entries: &'a [Self]) -> Option<&'a Self> {
        let mut found = None;
        for entry in entries
            .iter()
            .filter(|e| e.namespace.name == self.namespace.name)
        {
            if entry.owner == self.owner && entry.generation == self.generation {
                found = Some(entry);
            } else if entry.publication != Publication::Failed {
                return None;
            }
        }
        found
    }

    pub fn listing(&self) -> Value {
        json!({"namespace":self.namespace.listing(),"generation":self.generation,"status":"connecting"})
    }
}
type Source = dyn Fn() -> Vec<PendingNamespace> + Send + Sync;
type Resolver = dyn Fn() -> Option<Vec<Arc<dyn AgentTool>>> + Send + Sync;
#[derive(Default)]
pub(super) struct Discovery {
    source: OnceLock<(Arc<Source>, Vec<PendingNamespace>)>,
    resolve: OnceLock<Arc<Resolver>>,
    added: Mutex<Option<Arc<AgentContext>>>,
    deadline: OnceLock<tokio::time::Instant>,
}
impl ToolProgram {
    /// Installed only for automatic live selection. A retired session returns `None`.
    pub fn bind_live_catalog(&self, resolve: Arc<Resolver>) {
        if self.code_entry {
            let _ = self.discovery.resolve.set(resolve);
        }
    }
    /// Bind an invocation to the generations connecting at its start.
    pub fn set_pending_namespace_provider(&self, source: Arc<Source>) {
        if self.discovery.resolve.get().is_some() {
            self.discovery.source.get_or_init(|| {
                let initial =
                    source()
                        .into_iter()
                        .filter(|e| {
                            e.publication == Publication::Connecting
                                && !self.context.tools.iter().any(|t| {
                                    t.namespace().is_some_and(|n| n.name == e.namespace.name)
                                })
                        })
                        .collect();
                (source, initial)
            });
        }
    }
    pub(super) fn effective_context(&self) -> Arc<AgentContext> {
        if self.discovery.source.get().is_none() {
            return self.context.clone();
        }
        self.discovery
            .added
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| self.context.clone())
    }
    pub(super) fn pending_list(&self, context: &AgentContext) -> Vec<Value> {
        let Some((source, initial)) = self.discovery.source.get() else {
            return vec![];
        };
        if initial.is_empty() {
            return vec![];
        }
        let current = source();
        // Keep a ready entry visible until its exact publication has been
        // imported. A list/execute race must not lose the wait handle.
        initial
            .iter()
            .filter(|e| {
                e.current(&current).is_some_and(|c| match &c.publication {
                    Publication::Connecting => true,
                    Publication::Ready(tokens) => !tokens.is_empty(),
                    Publication::Failed => false,
                }) && !context.tools.iter().any(|t| {
                    t.live_registration_owner() == Some(e.owner)
                        && t.namespace().is_some_and(|n| n.name == e.namespace.name)
                })
            })
            .map(PendingNamespace::listing)
            .collect()
    }
    pub(super) async fn wait_namespace(&self, args: &Value) -> Result<Value, String> {
        let name = args["name"].as_str().ok_or("missing namespace")?;
        let generation = args["generation"]
            .as_u64()
            .ok_or("missing namespace generation")?;
        let timeout = integer(args, "timeoutMs", 2000, 1, 5000)?;
        let (source, initial) = self.discovery.source.get().ok_or("discovery unavailable")?;
        let resolve = self
            .discovery
            .resolve
            .get()
            .ok_or("live catalog unavailable")?;
        let expected = initial
            .iter()
            .find(|e| e.namespace.name == name && e.generation == generation)
            .ok_or("unknown pending namespace")?;
        let now = tokio::time::Instant::now();
        let budget = self
            .discovery
            .deadline
            .get_or_init(|| now + Duration::from_secs(5));
        let deadline = (*budget).min(now + Duration::from_millis(timeout));
        loop {
            if self.signal.is_cancelled() || self.terminated.load(Ordering::SeqCst) {
                return Err("parent invocation is no longer active".into());
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(json!({"status":"timeout"}));
            }
            let current = source();
            let Some(entry) = expected.current(&current) else {
                return Ok(json!({"status":"retired"}));
            };
            match &entry.publication {
                Publication::Failed => return Ok(json!({"status":"failed"})),
                Publication::Ready(tokens) => {
                    let Some(tools) = resolve() else {
                        return Ok(json!({"status":"retired"}));
                    };
                    let candidates: Vec<_> =
                        tools
                            .into_iter()
                            .filter(|t| {
                                t.schema().name.strip_prefix(name).is_some_and(|suffix| {
                                    suffix.starts_with("__") && suffix.len() > 2
                                }) && t.live_registration_owner() == Some(expected.owner)
                                    && t.live_registration_token()
                                        .is_some_and(|id| tokens.contains(&id))
                                    && t.namespace().is_some_and(|n| n.name == name)
                                    && matches!(
                                        t.exposure(),
                                        LiveToolExposure::Direct | LiveToolExposure::CodeMode
                                    )
                                    && t.default_active()
                                    && self.permits(t.as_ref())
                                    && !self.ancestors.contains(&t.schema().name)
                                    && !self
                                        .context
                                        .tools
                                        .iter()
                                        .any(|old| old.schema().name == t.schema().name)
                            })
                            .collect();
                    if !candidates.is_empty() || tokens.is_empty() {
                        if self.signal.is_cancelled() || self.terminated.load(Ordering::SeqCst) {
                            return Err("parent invocation is no longer active".into());
                        }
                        // Refreshes run outside the registry lock. Recheck the generation
                        // after resolving tools so a reconnect cannot satisfy an old wait.
                        let latest = source();
                        if expected.current(&latest).map(|e| &e.publication)
                            != Some(&entry.publication)
                        {
                            return Ok(json!({"status":"retired"}));
                        }
                        if tokio::time::Instant::now() >= deadline {
                            return Ok(json!({"status":"timeout"}));
                        }
                        let mut added = self.discovery.added.lock().unwrap();
                        for t in candidates {
                            let context = added.get_or_insert_with(|| self.context.clone());
                            if !context
                                .tools
                                .iter()
                                .any(|old| old.schema().name == t.schema().name)
                            {
                                Arc::make_mut(context).tools.push(t);
                            }
                        }
                        return Ok(json!({"status":"ready"}));
                    }
                }
                Publication::Connecting => {}
            }
            tokio::select! {
                _=self.signal.cancelled()=>return Err("parent invocation is no longer active".into()),
                _=tokio::time::sleep_until(deadline)=>return Ok(json!({"status":"timeout"})),
                _=tokio::time::sleep(Duration::from_millis(25))=>{}
            }
        }
    }
}
