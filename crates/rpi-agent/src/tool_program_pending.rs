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
    pub fn listing(&self) -> Value {
        json!({"namespace":self.namespace.listing(),"generation":self.generation,"status":"connecting"})
    }
}
type Source = dyn Fn() -> Vec<PendingNamespace> + Send + Sync;
type Resolver = dyn Fn() -> Vec<Arc<dyn AgentTool>> + Send + Sync;
#[derive(Default)]
pub(super) struct Discovery {
    source: OnceLock<(Arc<Source>, Vec<PendingNamespace>)>,
    resolve: OnceLock<Arc<Resolver>>,
    added: Mutex<Vec<Arc<dyn AgentTool>>>,
}
impl ToolProgram {
    /// Installed by the harness only when automatic live selection is enabled.
    pub fn bind_live_catalog(&self, resolve: Arc<Resolver>) {
        if self.ancestors.len() == 1 && self.reachability.is_some() {
            let _ = self.discovery.resolve.set(resolve);
        }
    }
    pub fn set_pending_namespace_provider(&self, source: Arc<Source>) {
        if self.code_entry && matches!(self.reachability, Some(crate::ToolReachability::All)) {
            self.capture_pending_hints(source);
        }
    }
    /// The host binds an input-hint callback before dispatching it. Only the
    /// recognized CodeMode entry also receives a public pending list.
    pub fn capture_pending_hints(&self, source: Arc<Source>) {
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
        let added = self.discovery.added.lock().unwrap();
        if added.is_empty() {
            return self.context.clone();
        }
        let mut ctx = (*self.context).clone();
        ctx.tools.extend(added.iter().cloned());
        Arc::new(ctx)
    }
    pub(super) fn pending_list(&self) -> Vec<Value> {
        if !self.code_entry {
            return vec![];
        }
        let Some((source, initial)) = self.discovery.source.get() else {
            return vec![];
        };
        let current = source();
        // Keep a ready entry visible until its exact publication has been
        // imported. A list/execute race must not lose the wait handle.
        let added = self.discovery.added.lock().unwrap();
        initial
            .iter()
            .filter(|e| {
                current.iter().any(|c| {
                    c.generation == e.generation
                        && c.owner == e.owner
                        && c.publication != Publication::Failed
                }) && !current.iter().any(|other| {
                    other.namespace.name == e.namespace.name
                        && other.owner != e.owner
                        && other.publication != Publication::Failed
                }) && !added.iter().any(|t| {
                    t.live_registration_owner() == Some(e.owner)
                        && t.namespace().is_some_and(|n| n.name == e.namespace.name)
                })
            })
            .map(PendingNamespace::listing)
            .collect()
    }
    /// Wait only for registrations named in input. Failure to discover a
    /// candidate never retries an effect and never broadens the static scope.
    pub async fn await_hints(&self, hints: &Value) -> Result<(), String> {
        let words = match hints {
            Value::String(all) if all == "all" => None,
            Value::Array(words)
                if words.len() <= 256
                    && words
                        .iter()
                        .all(|v| v.as_str().is_some_and(|w| !w.is_empty() && w.len() <= 200)) =>
            {
                Some(words)
            }
            _ => return Err("invalid discovery hints".into()),
        };
        let Some((_, initial)) = self.discovery.source.get() else {
            return Ok(());
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        for item in initial {
            let namespace = &item.namespace;
            if words.is_some_and(|words| {
                !words.iter().filter_map(Value::as_str).any(|word| {
                    word.contains(&namespace.name)
                        || namespace.aliases.iter().any(|a| word.contains(a))
                })
            }) {
                continue;
            }
            if let Some(crate::ToolReachability::Names(names)) = &self.reachability {
                if !names.iter().any(|name| {
                    name.strip_prefix(&namespace.name)
                        .is_some_and(|suffix| suffix.starts_with("__"))
                }) {
                    continue;
                }
            }
            let remaining = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis();
            if remaining == 0 {
                break;
            }
            let args = json!({"name":namespace.name,"generation":item.generation,"timeoutMs":remaining as u64});
            self.wait_namespace(&args).await?;
        }
        Ok(())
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
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout);
        loop {
            if self.signal.is_cancelled() || self.terminated.load(Ordering::SeqCst) {
                return Err("parent invocation is no longer active".into());
            }
            let current = source();
            if current.iter().any(|e| {
                e.namespace.name == name
                    && e.owner != expected.owner
                    && e.publication != Publication::Failed
            }) {
                return Ok(json!({"status":"retired"}));
            }
            let Some(entry) = current.into_iter().find(|e| {
                e.owner == expected.owner && e.generation == generation && e.namespace.name == name
            }) else {
                return Ok(json!({"status":"retired"}));
            };
            match entry.publication {
                Publication::Failed => return Ok(json!({"status":"failed"})),
                Publication::Ready(tokens) => {
                    let candidates: Vec<_> =
                        resolve()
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
                        let mut added = self.discovery.added.lock().unwrap();
                        for t in candidates {
                            if !added.iter().any(|old| old.schema().name == t.schema().name) {
                                added.push(t);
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
