use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock, RwLock},
};

use futures::future::BoxFuture;
use tokio::sync::Mutex;

use crate::{
    Arguments, Error, Result, ServerCtx,
    schema::{
        CallToolResponse, CallToolResult, Cursor, Era, ListToolsResult, ServerNotification, Tool,
        ToolSchema,
    },
};

/// Read-only view used by visibility predicates.
pub struct ToolSetView<'a> {
    /// Snapshot of group state keyed by group name.
    groups: &'a HashMap<String, GroupSnapshot>,
    /// The context of the request that lists or calls the tool.
    context: &'a ServerCtx,
}

/// Boxed future returned by tool handlers registered with [`ToolSet::register`]
/// and [`ToolSet::register_with_visibility`].
pub type ToolFuture<'a> = BoxFuture<'a, Result<CallToolResult>>;

/// Boxed future returned by tool-call dispatch, as used by
/// [`ToolGroup::call`](crate::ToolGroup::call).
pub type ToolCallFuture<'a> = BoxFuture<'a, Result<CallToolResponse>>;

impl ToolSetView<'_> {
    /// Check whether a group is active in the current snapshot.
    pub fn is_group_active(&self, name: &str) -> bool {
        is_group_active_snapshot(self.groups, name)
    }

    /// Return the context of the request that lists or calls the tool.
    ///
    /// A modern server must list the same tools to every request with the
    /// same authorization, so a predicate may vary the set by the request's
    /// principal or extensions, and not by the requests before it.
    pub fn context(&self) -> &ServerCtx {
        self.context
    }
}

/// Controls when a tool appears in `list_tools`.
#[derive(Clone)]
pub enum Visibility {
    /// Tool is always visible.
    Always,
    /// Tool is visible only when the named group is active.
    Group(String),
    /// Tool is visible when the predicate returns true.
    ///
    /// Predicates are evaluated while the tool registry's read lock is held,
    /// so they must be fast and must not call back into the owning
    /// [`ToolSet`].
    When(Arc<dyn Fn(&ToolSetView) -> bool + Send + Sync>),
}

impl Visibility {
    /// Evaluate visibility for the current snapshot.
    fn is_visible(&self, view: &ToolSetView) -> bool {
        match self {
            Self::Always => true,
            Self::Group(name) => view.is_group_active(name),
            Self::When(predicate) => predicate(view),
        }
    }
}

/// Information about a tool group for introspection.
pub struct GroupInfo {
    /// Group identifier.
    pub name: String,
    /// Human-readable description of the group's purpose.
    pub description: String,
    /// Whether the group is currently active.
    pub active: bool,
    /// Parent group name, if this is a child group.
    pub parent: Option<String>,
    /// Number of tools registered to this group.
    pub tool_count: usize,
}

/// Configuration for group registration, hooks, and deactivator visibility.
pub struct GroupConfig {
    /// Group identifier.
    ///
    /// When a parent is provided, the name must be fully qualified under that
    /// parent.
    pub name: String,
    /// Human-readable description for UI/discovery.
    pub description: String,
    /// Optional parent group name to form a hierarchy.
    pub parent: Option<String>,
    /// Optional setup hook invoked before activation.
    pub on_activate: Option<ActivationHook>,
    /// Optional teardown hook invoked before deactivation.
    pub on_deactivate: Option<ActivationHook>,
    /// Whether to expose the `group.deactivate` tool.
    pub show_deactivator: bool,
}

/// Hook invoked during activation/deactivation.
pub type ActivationHook = Box<dyn Fn() -> BoxFuture<'static, Result<()>> + Send + Sync>;

/// Trait implemented by group structs (usually via `#[derive(Group)]`).
pub trait Group: GroupDispatch {
    /// Group configuration for this node.
    ///
    /// For derive-based groups, this should return the local path segment;
    /// registration will qualify it with parent groups.
    fn config(&self) -> GroupConfig;

    /// Local path segment name for this node.
    ///
    /// Dispatch consults the name on every routed call, so implementations
    /// should avoid building the full configuration here; `#[derive(Group)]`
    /// overrides this with the statically known name.
    fn name(&self) -> String {
        self.config().name
    }

    /// Register tools and child groups for this node.
    fn register(&self, toolset: &ToolSet, parent: Option<&str>) -> Result<()>
    where
        Self: Sized,
    {
        register_group(self, toolset, parent, None)
    }
}

/// Internal dispatch and tool registration hooks for groups.
#[doc(hidden)]
pub trait GroupDispatch {
    /// Register tools and child groups for this node.
    fn register_tools(&self, toolset: &ToolSet, group_name: &str) -> Result<()>;

    /// Dispatch a tool call relative to this group.
    fn call_tool<'a>(
        &'a self,
        ctx: &'a ServerCtx,
        name: &'a str,
        arguments: Option<Arguments>,
    ) -> ToolCallFuture<'a>;
}

/// Register a group under `parent`, with `segment` as its path segment, or
/// with its own name for `None`.
pub fn register_group<G: Group>(
    group: &G,
    toolset: &ToolSet,
    parent: Option<&str>,
    segment: Option<&str>,
) -> Result<()> {
    let mut config = group.config();
    let segment = segment.unwrap_or(&config.name);
    validate_group_segment(segment)?;
    config.name = ToolSet::qualified_name(parent.unwrap_or_default(), segment);
    config.parent = parent.map(str::to_owned);
    let name = config.name.clone();
    toolset.register_group(config)?;
    group.register_tools(toolset, &name)
}

/// Return the name of a tool relative to the group with the path segment
/// `segment`, or `None` for a tool outside it.
pub fn tool_in_group<'a>(name: &'a str, segment: &str) -> Option<&'a str> {
    name.strip_prefix(segment)?.strip_prefix('.')
}

/// Central registry and dispatcher.
#[derive(Clone, Default)]
pub struct ToolSet {
    /// Registered tools and handlers.
    tools: Arc<RwLock<HashMap<String, ToolEntry>>>,
    /// Tool group state and configuration.
    groups: ToolGroups,
    /// Outcome of macro-generated registration, recorded once per instance.
    registration: Arc<OnceLock<Result<()>>>,
}

impl ToolSet {
    /// Register a group definition.
    ///
    /// This registers the group configuration and auto activation tools.
    pub fn register_group(&self, config: GroupConfig) -> Result<()> {
        validate_group_path(&config.name)?;
        let name = config.name.clone();
        let mut auto_tools = vec![self.auto_tool(&config, true)];
        if config.show_deactivator {
            auto_tools.push(self.auto_tool(&config, false));
        }
        self.groups.register_group(config)?;
        self.register_auto_tools(auto_tools)
            .inspect_err(|_| self.groups.unregister_group(&name))
    }

    /// Register a mutual exclusion set.
    pub fn register_exclusion(&self, groups: &[&str]) -> Result<()> {
        self.groups.register_exclusion(groups)
    }

    /// Construct a fully-qualified tool name from a group path and base name.
    pub fn qualified_name(group: &str, base: &str) -> String {
        if group.is_empty() {
            base.to_string()
        } else {
            format!("{group}.{base}")
        }
    }

    /// Activate a group, and return whether the visible set changed.
    ///
    /// The caller announces a change: an operator with
    /// [`ServerHandle::send_server_notification`](crate::ServerHandle::send_server_notification)
    /// or
    /// [`ListenerHandle::send_server_notification`](crate::ListenerHandle::send_server_notification)
    /// and [`ServerNotification::tool_list_changed`], and a tool with
    /// [`Self::notify_list_changed`].
    pub async fn activate_group(&self, name: &str) -> Result<bool> {
        self.groups.set_active(name, true).await
    }

    /// Deactivate a group with its descendants, and return whether the
    /// visible set changed. The caller announces a change, as for
    /// [`Self::activate_group`].
    pub async fn deactivate_group(&self, name: &str) -> Result<bool> {
        self.groups.set_active(name, false).await
    }

    /// Check if a group is currently active.
    pub fn is_group_active(&self, name: &str) -> bool {
        self.groups.is_active(name)
    }

    /// List all groups with their current state.
    pub fn list_groups(&self) -> Vec<GroupInfo> {
        let tool_counts = self.group_tool_counts();
        let mut groups = self.groups.list_groups(&tool_counts);
        groups.sort_by(|a, b| a.name.cmp(&b.name));
        groups
    }

    /// Register a tool into the root group (always visible).
    pub fn register<F>(&self, name: &str, tool: Tool, handler: F) -> Result<()>
    where
        F: for<'a> Fn(&'a ServerCtx, Option<Arguments>) -> ToolFuture<'a> + Send + Sync + 'static,
    {
        self.register_with_visibility(name, tool, Visibility::Always, handler)
    }

    /// Register a tool with explicit visibility.
    pub fn register_with_visibility<F>(
        &self,
        name: &str,
        mut tool: Tool,
        visibility: Visibility,
        handler: F,
    ) -> Result<()>
    where
        F: for<'a> Fn(&'a ServerCtx, Option<Arguments>) -> ToolFuture<'a> + Send + Sync + 'static,
    {
        tool.name = name.to_owned();
        self.register_entry(tool, visibility, Some(Arc::new(handler)))
    }

    /// Remove a tool by name. Returns the tool definition if it existed.
    pub fn unregister(&self, name: &str) -> Option<Tool> {
        self.tools
            .write()
            .unwrap_or_else(|err| err.into_inner())
            .remove(name)
            .map(|entry| entry.tool)
    }

    /// Emit `notifications/tools/list_changed` explicitly.
    pub fn notify_list_changed(&self, ctx: &ServerCtx) -> Result<()> {
        ctx.notify(ServerNotification::tool_list_changed())
    }

    /// List the tools visible to the request of `ctx`.
    ///
    /// The list is sorted by name and has one page, so any cursor is an
    /// error. A modern request sees no group activation tools: in the modern
    /// era the visible set is server state that the operator changes with
    /// [`ToolSet::activate_group`], not a side effect of client calls.
    pub fn list_tools(&self, ctx: &ServerCtx, cursor: Option<Cursor>) -> Result<ListToolsResult> {
        refuse_cursor(cursor)?;
        let snapshot = self.groups.snapshot();
        let view = ToolSetView {
            groups: &snapshot,
            context: ctx,
        };
        let mut tools = self
            .tools
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .values()
            .filter(|entry| entry.is_visible(&view))
            .map(|entry| entry.tool.clone())
            .collect::<Vec<_>>();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(ListToolsResult::new().with_tools(tools))
    }

    /// Call a tool by name.
    ///
    /// Returns `ToolNotFound` if the tool doesn't exist or is not currently
    /// visible.
    pub async fn call_tool(
        &self,
        ctx: &ServerCtx,
        name: &str,
        arguments: Option<Arguments>,
    ) -> Result<CallToolResult> {
        let handler = self
            .visible_handler(ctx, name)?
            .ok_or_else(|| Error::ToolNotFound(name.to_string()))?;
        handler(ctx, arguments).await
    }

    /// Register tool metadata without a handler (macro-only).
    #[doc(hidden)]
    pub fn register_schema(&self, tool: Tool, visibility: Visibility) -> Result<()> {
        self.register_entry(tool, visibility, None)
    }

    /// Run macro-generated registration once per ToolSet instance.
    ///
    /// The first call runs `register` and records its outcome; later calls
    /// return the recorded outcome without running `register` again, so a
    /// failed registration is reported consistently on every request.
    #[doc(hidden)]
    pub fn ensure_registered<F>(&self, register: F) -> Result<()>
    where
        F: FnOnce() -> Result<()>,
    {
        self.registration.get_or_init(register).clone()
    }

    /// Return the group name for a registered tool, if any.
    fn tool_group_name(tool_name: &str) -> Option<String> {
        tool_name
            .rsplit_once('.')
            .map(|x| x.0)
            .map(|group| group.to_string())
    }

    /// Count tools per group name.
    fn group_tool_counts(&self) -> HashMap<String, usize> {
        let tools = self.tools.read().unwrap_or_else(|err| err.into_inner());
        let mut counts = HashMap::new();
        for name in tools.keys() {
            if let Some(group) = Self::tool_group_name(name) {
                *counts.entry(group).or_insert(0) += 1;
            }
        }
        counts
    }

    /// Insert an explicit tool into the registry. It replaces an activation
    /// tool of the same name.
    fn register_entry(
        &self,
        tool: Tool,
        visibility: Visibility,
        handler: Option<ToolHandler>,
    ) -> Result<()> {
        self.validate_tool_registration(&tool, &visibility)?;
        let mut tools = self.tools.write().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = tools.get(&tool.name)
            && existing.origin != ToolOrigin::AutoGroup
        {
            return Err(already_registered(&tool.name));
        }
        tools.insert(
            tool.name.clone(),
            ToolEntry {
                tool,
                visibility,
                handler,
                origin: ToolOrigin::Explicit,
            },
        );
        Ok(())
    }

    /// Validate a tool, and its name against visibility and group
    /// registration.
    fn validate_tool_registration(&self, tool: &Tool, visibility: &Visibility) -> Result<()> {
        check_tool(tool)?;
        let name = &tool.name;
        let (group_path, _base) = split_tool_name(name)?;
        match visibility {
            Visibility::Group(group_name) => {
                if group_path != Some(group_name.as_str()) {
                    return Err(Error::InvalidConfiguration(format!(
                        "tool '{name}' must be prefixed with group '{group_name}'"
                    )));
                }
                self.groups.ensure_group_exists(group_name)?;
            }
            _ => {
                if let Some(group) = group_path {
                    self.groups.ensure_group_exists(group)?;
                }
            }
        }
        Ok(())
    }

    /// Resolve a tool's handler in a single read-lock lookup.
    ///
    /// Returns `ToolNotFound` when the tool is missing or not currently
    /// visible, and `Ok(None)` when the tool is visible but has no dynamic
    /// handler: the generated code then dispatches it. Only the handler `Arc`
    /// is cloned; the tool definition and its schema stay behind the lock.
    #[doc(hidden)]
    pub fn visible_handler(&self, ctx: &ServerCtx, name: &str) -> Result<Option<ToolHandler>> {
        let snapshot = self.groups.snapshot();
        let view = ToolSetView {
            groups: &snapshot,
            context: ctx,
        };
        self.tools
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(name)
            .filter(|entry| entry.is_visible(&view))
            .map(|entry| entry.handler.clone())
            .ok_or_else(|| Error::ToolNotFound(name.to_string()))
    }

    /// Register the activation tools of a group, all or none.
    fn register_auto_tools(&self, entries: Vec<ToolEntry>) -> Result<()> {
        for entry in &entries {
            self.validate_tool_registration(&entry.tool, &entry.visibility)?;
        }
        let mut tools = self.tools.write().unwrap_or_else(|err| err.into_inner());
        if let Some(entry) = entries
            .iter()
            .find(|entry| tools.contains_key(&entry.tool.name))
        {
            return Err(already_registered(&entry.tool.name));
        }
        tools.extend(
            entries
                .into_iter()
                .map(|entry| (entry.tool.name.clone(), entry)),
        );
        Ok(())
    }

    /// Build the tool with which a legacy client activates or deactivates a
    /// group. Its handler holds only the group state: a handler that held the
    /// tool set would keep the set alive.
    fn auto_tool(&self, config: &GroupConfig, activate: bool) -> ToolEntry {
        let (base, label) = if activate {
            ("activate", "Activate")
        } else {
            ("deactivate", "Deactivate")
        };
        let mut tool = Tool::new(
            Self::qualified_name(&config.name, base),
            ToolSchema::default(),
        );
        if !config.description.is_empty() {
            tool = tool.with_description(format!("{label} {}", config.description));
        }
        let groups = self.groups.clone();
        let group = config.name.clone();
        let handler: ToolHandler = Arc::new(move |ctx: &ServerCtx, _args: Option<Arguments>| {
            let (groups, group, ctx) = (groups.clone(), group.clone(), ctx.clone());
            Box::pin(async move {
                if groups.set_active(&group, activate).await? {
                    ctx.notify(ServerNotification::tool_list_changed())?;
                }
                Ok(CallToolResult::new())
            })
        });
        ToolEntry {
            tool,
            visibility: Visibility::Always,
            handler: Some(handler),
            origin: ToolOrigin::AutoGroup,
        }
    }
}

/// Handler function for a tool.
type ToolHandler =
    Arc<dyn for<'a> Fn(&'a ServerCtx, Option<Arguments>) -> ToolFuture<'a> + Send + Sync>;

/// Shared activation hook used in group state.
type SharedActivationHook = Arc<dyn Fn() -> BoxFuture<'static, Result<()>> + Send + Sync>;

/// A registered tool with its metadata, visibility rule, and handler.
struct ToolEntry {
    /// Tool definition used for listing.
    tool: Tool,
    /// Visibility rule for the tool.
    visibility: Visibility,
    /// Optional handler for dynamic tools.
    handler: Option<ToolHandler>,
    /// Origin tag for conflict resolution.
    origin: ToolOrigin,
}

impl ToolEntry {
    /// Return whether the tool is visible to the request of `view`. The
    /// group activation tools are legacy only.
    fn is_visible(&self, view: &ToolSetView) -> bool {
        (self.origin != ToolOrigin::AutoGroup || view.context.era() == Era::Legacy)
            && self.visibility.is_visible(view)
    }
}

/// Origin metadata for tool registrations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolOrigin {
    /// Tool generated automatically by a group definition.
    AutoGroup,
    /// Tool registered explicitly by the user or macro.
    Explicit,
}

/// Snapshot of group state used for visibility evaluation.
#[derive(Clone)]
struct GroupSnapshot {
    /// Whether the group is active.
    active: bool,
    /// Optional parent group name.
    parent: Option<String>,
}

/// Shared container for group registry state.
#[derive(Clone, Default)]
struct ToolGroups {
    /// Registry state guarded by a lock.
    registry: Arc<RwLock<GroupRegistry>>,
    /// Serialize activation and deactivation to preserve group invariants.
    activation_lock: Arc<Mutex<()>>,
}

impl ToolGroups {
    /// Activate or deactivate a group: run its hooks, then change its state.
    /// Return whether the state changed.
    async fn set_active(&self, name: &str, active: bool) -> Result<bool> {
        let _guard = self.activation_lock.lock().await;
        let plan = if active {
            self.plan_activation(name)?
        } else {
            self.plan_deactivation(name)?
        };
        for hook in &plan.hooks {
            hook().await?;
        }
        self.apply(plan)
    }

    /// Register a group configuration.
    fn register_group(&self, config: GroupConfig) -> Result<()> {
        let mut registry = self.registry.write().unwrap_or_else(|err| err.into_inner());
        if registry.groups.contains_key(&config.name) {
            return Err(Error::InvalidConfiguration(format!(
                "group already registered: {}",
                config.name
            )));
        }
        if let Some(parent) = &config.parent {
            if !registry.groups.contains_key(parent) {
                return Err(Error::GroupNotFound(parent.clone()));
            }
            if !config.name.starts_with(&format!("{parent}.")) {
                return Err(Error::InvalidConfiguration(format!(
                    "group '{}' must be nested under parent '{}'",
                    config.name, parent
                )));
            }
        }
        let state = GroupState {
            description: config.description.clone(),
            active: false,
            parent: config.parent.clone(),
            on_activate: config.on_activate.map(Arc::from),
            on_deactivate: config.on_deactivate.map(Arc::from),
        };
        registry.groups.insert(config.name, state);
        Ok(())
    }

    /// Remove a group configuration, if present.
    fn unregister_group(&self, name: &str) {
        let mut registry = self.registry.write().unwrap_or_else(|err| err.into_inner());
        registry.groups.remove(name);
        registry
            .exclusions
            .retain(|exclusion| !exclusion.iter().any(|group| group == name));
    }

    /// Register a mutual exclusion set.
    fn register_exclusion(&self, groups: &[&str]) -> Result<()> {
        if groups.len() < 2 {
            return Err(Error::InvalidConfiguration(
                "exclusion sets require at least two groups".to_string(),
            ));
        }
        let mut unique = HashSet::new();
        let mut entries = Vec::new();
        let registry = self.registry.read().unwrap_or_else(|err| err.into_inner());
        for group in groups {
            if !registry.groups.contains_key(*group) {
                return Err(Error::GroupNotFound((*group).to_string()));
            }
            if unique.insert(*group) {
                entries.push((*group).to_string());
            }
        }
        drop(registry);
        let mut registry = self.registry.write().unwrap_or_else(|err| err.into_inner());
        registry.exclusions.push(entries);
        Ok(())
    }

    /// Ensure a group exists.
    fn ensure_group_exists(&self, name: &str) -> Result<()> {
        let registry = self.registry.read().unwrap_or_else(|err| err.into_inner());
        if registry.groups.contains_key(name) {
            Ok(())
        } else {
            Err(Error::GroupNotFound(name.to_string()))
        }
    }

    /// Check whether a group is active.
    fn is_active(&self, name: &str) -> bool {
        let snapshot = self.snapshot();
        is_group_active_snapshot(&snapshot, name)
    }

    /// Snapshot group state for visibility evaluation.
    fn snapshot(&self) -> HashMap<String, GroupSnapshot> {
        snapshot_from_registry(&self.registry.read().unwrap_or_else(|err| err.into_inner()))
    }

    /// List group info using provided tool counts.
    fn list_groups(&self, tool_counts: &HashMap<String, usize>) -> Vec<GroupInfo> {
        let registry = self.registry.read().unwrap_or_else(|err| err.into_inner());
        registry
            .groups
            .iter()
            .map(|(name, state)| GroupInfo {
                name: name.clone(),
                description: state.description.clone(),
                active: state.active,
                parent: state.parent.clone(),
                tool_count: *tool_counts.get(name).unwrap_or(&0),
            })
            .collect()
    }

    /// Build activation plan for a group.
    fn plan_activation(&self, name: &str) -> Result<GroupChangePlan> {
        let registry = self.registry.read().unwrap_or_else(|err| err.into_inner());
        let snapshot = snapshot_from_registry(&registry);
        let target = registry
            .groups
            .get(name)
            .ok_or_else(|| Error::GroupNotFound(name.to_string()))?;
        if let Some(parent) = &target.parent
            && !is_group_active_snapshot(&snapshot, parent)
        {
            return Err(Error::GroupInactive {
                group: name.to_string(),
                parent: parent.clone(),
            });
        }
        let mut to_deactivate = Vec::new();
        let mut deactivation_set = HashSet::new();
        for exclusion in &registry.exclusions {
            if exclusion.iter().any(|group| group == name) {
                for other in exclusion {
                    if other != name && is_group_active_snapshot(&snapshot, other) {
                        for group in collect_descendants_including_self(&registry.groups, other) {
                            if deactivation_set.insert(group.clone()) {
                                to_deactivate.push(group);
                            }
                        }
                    }
                }
            }
        }
        let mut hooks = Vec::new();
        for group in &to_deactivate {
            if let Some(state) = registry.groups.get(group)
                && state.active
                && let Some(hook) = &state.on_deactivate
            {
                hooks.push(hook.clone());
            }
        }
        if !target.active
            && let Some(hook) = &target.on_activate
        {
            hooks.push(hook.clone());
        }
        let changed = !to_deactivate.is_empty() || !target.active;
        Ok(GroupChangePlan {
            target: name.to_string(),
            deactivate: to_deactivate,
            activate: !target.active,
            hooks,
            changed,
        })
    }

    /// Apply a planned change to group state.
    fn apply(&self, plan: GroupChangePlan) -> Result<bool> {
        if !plan.changed {
            return Ok(false);
        }
        let mut registry = self.registry.write().unwrap_or_else(|err| err.into_inner());
        if !registry.groups.contains_key(&plan.target) {
            return Err(Error::GroupNotFound(plan.target));
        }
        for group in plan.deactivate {
            if let Some(state) = registry.groups.get_mut(&group) {
                state.active = false;
            }
        }
        if plan.activate
            && let Some(state) = registry.groups.get_mut(&plan.target)
        {
            state.active = true;
        }
        Ok(true)
    }

    /// Build deactivation plan for a group.
    fn plan_deactivation(&self, name: &str) -> Result<GroupChangePlan> {
        let registry = self.registry.read().unwrap_or_else(|err| err.into_inner());
        let target = registry
            .groups
            .get(name)
            .ok_or_else(|| Error::GroupNotFound(name.to_string()))?;
        let mut to_deactivate = Vec::new();
        for group in collect_descendants_including_self(&registry.groups, name) {
            to_deactivate.push(group);
        }
        let mut hooks = Vec::new();
        for group in &to_deactivate {
            if let Some(state) = registry.groups.get(group)
                && state.active
                && let Some(hook) = &state.on_deactivate
            {
                hooks.push(hook.clone());
            }
        }
        let changed = target.active
            || to_deactivate.iter().any(|group| {
                registry
                    .groups
                    .get(group)
                    .map(|state| state.active)
                    .unwrap_or(false)
            });
        Ok(GroupChangePlan {
            target: name.to_string(),
            deactivate: to_deactivate,
            activate: false,
            hooks,
            changed,
        })
    }
}

/// Group registry state shared across the tool set.
#[derive(Default)]
struct GroupRegistry {
    /// Group states keyed by name.
    groups: HashMap<String, GroupState>,
    /// Mutually exclusive group sets.
    exclusions: Vec<Vec<String>>,
}

/// Internal group state tracked by the tool set.
struct GroupState {
    /// Description of the group.
    description: String,
    /// Whether the group is currently active.
    active: bool,
    /// Optional parent group name.
    parent: Option<String>,
    /// Optional activation hook.
    on_activate: Option<SharedActivationHook>,
    /// Optional deactivation hook.
    on_deactivate: Option<SharedActivationHook>,
}

/// Planning data for a group activation or deactivation.
struct GroupChangePlan {
    /// Target group for the change.
    target: String,
    /// Groups to deactivate.
    deactivate: Vec<String>,
    /// Whether to activate the target group.
    activate: bool,
    /// Hooks to run before applying the change.
    hooks: Vec<SharedActivationHook>,
    /// Whether any state will change.
    changed: bool,
}

/// Validate an individual group name segment.
fn validate_group_segment(segment: &str) -> Result<()> {
    if segment.is_empty() || segment.contains('.') {
        return Err(Error::InvalidConfiguration(format!(
            "invalid group segment: {segment}"
        )));
    }
    Ok(())
}

/// Validate a group path containing one or more segments.
fn validate_group_path(group: &str) -> Result<()> {
    if group.is_empty() {
        return Err(Error::InvalidConfiguration(
            "group name is empty".to_string(),
        ));
    }
    for segment in group.split('.') {
        validate_group_segment(segment)?;
    }
    Ok(())
}

/// Split a tool name into group path (if any) and base name.
fn split_tool_name(name: &str) -> Result<(Option<&str>, &str)> {
    let mut parts = name.rsplitn(2, '.');
    let base = parts
        .next()
        .ok_or_else(|| Error::InvalidConfiguration("tool name is empty".to_string()))?;
    if base.is_empty() {
        return Err(Error::InvalidConfiguration(
            "tool name is empty".to_string(),
        ));
    }
    let group = parts.next();
    if let Some(group) = group {
        validate_group_path(group)?;
        Ok((Some(group), base))
    } else {
        Ok((None, base))
    }
}

/// The most characters in a tool name.
const MAX_TOOL_NAME: usize = 128;

/// Check the name and the header annotations of a tool.
pub fn check_tool(tool: &Tool) -> Result<()> {
    let name = &tool.name;
    let valid = |byte: u8| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte);
    if name.is_empty() || name.len() > MAX_TOOL_NAME || !name.bytes().all(valid) {
        return Err(Error::InvalidConfiguration(format!(
            "tool name `{name}` must be 1 to {MAX_TOOL_NAME} characters from A-Z, a-z, 0-9, \
             `_`, `-`, and `.`"
        )));
    }
    tool.header_params()
        .map(drop)
        .map_err(|error| Error::InvalidConfiguration(error.to_string()))
}

/// Refuse the cursor of a list that has one page: the list issues none, so
/// any cursor is invalid.
pub fn refuse_cursor(cursor: Option<Cursor>) -> Result<()> {
    match cursor {
        Some(cursor) => Err(Error::InvalidParams(format!("invalid cursor `{cursor}`"))),
        None => Ok(()),
    }
}

/// The error for a second tool with the same name.
fn already_registered(name: &str) -> Error {
    Error::InvalidConfiguration(format!("tool already registered: {name}"))
}

/// Determine if a group is active within a snapshot map.
fn is_group_active_snapshot(groups: &HashMap<String, GroupSnapshot>, name: &str) -> bool {
    let mut current = match groups.get(name) {
        Some(state) => state,
        None => return false,
    };
    if !current.active {
        return false;
    }
    let mut guard = HashSet::new();
    while let Some(parent) = current.parent.as_deref() {
        if !guard.insert(parent) {
            return false;
        }
        current = match groups.get(parent) {
            Some(state) => state,
            None => return false,
        };
        if !current.active {
            return false;
        }
    }
    true
}

/// Build a snapshot map from a registry reference.
fn snapshot_from_registry(registry: &GroupRegistry) -> HashMap<String, GroupSnapshot> {
    registry
        .groups
        .iter()
        .map(|(name, state)| {
            (
                name.clone(),
                GroupSnapshot {
                    active: state.active,
                    parent: state.parent.clone(),
                },
            )
        })
        .collect()
}

/// Collect descendants of a group in child-first order.
fn collect_descendants_including_self(
    groups: &HashMap<String, GroupState>,
    root: &str,
) -> Vec<String> {
    let mut collected = Vec::new();
    collect_descendants(groups, root, &mut collected);
    collected.push(root.to_string());
    collected
}

/// Recursively collect descendants for a group.
fn collect_descendants(
    groups: &HashMap<String, GroupState>,
    root: &str,
    collected: &mut Vec<String>,
) {
    for (name, _) in groups
        .iter()
        .filter(|(_, state)| state.parent.as_deref() == Some(root))
    {
        collect_descendants(groups, name, collected);
        collected.push(name.clone());
    }
}
