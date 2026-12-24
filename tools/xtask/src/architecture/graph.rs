//! Workspace edges (foundation.md section 2.1, section 3.2 rules 2, 3 and 6): the direct
//! allowlist per dependency kind, the production closure and an acyclic policy, all over
//! the resolved graph from `cargo metadata`, with full dependency paths in failures.
//!
//! Cargo itself rejects a cycle of normal or build edges, so a cyclic workspace fails as
//! `ARCH-metadata`; this module rejects a cyclic allowlist, so the declared layering is a
//! partial order as well.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use cargo_metadata::{DependencyKind, Metadata};

use super::POLICY_FILE;
use super::policy::{Category, Plane, Policy};
use super::report::{Diagnostic, Rule};

/// A dependency kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// `[dependencies]`.
    Normal,
    /// `[dev-dependencies]`.
    Dev,
    /// `[build-dependencies]`.
    Build,
}

impl Kind {
    /// The word a diagnostic uses.
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Dev => "dev",
            Self::Build => "build",
        }
    }
}

/// One package of the resolved graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Package name.
    pub name: String,
    /// Whether it is a workspace member.
    pub member: bool,
}

/// The resolved graph, keyed by package id so two versions of one crate stay apart.
#[derive(Debug, Clone, Default)]
pub struct Graph {
    nodes: BTreeMap<String, Node>,
    edges: BTreeMap<String, BTreeSet<(String, Kind)>>,
}

impl Graph {
    /// Builds the graph from metadata that has a `resolve` section.
    pub fn from_metadata(metadata: &Metadata) -> Self {
        let mut graph = Self::default();
        let members: BTreeSet<_> = metadata.workspace_members.iter().collect();
        for package in &metadata.packages {
            graph.add_node(
                &package.id.repr,
                &package.name,
                members.contains(&package.id),
            );
        }
        for node in metadata.resolve.iter().flat_map(|r| &r.nodes) {
            for dep in &node.deps {
                for info in &dep.dep_kinds {
                    let kind = match info.kind {
                        DependencyKind::Development => Kind::Dev,
                        DependencyKind::Build => Kind::Build,
                        _ => Kind::Normal,
                    };
                    graph.add_edge(&node.id.repr, &dep.pkg.repr, kind);
                }
            }
        }
        graph
    }

    /// Adds a package.
    pub fn add_node(&mut self, id: &str, name: &str, member: bool) {
        self.nodes.insert(
            id.to_owned(),
            Node {
                name: name.to_owned(),
                member,
            },
        );
    }

    /// Adds an edge between two package ids.
    pub fn add_edge(&mut self, from: &str, to: &str, kind: Kind) {
        self.edges
            .entry(from.to_owned())
            .or_default()
            .insert((to.to_owned(), kind));
    }

    /// Every package, by id.
    pub fn nodes(&self) -> &BTreeMap<String, Node> {
        &self.nodes
    }

    /// The edges leaving `id`.
    pub fn edges_from(&self, id: &str) -> impl Iterator<Item = &(String, Kind)> {
        self.edges.get(id).into_iter().flatten()
    }

    /// The package name of `id`, or `id` itself when unknown.
    pub fn name_of<'a>(&'a self, id: &'a str) -> &'a str {
        self.nodes.get(id).map_or(id, |n| n.name.as_str())
    }

    fn is_member(&self, id: &str) -> bool {
        self.nodes.get(id).is_some_and(|n| n.member)
    }

    /// The shortest path from `start` to every package reachable over `kinds`, as ids.
    pub fn shortest_paths(&self, start: &str, kinds: &[Kind]) -> BTreeMap<String, Vec<String>> {
        let mut paths = BTreeMap::from([(start.to_owned(), vec![start.to_owned()])]);
        let mut queue = VecDeque::from([start.to_owned()]);
        while let Some(id) = queue.pop_front() {
            let path = paths[&id].clone();
            for (to, kind) in self.edges_from(&id) {
                if kinds.contains(kind) && !paths.contains_key(to) {
                    let mut next = path.clone();
                    next.push(to.clone());
                    paths.insert(to.clone(), next);
                    queue.push_back(to.clone());
                }
            }
        }
        paths
    }
}

/// Renders a dependency path as `a -> b -> c`.
pub fn render_path<S: AsRef<str>>(names: &[S]) -> String {
    names
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(" -> ")
}

/// Checks workspace edges against the policy. `manifests` maps a crate name to its manifest
/// path, which locates each diagnostic.
pub fn check(
    policy: &Policy,
    graph: &Graph,
    manifests: &BTreeMap<String, String>,
) -> Vec<Diagnostic> {
    let mut out = check_policy_cycles(policy);
    out.extend(check_policy_planes(policy));
    let category = categories(policy);
    let independent = &policy.purity.independent;
    let at = |name: &str| {
        manifests
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_owned())
    };
    let empty = Vec::new();
    for (id, node) in graph.nodes() {
        if !node.member {
            continue;
        }
        let from = node.name.as_str();
        let normal = policy.dependencies.normal.get(from).unwrap_or(&empty);
        let build = policy.dependencies.build.get(from).unwrap_or(&empty);
        for (to_id, kind) in graph.edges_from(id) {
            if !graph.is_member(to_id) {
                continue;
            }
            let to = graph.name_of(to_id);
            let path = render_path(&[from, to]);
            if independent.iter().any(|i| i == from) {
                out.push(Diagnostic::new(
                    Rule::IndependentOracle,
                    format!(
                        "{} dependency {path}: {from} is an independent oracle and reaches no workspace crate (D11)",
                        kind.label()
                    ),
                    at(from),
                ));
            }
            let allowed = |list: &Vec<String>| list.iter().any(|d| d == to);
            match kind {
                Kind::Normal if !allowed(normal) => out.push(Diagnostic::new(
                    Rule::ForbiddenEdge,
                    format!("normal dependency {path} is not in `[dependencies.normal] {from}`"),
                    at(from),
                )),
                Kind::Build if !allowed(build) => out.push(Diagnostic::new(
                    Rule::UndeclaredBuildDep,
                    format!("build dependency {path} is not in `[dependencies.build] {from}`"),
                    at(from),
                )),
                Kind::Dev if !allowed(normal) && category.get(to) != Some(&Category::TestOnly) => {
                    out.push(Diagnostic::new(
                        Rule::ForbiddenDevEdge,
                        format!(
                            "dev dependency {path} targets neither a test_only crate nor a crate in `[dependencies.normal] {from}`"
                        ),
                        at(from),
                    ));
                }
                _ => {}
            }
        }
        if category.get(from) == Some(&Category::Production) {
            out.extend(check_closure(graph, id, &category, &at));
        }
        out.extend(check_plane_closure(policy, graph, id, &at));
    }
    out
}

/// `ARCH-plane-separation` over the resolved graph: from a control, data or shared crate,
/// over normal and build edges, it must reach no crate of a plane [`Plane::forbidden`] for
/// it. For a control or data crate its own dev edges count as the first hop, so a dev edge to
/// a test crate is legal only when that crate's production closure stays within the
/// dependent's plane and the shared crates (ADR 0019): a data-plane test cannot reach the
/// SQLite adapter through `mayfly-conformance`. A shared crate dev-depends only on shared
/// crates (`mayfly-testkit-shared` and the kernel; ADR 0019, amended 2026-11-09): not on a
/// plane's kit, `mayfly-conformance` or a fake, so a kernel test never drives either plane.
/// Pinned by `should_report_plane_separation_when_a_shared_crate_dev_depends_outside_shared`.
/// A guest crate's dev edges follow the same rule, and its production edges reach no workspace
/// crate at all (ADR 0097), pinned by
/// `should_report_plane_separation_when_host_and_guest_reach_each_other`. A crate in no plane (a
/// tool, a fake) may see every plane but the guest's, pinned by
/// `should_report_plane_separation_when_a_crate_in_no_plane_reaches_the_guest`.
fn check_plane_closure(
    policy: &Policy,
    graph: &Graph,
    start: &str,
    at: &dyn Fn(&str) -> String,
) -> Vec<Diagnostic> {
    let from = graph.name_of(start);
    let plane = policy.planes.of(from);
    let forbidden = forbidden_to(plane);
    let kind_of = plane_label(plane);
    if forbidden.is_empty() {
        return Vec::new();
    }
    let shared_kit_only = matches!(plane, Some(Plane::Shared | Plane::Guest));
    let mut out = Vec::new();
    let mut paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut queue = VecDeque::new();
    for (to, kind) in graph.edges_from(start) {
        if shared_kit_only && *kind == Kind::Dev && graph.is_member(to) {
            let name = graph.name_of(to);
            let target = policy.planes.of(name);
            if target != Some(Plane::Shared) {
                out.push(Diagnostic::new(
                    Rule::PlaneSeparation,
                    format!(
                        "{kind_of} `{from}` dev-depends on `{name}` ({}): a {kind_of}'s tests use only shared crates, such as mayfly-testkit-shared (ADR 0019)",
                        target.map_or("in no plane".to_owned(), |p| format!("{} plane", p.key())),
                    ),
                    at(from),
                ));
            }
        }
        let first_hop = *kind != Kind::Dev || !shared_kit_only;
        if first_hop && !paths.contains_key(to) {
            paths.insert(to.clone(), vec![start.to_owned(), to.clone()]);
            queue.push_back(to.clone());
        }
    }
    while let Some(id) = queue.pop_front() {
        let path = paths[&id].clone();
        for (to, kind) in graph.edges_from(&id) {
            if *kind != Kind::Dev && to != start && !paths.contains_key(to) {
                let mut next = path.clone();
                next.push(to.clone());
                paths.insert(to.clone(), next);
                queue.push_back(to.clone());
            }
        }
    }
    for (id, path) in paths {
        if !graph.is_member(&id) {
            continue;
        }
        let to = graph.name_of(&id);
        let Some(reached) = policy.planes.of(to).filter(|p| forbidden.contains(p)) else {
            continue;
        };
        let names: Vec<&str> = path.iter().map(|p| graph.name_of(p)).collect();
        out.push(Diagnostic::new(
            Rule::PlaneSeparation,
            format!(
                "{kind_of} `{from}` reaches {} crate `{to}`: {} (dev edges count for the first hop, ADR 0019)",
                reached.key(),
                render_path(&names)
            ),
            at(from),
        ));
    }
    out
}

/// The planes a crate of `plane` must never reach. One in no plane is held only from the guest's:
/// nothing on the host may share code with the program inside a VM (ADR 0097).
fn forbidden_to(plane: Option<Plane>) -> &'static [Plane] {
    plane.map_or(&[Plane::Guest], Plane::forbidden)
}

/// What a diagnostic calls a crate of `plane`.
fn plane_label(plane: Option<Plane>) -> String {
    plane.map_or_else(
        || "in-no-plane crate".to_owned(),
        |plane| format!("{} crate", plane.key()),
    )
}

/// `ARCH-plane-separation` over the policy itself: every production crate is in exactly one
/// `[planes]` list once any is given, and the allowlist closure (normal and build) of a
/// crate, in a plane or in none, holds no crate of a plane forbidden to it, so the policy cannot
/// even permit a crossing that the resolved graph would then follow.
fn check_policy_planes(policy: &Policy) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let planes = &policy.planes;
    if !planes.declared() {
        return out;
    }
    let mut seen: BTreeMap<&str, Vec<Plane>> = BTreeMap::new();
    for (plane, list) in planes.lists() {
        for name in list {
            seen.entry(name).or_default().push(plane);
        }
    }
    for (name, list) in &seen {
        if list.len() > 1 {
            let keys: Vec<&str> = list.iter().map(|p| p.key()).collect();
            out.push(Diagnostic::new(
                Rule::PlaneSeparation,
                format!(
                    "crate `{name}` is in {} `[planes]` lists: {}",
                    list.len(),
                    keys.join(", ")
                ),
                POLICY_FILE,
            ));
        }
    }
    for name in policy.workspace.production.iter().flatten() {
        if !seen.contains_key(name.as_str()) {
            out.push(Diagnostic::new(
                Rule::PlaneSeparation,
                format!(
                    "production crate `{name}` is in no `[planes]` list (control, data, shared, both or guest)"
                ),
                POLICY_FILE,
            ));
        }
    }
    let mut adjacency: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (_, table) in policy.dependencies.tables() {
        for (from, deps) in table {
            adjacency
                .entry(from)
                .or_default()
                .extend(deps.iter().map(String::as_str));
        }
    }
    let in_none = adjacency
        .keys()
        .filter(|name| planes.of(name).is_none())
        .map(|name| (None, *name));
    let placed = planes
        .lists()
        .into_iter()
        .flat_map(|(plane, list)| list.iter().map(move |name| (Some(plane), name.as_str())));
    for (plane, name) in placed.chain(in_none) {
        for (to, path) in policy_paths(&adjacency, name) {
            if let Some(reached) = planes.of(to).filter(|p| forbidden_to(plane).contains(p)) {
                out.push(Diagnostic::new(
                    Rule::PlaneSeparation,
                    format!(
                        "`[dependencies]` lets {} `{name}` reach {} crate `{to}`: {}",
                        plane_label(plane),
                        reached.key(),
                        render_path(&path)
                    ),
                    POLICY_FILE,
                ));
            }
        }
    }
    out
}

/// A production crate must not reach a test_only or tool_only crate over normal or build
/// edges, through any intermediate package.
fn check_closure(
    graph: &Graph,
    start: &str,
    category: &BTreeMap<&str, Category>,
    at: &dyn Fn(&str) -> String,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let from = graph.name_of(start);
    for (id, path) in graph.shortest_paths(start, &[Kind::Normal, Kind::Build]) {
        if !graph.is_member(&id) {
            continue;
        }
        let to = graph.name_of(&id);
        let Some(forbidden @ (Category::TestOnly | Category::ToolOnly)) = category.get(to) else {
            continue;
        };
        let names: Vec<&str> = path.iter().map(|p| graph.name_of(p)).collect();
        out.push(Diagnostic::new(
            Rule::ProductionClosure,
            format!(
                "production crate `{from}` reaches {} crate `{to}`: {}",
                forbidden.key(),
                render_path(&names)
            ),
            at(from),
        ));
    }
    out
}

/// The allowlist itself must be acyclic over normal and build entries. Reports one shortest
/// cycle per strongly connected component, through its alphabetically first crate.
fn check_policy_cycles(policy: &Policy) -> Vec<Diagnostic> {
    let mut adjacency: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (_, table) in policy.dependencies.tables() {
        for (from, deps) in table {
            adjacency
                .entry(from)
                .or_default()
                .extend(deps.iter().map(String::as_str));
        }
    }
    let reach: BTreeMap<&str, BTreeMap<&str, Vec<&str>>> = adjacency
        .keys()
        .map(|&start| (start, policy_paths(&adjacency, start)))
        .collect();
    let mut reported: BTreeSet<&str> = BTreeSet::new();
    let mut out = Vec::new();
    for (&start, paths) in &reach {
        // BFS reaches `start` again first along its shortest cycle.
        let Some(cycle) = paths.get(start) else {
            continue;
        };
        if reported.contains(start) {
            continue;
        }
        reported.extend(
            paths
                .keys()
                .filter(|n| reach.get(*n).is_some_and(|r| r.contains_key(start))),
        );
        out.push(Diagnostic::new(
            Rule::PolicyCycle,
            format!("`[dependencies]` allows a cycle: {}", render_path(cycle)),
            POLICY_FILE,
        ));
    }
    out
}

/// Shortest allowlist path from `start` to every crate it reaches, each beginning with
/// `start`; `start` itself is present only when a path returns to it.
fn policy_paths<'a>(
    adjacency: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    start: &'a str,
) -> BTreeMap<&'a str, Vec<&'a str>> {
    let mut paths: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut queue = VecDeque::from([vec![start]]);
    while let Some(path) = queue.pop_front() {
        let last = path[path.len() - 1];
        for &next in adjacency.get(last).into_iter().flatten() {
            if !paths.contains_key(next) {
                let mut longer = path.clone();
                longer.push(next);
                paths.insert(next, longer.clone());
                queue.push_back(longer);
            }
        }
    }
    paths
}

fn categories(policy: &Policy) -> BTreeMap<&str, Category> {
    policy
        .workspace
        .lists()
        .into_iter()
        .flat_map(|(category, list)| {
            list.into_iter()
                .flatten()
                .map(move |n| (n.as_str(), category))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::architecture::policy;

    const PLANES: &str = r#"schema = 1
[workspace]
production = ["kernel", "cp", "dp"]
test_only = ["kit", "drive"]
[dependencies.normal]
kernel = []
cp = ["kernel"]
dp = ["kernel"]
kit = ["kernel", "cp"]
drive = ["kernel", "cp", "dp"]
[planes]
control = ["cp", "kit"]
data = ["dp"]
shared = ["kernel"]
both = ["drive"]
"#;

    fn plane_graph(edges: &[(&str, &str, Kind)]) -> Vec<Diagnostic> {
        let policy = policy::parse(PLANES).unwrap();
        let mut graph = Graph::default();
        for name in ["kernel", "cp", "dp", "kit", "drive"] {
            graph.add_node(name, name, true);
        }
        for (from, to, kind) in edges {
            graph.add_edge(from, to, *kind);
        }
        let mut out: Vec<Diagnostic> = check(&policy, &graph, &BTreeMap::new())
            .into_iter()
            .filter(|d| d.rule == Rule::PlaneSeparation)
            .collect();
        out.sort();
        out
    }

    #[test]
    fn should_report_plane_separation_when_a_dev_edge_reaches_the_other_plane() {
        // given
        let edges = [
            ("drive", "cp", Kind::Normal),
            ("drive", "dp", Kind::Normal),
            ("kit", "cp", Kind::Normal),
            ("dp", "drive", Kind::Dev),
            ("cp", "kit", Kind::Dev),
        ];

        // when
        let diagnostics = plane_graph(&edges);

        // then
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].message.ends_with(
                "data crate `dp` reaches control crate `cp`: dp -> drive -> cp (dev edges count for the first hop, ADR 0019)"
            ),
            "{}",
            diagnostics[0].message
        );
    }

    #[test]
    fn should_report_plane_separation_when_a_shared_crate_dev_depends_outside_shared() {
        // given
        let edges = [
            ("kit", "cp", Kind::Normal),
            ("drive", "cp", Kind::Normal),
            ("kernel", "kit", Kind::Dev),
            ("kernel", "drive", Kind::Dev),
            ("cp", "kit", Kind::Dev),
        ];

        // when
        let diagnostics = plane_graph(&edges);

        // then
        let got: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            got,
            [
                "shared crate `kernel` dev-depends on `drive` (both plane): a shared crate's tests use only shared crates, such as mayfly-testkit-shared (ADR 0019)",
                "shared crate `kernel` dev-depends on `kit` (control plane): a shared crate's tests use only shared crates, such as mayfly-testkit-shared (ADR 0019)",
            ]
        );
    }

    #[test]
    fn should_report_plane_separation_when_host_and_guest_reach_each_other() {
        // given: the guest crate reaches the kernel and drives a plane from its tests, and the
        // root links the guest crate; its dev edge to a shared crate alone would be legal
        let text = PLANES
            .replace(
                "\"kernel\", \"cp\", \"dp\"]\ntest_only",
                "\"kernel\", \"cp\", \"dp\", \"vm\", \"root\"]\ntest_only",
            )
            .replace(
                "both = [\"drive\"]",
                "both = [\"drive\", \"root\"]\nguest = [\"vm\"]",
            );
        let policy = policy::parse(&text).unwrap();
        let mut graph = Graph::default();
        for name in ["kernel", "cp", "kit", "vm", "root"] {
            graph.add_node(name, name, true);
        }
        graph.add_edge("vm", "kernel", Kind::Normal);
        graph.add_edge("vm", "kernel", Kind::Dev);
        graph.add_edge("vm", "kit", Kind::Dev);
        graph.add_edge("root", "vm", Kind::Normal);

        // when
        let mut got: Vec<String> = check(&policy, &graph, &BTreeMap::new())
            .into_iter()
            .filter(|d| d.rule == Rule::PlaneSeparation)
            .map(|d| d.message)
            .collect();
        got.sort();

        // then
        assert_eq!(
            got,
            [
                "both crate `root` reaches guest crate `vm`: root -> vm (dev edges count for the first hop, ADR 0019)",
                "guest crate `vm` dev-depends on `kit` (control plane): a guest crate's tests use only shared crates, such as mayfly-testkit-shared (ADR 0019)",
                "guest crate `vm` reaches shared crate `kernel`: vm -> kernel (dev edges count for the first hop, ADR 0019)",
            ]
        );
    }

    #[test]
    fn should_report_plane_separation_when_a_crate_in_no_plane_reaches_the_guest() {
        // given: a tool that may use both planes, and links the guest crate from its tests
        let text = PLANES.replace(
            "[planes]\n",
            "tool = [\"cp\", \"vm\"]\n[planes]\nguest = [\"vm\"]\n",
        );
        let policy = policy::parse(&text).unwrap();
        let mut graph = Graph::default();
        for name in ["cp", "vm", "tool"] {
            graph.add_node(name, name, true);
        }
        graph.add_edge("tool", "cp", Kind::Normal);
        graph.add_edge("tool", "vm", Kind::Dev);

        // when
        let mut got: Vec<String> = check(&policy, &graph, &BTreeMap::new())
            .into_iter()
            .filter(|d| d.rule == Rule::PlaneSeparation)
            .map(|d| d.message)
            .filter(|message| message.contains("tool"))
            .collect();
        got.sort();

        // then
        assert_eq!(
            got,
            [
                "`[dependencies]` lets in-no-plane crate `tool` reach guest crate `vm`: tool -> vm",
                "in-no-plane crate `tool` reaches guest crate `vm`: tool -> vm (dev edges count for the first hop, ADR 0019)",
            ]
        );
    }

    #[test]
    fn should_report_plane_separation_when_the_policy_lets_a_plane_reach_the_other() {
        // given
        let text = PLANES
            .replace("dp = [\"kernel\"]", "dp = [\"kernel\", \"kit\"]")
            .replace(
                "production = [\"kernel\", \"cp\", \"dp\"]",
                "production = [\"kernel\", \"cp\", \"dp\", \"loose\"]",
            );
        let policy = policy::parse(&text).unwrap();

        // when
        let mut got: Vec<String> = check_policy_planes(&policy)
            .iter()
            .map(|d| d.message.clone())
            .collect();
        got.sort();

        // then
        assert_eq!(
            got,
            [
                "`[dependencies]` lets data crate `dp` reach control crate `cp`: dp -> kit -> cp",
                "`[dependencies]` lets data crate `dp` reach control crate `kit`: dp -> kit",
                "production crate `loose` is in no `[planes]` list (control, data, shared, both or guest)",
            ]
        );
    }

    const POLICY: &str = r#"schema = 1
[workspace]
production = ["domain", "app", "cli"]
test_only = ["testkit"]
tool_only = ["tool"]
[dependencies.normal]
domain = []
app = ["domain"]
cli = ["app"]
testkit = ["domain"]
tool = []
"#;

    fn graph(edges: &[(&str, &str, Kind)]) -> Graph {
        let mut graph = Graph::default();
        for name in ["domain", "app", "cli", "testkit", "tool"] {
            graph.add_node(name, name, true);
        }
        graph.add_node("ext", "ext", false);
        for (from, to, kind) in edges {
            graph.add_edge(from, to, *kind);
        }
        graph
    }

    fn run(policy_text: &str, edges: &[(&str, &str, Kind)]) -> Vec<Diagnostic> {
        let policy = policy::parse(policy_text).unwrap();
        let mut out = check(&policy, &graph(edges), &BTreeMap::new());
        out.sort();
        out
    }

    #[test]
    fn should_render_arrows_when_path_has_three_crates() {
        // given
        let names = ["mayfly-cli", "mayfly-composition", "mayfly-testkit"];

        // when
        let rendered = render_path(&names);

        // then
        assert_eq!(
            rendered,
            "mayfly-cli -> mayfly-composition -> mayfly-testkit"
        );
    }

    #[test]
    fn should_pass_when_edges_follow_the_allowlist() {
        // given
        let edges = [
            ("app", "domain", Kind::Normal),
            ("cli", "app", Kind::Normal),
            ("app", "testkit", Kind::Dev),
            ("cli", "app", Kind::Dev),
        ];

        // when
        let diagnostics = run(POLICY, &edges);

        // then
        assert_eq!(diagnostics, []);
    }

    #[test]
    fn should_report_forbidden_edge_when_normal_edge_is_reversed() {
        // given
        let edges = [("domain", "app", Kind::Normal)];

        // when
        let diagnostics = run(POLICY, &edges);

        // then
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].rule, Rule::ForbiddenEdge);
        assert!(diagnostics[0].message.contains("domain -> app"));
    }

    #[test]
    fn should_report_full_path_when_test_only_crate_is_reached_through_external() {
        // given
        let edges = [
            ("cli", "ext", Kind::Normal),
            ("ext", "testkit", Kind::Normal),
        ];

        // when
        let diagnostics = run(POLICY, &edges);

        // then
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].rule, Rule::ProductionClosure);
        assert!(
            diagnostics[0].message.ends_with("cli -> ext -> testkit"),
            "{}",
            diagnostics[0].message
        );
    }

    #[test]
    fn should_report_closure_when_build_edge_reaches_tool_crate() {
        // given
        let text = format!("{POLICY}[dependencies.build]\napp = [\"tool\"]\n");
        let edges = [("app", "tool", Kind::Build)];

        // when
        let diagnostics = run(&text, &edges);

        // then
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].rule, Rule::ProductionClosure);
        assert!(diagnostics[0].message.contains("tool_only crate `tool`"));
    }

    #[test]
    fn should_report_undeclared_build_dep_when_build_table_is_absent() {
        // given
        let edges = [("app", "domain", Kind::Build)];

        // when
        let diagnostics = run(POLICY, &edges);

        // then
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].rule, Rule::UndeclaredBuildDep);
    }

    #[test]
    fn should_report_forbidden_dev_edge_when_target_is_tool_crate() {
        // given
        let edges = [("app", "tool", Kind::Dev)];

        // when
        let diagnostics = run(POLICY, &edges);

        // then
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].rule, Rule::ForbiddenDevEdge);
    }

    #[test]
    fn should_report_self_loop_when_crate_allows_itself() {
        // given
        let text = POLICY.replace("domain = []", "domain = [\"domain\"]");

        // when
        let diagnostics = run(&text, &[]);

        // then
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].message.ends_with("domain -> domain"));
    }

    #[test]
    fn should_report_each_cycle_once_when_allowlist_is_cyclic() {
        // given
        let text = POLICY.replace("domain = []", "domain = [\"cli\"]");

        // when
        let diagnostics = run(&text, &[]);

        // then
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].rule, Rule::PolicyCycle);
        assert!(
            diagnostics[0]
                .message
                .contains("app -> domain -> cli -> app"),
            "{}",
            diagnostics[0].message
        );
    }
}
