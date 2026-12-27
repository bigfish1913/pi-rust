//! Host-authorized roots can wait for pending publications. Only CodeMode
//! exposes a manual wait. A hint never selects a registration or a token.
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
        if self.code_entry || self.input_discovery {
            let _ = self.discovery.resolve.set(resolve);
        }
    }
    /// Bind an invocation to the generations connecting at its start.
    pub fn set_pending_namespace_provider(&self, source: Arc<Source>) {
        if self.code_entry {
            self.capture_pending(source);
        }
    }
    /// Pin connecting generations before dispatching an authorized hint callback.
    /// The ordinary tool has no public pending list or manual wait operation.
    pub fn capture_pending_hints(&self, source: Arc<Source>) {
        if self.input_discovery {
            self.capture_pending(source);
        }
    }
    fn capture_pending(&self, source: Arc<Source>) {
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
        if !self.code_entry || initial.is_empty() {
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
    /// Await only eligible publications selected by a host-authorized callback.
    /// All matches share the invocation's deadline. One slow connection must
    /// not prevent an already-ready namespace from being imported.
    pub async fn await_hints(&self, hints: &Value) -> Result<(), String> {
        let words = match hints {
            Value::String(all) if all == "all" => None,
            Value::Array(words)
                if words.len() <= 256
                    && words.iter().all(|v| {
                        v.as_str().is_some_and(|w| {
                            !w.is_empty() && w.len() <= 200 && !w.contains(char::is_control)
                        })
                    }) =>
            {
                Some(words)
            }
            _ => return Err("invalid discovery hints".into()),
        };
        let Some((_, initial)) = self.discovery.source.get().filter(|_| self.input_discovery)
        else {
            return Ok(());
        };
        let matches = initial.iter().filter(|item| {
            let ns = &item.namespace;
            let member = |name: &str| {
                name.strip_prefix(&ns.name)
                    .is_some_and(|s| s.starts_with("__") && s.len() > 2)
            };
            self.reachable
                .as_ref()
                .is_none_or(|names| names.iter().any(|n| member(n)))
                && words.is_none_or(|words| {
                    words
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|word| ns.matches(word) || member(word))
                })
        });
        self.wait_for_publications(matches.collect(), 5000).await?;
        Ok(())
    }

    pub(super) async fn wait_namespace(&self, args: &Value) -> Result<Value, String> {
        let name = args["name"].as_str().ok_or("missing namespace")?;
        let generation = args["generation"]
            .as_u64()
            .ok_or("missing namespace generation")?;
        let timeout = integer(args, "timeoutMs", 2000, 1, 5000)?;
        let (_, initial) = self.discovery.source.get().ok_or("discovery unavailable")?;
        let expected = initial
            .iter()
            .find(|e| e.namespace.name == name && e.generation == generation)
            .ok_or("unknown pending namespace")?;
        let status = self.wait_for_publications(vec![expected], timeout).await?;
        Ok(json!({"status":status}))
    }

    // One snapshot per tick, even for `all`. The single-entry CodeMode call
    // consumes the final status. Hint callers only consume the imported tools.
    async fn wait_for_publications(
        &self,
        mut pending: Vec<&PendingNamespace>,
        timeout: u64,
    ) -> Result<&'static str, String> {
        if pending.is_empty() {
            return Ok("ready");
        }
        let (source, _) = self.discovery.source.get().ok_or("discovery unavailable")?;
        let resolve = self
            .discovery
            .resolve
            .get()
            .ok_or("live catalog unavailable")?;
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
                return Ok("timeout");
            }
            let current = source();
            let mut resolved = None;
            let mut status = "retired";
            pending.retain(|expected| {
                let Some(entry) = expected.current(&current) else {
                    return false;
                };
                let tokens = match &entry.publication {
                    Publication::Connecting => return true,
                    Publication::Failed => {
                        status = "failed";
                        return false;
                    }
                    Publication::Ready(tokens) => tokens,
                };
                let Some(tools) = resolved.get_or_insert_with(|| resolve()) else {
                    return false;
                };
                let name = &expected.namespace.name;
                let candidates = tools
                    .iter()
                    .filter(|t| {
                        t.schema()
                            .name
                            .strip_prefix(name)
                            .is_some_and(|s| s.starts_with("__") && s.len() > 2)
                            && t.live_registration_owner() == Some(expected.owner)
                            && t.live_registration_token()
                                .is_some_and(|id| tokens.contains(&id))
                            && t.namespace().is_some_and(|n| n.name == *name)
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
                    .collect::<Vec<_>>();
                // The live tool refresh can trail the ready notification.
                if candidates.is_empty() && !tokens.is_empty() {
                    return true;
                }
                // Resolve outside the registry lock, then verify that the
                // same generation still owns the publication before import.
                if expected.current(&source()).map(|e| &e.publication) != Some(&entry.publication) {
                    return false;
                }
                if self.signal.is_cancelled()
                    || self.terminated.load(Ordering::SeqCst)
                    || tokio::time::Instant::now() >= deadline
                {
                    return true;
                }
                let mut added = self.discovery.added.lock().unwrap();
                for tool in candidates {
                    let context = added.get_or_insert_with(|| self.context.clone());
                    if !context
                        .tools
                        .iter()
                        .any(|old| old.schema().name == tool.schema().name)
                    {
                        Arc::make_mut(context).tools.push(tool.clone());
                    }
                }
                status = "ready";
                false
            });
            if pending.is_empty() {
                return Ok(status);
            }
            tokio::select! {
                _=self.signal.cancelled()=>return Err("parent invocation is no longer active".into()),
                _=tokio::time::sleep_until(deadline)=>return Ok("timeout"),
                _=tokio::time::sleep(Duration::from_millis(25))=>{}
            }
        }
    }
}
