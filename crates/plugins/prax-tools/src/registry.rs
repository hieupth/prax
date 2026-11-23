//! The registry core: definitions, generations, snapshots, guarded
//! resolution.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use prax_contract::error::Error;
use prax_contract::llm::ToolSchema;
use prax_contract::tool::{Generation, Provenance, ToolSnapshot};

/// The tool seam — definition, implementation trait, retire token,
/// resolved tool, contract registry seam — lives in the CONTRACT layer
/// (`prax_contract::tool`) so tool crates implement ONE interface and
/// never depend on the tools plugin (audit V-07). Re-exported here so
/// every existing import path keeps working.
pub use prax_contract::tool::{Registration, ResolvedTool, ToolDefinition, ToolImpl};

/// One registered tool: its definition, its implementation, and the
/// generation it was admitted at (a retire token must name it exactly).
struct Registered {
    definition: ToolDefinition,
    implementation: Arc<dyn ToolImpl>,
    generation: Generation,
}

type ToolMap = BTreeMap<String, Registered>;

struct Inner {
    generation: AtomicU64,
    tools: RwLock<ToolMap>,
}

/// The tool registry service (`prax/tool-registry`).
pub struct ToolRegistryService {
    inner: Inner,
}

impl std::fmt::Debug for ToolRegistryService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tools = self.inner.tools.read().expect("registry lock poisoned");
        f.debug_struct("ToolRegistryService")
            .field("tools", &tools.keys().collect::<Vec<_>>())
            .field("generation", &self.inner.generation.load(Ordering::SeqCst))
            .finish()
    }
}

impl cordis_core::Service for ToolRegistryService {
    const NAME: &'static str = <prax_contract::service::ToolRegistry as cordis_core::Service>::NAME;
}

impl Default for ToolRegistryService {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistryService {
    /// An empty registry at generation 0.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Inner {
                generation: AtomicU64::new(0),
                tools: RwLock::new(BTreeMap::new()),
            },
        }
    }

    /// Register a tool implementation. Refused when the name is taken
    /// (retire the old one first); a successful registration bumps the
    /// generation so older snapshots stop resolving.
    ///
    /// # Errors
    ///
    /// [`Error::Conflict`] when the name already exists.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    pub fn register(&self, tool: Arc<dyn ToolImpl>) -> Result<Registration, Error> {
        let definition = tool.definition();
        let key = definition.name.to_string();
        let mut tools = self.inner.tools.write().expect("registry lock poisoned");
        if tools.contains_key(&key) {
            return Err(Error::Conflict {
                reason: prax_contract::error::SafeString(format!(
                    "tool `{key}` is already registered"
                )),
            });
        }
        let generation = Generation(self.inner.generation.fetch_add(1, Ordering::SeqCst));
        tools.insert(
            key.clone(),
            Registered {
                definition,
                implementation: tool,
                generation,
            },
        );
        Ok(Registration {
            name: key,
            generation,
        })
    }

    /// Remove exactly the registration this token describes: the token's
    /// generation must match the registration currently living under the
    /// token's name. A stale token — one whose registration was already
    /// retired and possibly replaced — removes NOTHING, so an old token
    /// can never retire a newer registration it never described.
    /// Unknown names are ignored (idempotent retire); any removal bumps
    /// the generation.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    pub fn retire(&self, token: &Registration) {
        let mut tools = self.inner.tools.write().expect("registry lock poisoned");
        let current = tools
            .get(&token.name)
            .is_some_and(|registered| registered.generation == token.generation);
        if current {
            tools.remove(&token.name);
            self.inner.generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Freeze the current admitted set into an immutable snapshot.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    #[must_use]
    pub fn snapshot(&self) -> ToolSnapshot {
        let tools = self.inner.tools.read().expect("registry lock poisoned");
        let schemas = tools
            .values()
            .map(|registered| ToolSchema {
                name: registered.definition.name.clone(),
                description: registered.definition.description.clone(),
                parameters: registered.definition.parameters.clone(),
            })
            .collect();
        ToolSnapshot {
            generation: Generation(self.inner.generation.load(Ordering::SeqCst)),
            version: 1,
            schemas,
        }
    }

    /// Resolve one tool through a snapshot: the name must exist **and**
    /// the snapshot generation must be current. Anything else is
    /// `StaleGeneration` — fail closed rather than dispatch what the model
    /// never saw.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    ///
    /// # Errors
    ///
    /// [`Error::StaleGeneration`] when the snapshot is out of date or the
    /// name is unknown.
    pub fn resolve(&self, snapshot: &ToolSnapshot, name: &str) -> Result<ResolvedTool, Error> {
        // ONE lock scope for the pair (generation, map): the two reads
        // must not straddle a registration. In the old shape a
        // register/retire landing between the atomic load and the lock
        // slipped a tool in under the stale snapshot's identity — the
        // model never saw that tool, so the dispatch must fail closed
        // instead. `register` and `retire` bump the generation while
        // holding the write lock, so a generation read under the read
        // lock always describes exactly this map.
        let tools = self.inner.tools.read().expect("registry lock poisoned");
        let current = Generation(self.inner.generation.load(Ordering::SeqCst));
        if snapshot.generation != current {
            return Err(Error::StaleGeneration {
                expected: snapshot.generation,
            });
        }
        let registered = tools.get(name).ok_or_else(|| Error::StaleGeneration {
            // Unknown names surface as stale on purpose: the caller's
            // snapshot does not describe reality.
            expected: snapshot.generation,
        })?;
        Ok(ResolvedTool {
            definition: registered.definition.clone(),
            implementation: Arc::clone(&registered.implementation),
        })
    }
}

/// The concrete registry AS the contract seam: consumers register,
/// snapshot, and resolve through `prax_contract::tool::ToolRegistry`,
/// so they never name this type (the plugin publishes the
/// `ToolRegistrySlot` wrapper instead). The inherent methods stay —
/// same-crate tests and the executor build on them directly.
impl prax_contract::tool::ToolRegistry for ToolRegistryService {
    fn register(&self, tool: Arc<dyn ToolImpl>) -> Result<Registration, Error> {
        ToolRegistryService::register(self, tool)
    }

    fn snapshot(&self) -> ToolSnapshot {
        ToolRegistryService::snapshot(self)
    }

    fn resolve(&self, snapshot: &ToolSnapshot, name: &str) -> Result<ResolvedTool, Error> {
        ToolRegistryService::resolve(self, snapshot, name)
    }
}

/// Provenance stamp helpers for tool implementations.
#[must_use]
pub fn provider_provenance(provider: &str) -> Provenance {
    Provenance {
        provider: provider.to_owned(),
        operation: None,
        policy: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::tool::{NamespacedName, Scheduling, ToolOutcome};

    struct Noop {
        name: NamespacedName,
        scheduling: Scheduling,
    }

    impl ToolImpl for Noop {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition::new(self.name.clone(), "test tool", serde_json::json!({}))
                .with_scheduling(self.scheduling)
        }
        fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
            ToolOutcome::Failed {
                error: Error::InvalidInput {
                    detail: prax_contract::error::SafeString("not implemented".to_owned()),
                },
                content: Vec::new(),
            }
        }
    }

    fn tool(namespace: &str, name: &str) -> Arc<Noop> {
        Arc::new(Noop {
            name: NamespacedName {
                namespace: namespace.to_owned(),
                name: name.to_owned(),
            },
            scheduling: Scheduling::Parallel,
        })
    }

    #[test]
    fn duplicate_names_are_refused_until_retired() {
        let registry = ToolRegistryService::new();
        registry.register(tool("t", "one")).expect("first wins");
        let duplicate = registry.register(tool("t", "one"));
        assert!(
            matches!(duplicate, Err(Error::Conflict { .. })),
            "second registration of the same name must conflict"
        );
    }

    #[test]
    fn snapshots_freeze_and_stale_fails_closed() {
        let registry = ToolRegistryService::new();
        let token = registry.register(tool("t", "one")).expect("registers");
        let frozen = registry.snapshot();
        assert!(registry.resolve(&frozen, "t/one").is_ok());

        // Any change bumps the generation; the frozen snapshot stops
        // resolving — the model never saw this new reality.
        registry.retire(&token);
        let stale = registry.resolve(&frozen, "t/one");
        assert!(
            matches!(stale, Err(Error::StaleGeneration { .. })),
            "stale snapshot must fail closed"
        );
    }

    #[test]
    fn a_stale_retire_token_never_removes_a_newer_registration() {
        let registry = ToolRegistryService::new();
        let first = registry.register(tool("t", "one")).expect("registers");
        registry.retire(&first);
        let second = registry
            .register(tool("t", "one"))
            .expect("the name is free again");
        assert_ne!(
            first.generation, second.generation,
            "a replacement registration is a new generation"
        );

        // The stale token names the RETIRED registration. It must not
        // remove the newer registration now living under the same name.
        registry.retire(&first);
        assert_eq!(
            registry.snapshot().schemas.len(),
            1,
            "the stale token must not retire the registration that replaced its own"
        );
        assert!(
            registry.resolve(&registry.snapshot(), "t/one").is_ok(),
            "the replacement registration still resolves"
        );
    }

    #[test]
    fn retire_is_idempotent_and_scoped() {
        let registry = ToolRegistryService::new();
        let one = registry.register(tool("t", "one")).expect("registers");
        registry.register(tool("t", "two")).expect("registers");
        registry.retire(&one);
        registry.retire(&one); // second retire: no-op
        assert_eq!(registry.snapshot().schemas.len(), 1, "only `t/two` remains");
    }

    #[test]
    fn resolve_never_returns_a_registration_the_snapshot_never_saw() {
        // Round 3: resolve loaded the generation BEFORE taking the map
        // lock, so a registration landing in that gap slipped in under
        // the stale snapshot's identity — a tool the model never saw
        // could resolve. The generation and the map must be read under
        // ONE lock scope.
        let registry = Arc::new(ToolRegistryService::new());
        registry.register(tool("t", "one")).expect("registers");
        let frozen = registry.snapshot();
        assert_eq!(frozen.schemas.len(), 1, "the snapshot carries one tool");

        // A writer mid-register: it holds the map's write lock and is
        // about to insert the new tool and bump the generation. The
        // resolver parks behind that lock.
        let mut writer = registry
            .inner
            .tools
            .write()
            .expect("registry lock poisoned");

        let (sender, receiver) = std::sync::mpsc::channel();
        let resolver_registry = Arc::clone(&registry);
        let resolver = std::thread::spawn(move || {
            let resolved = resolver_registry.resolve(&frozen, "t/two");
            sender.send(resolved).expect("resolver reports its result");
        });
        // The resolver cannot complete while the write lock is held;
        // give it time to reach its generation load (the old code's
        // gap) before the writer mutates.
        std::thread::sleep(std::time::Duration::from_millis(50));

        // The writer's mutation — exactly what `register` does — done
        // by hand because `register` would deadlock on the held lock.
        let newcomer = tool("t", "two");
        writer.insert(
            "t/two".to_owned(),
            Registered {
                definition: newcomer.definition(),
                implementation: newcomer,
                generation: Generation(registry.inner.generation.load(Ordering::SeqCst) + 1),
            },
        );
        registry.inner.generation.fetch_add(1, Ordering::SeqCst);
        drop(writer);

        resolver.join().expect("resolver joins");
        let verdict = receiver.recv().expect("the resolver reported exactly once");
        assert!(
            matches!(verdict, Err(Error::StaleGeneration { .. })),
            "a tool the frozen snapshot never carried must fail closed even \
             when its registration lands between the generation check and \
             the lookup: {verdict:?}"
        );
    }

    #[test]
    fn scheduling_is_carried_by_definition() {
        let registry = ToolRegistryService::new();
        registry
            .register(Arc::new(Noop {
                name: NamespacedName {
                    namespace: "t".to_owned(),
                    name: "critical".to_owned(),
                },
                scheduling: Scheduling::Exclusive,
            }))
            .expect("registers");
        let resolved = registry
            .resolve(&registry.snapshot(), "t/critical")
            .expect("resolves");
        assert_eq!(resolved.definition.scheduling, Scheduling::Exclusive);
    }
}
